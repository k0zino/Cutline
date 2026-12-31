//! T16-A：FCPXML 资源表、URI 编码、XML 转义与源/序列格式分离回归测试。
//!
//! 不依赖本机绝对路径或 Final Cut Pro；实际媒体文件均创建在临时目录中。

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::Arc,
};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    cover::Artwork,
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode,
        OverlaySource, Project, Revision,
    },
    render,
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::json;
use uuid::Uuid;

const PROJECT_NAME: &str = "项目 & <标题> \"引号\" '单引号' 100%# 中文\n第二行\t制表\r回车";
#[cfg(not(windows))]
const MEDIA_DIR: &str = "素材 目录 100% #1 & 'q' \"dq\" ?";
#[cfg(windows)]
const MEDIA_DIR: &str = "素材 目录 100% #1 & 'q' (dq)";
#[cfg(not(windows))]
const FILE_A_NAME: &str = "主讲 A 50% #2 & \"x\" 'y' ?.mov";
#[cfg(windows)]
const FILE_A_NAME: &str = "主讲 A 50% #2 & (x) 'y'.mov";
#[cfg(unix)]
const FILE_B_NAME: &str = "补充 B 25% #3 & 中文\\反斜杠 路径.mov";
#[cfg(not(unix))]
const FILE_B_NAME: &str = "补充 B 25% #3 & 中文.mov";
const ART_NAME: &str = "图片 & <封面> #3 100%";
const SOUND_NAME: &str = "配乐 & <音乐> #4 100%";
const CAPTION_1: &str = "字幕 & <文本> \"引号\" '单引号' 100%# 中文\n第二行\t制表\r回车";
const CAPTION_2: &str = "第二条 & <字幕> #2 50%";

#[derive(Debug, Clone)]
struct Element {
    tag: String,
    attrs: HashMap<String, String>,
    text: String,
    children: Vec<Element>,
}

impl Element {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    fn child(&self, tag: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.tag == tag)
    }

    fn children_named<'a>(&'a self, tag: &'a str) -> Vec<&'a Element> {
        self.children.iter().filter(|child| child.tag == tag).collect()
    }
}

fn collect_descendants<'a>(element: &'a Element, tag: &str, out: &mut Vec<&'a Element>) {
    if element.tag == tag {
        out.push(element);
    }
    for child in &element.children {
        collect_descendants(child, tag, out);
    }
}

fn descendants<'a>(element: &'a Element, tag: &str) -> Vec<&'a Element> {
    let mut out = Vec::new();
    collect_descendants(element, tag, &mut out);
    out
}

fn unescape_xml(raw: &str) -> String {
    let mut out = String::new();
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let semi = after.find(';').unwrap_or_else(|| panic!("unterminated XML entity in {raw:?}"));
        let entity = &after[..semi];
        if let Some(number) = entity.strip_prefix('#') {
            let code = if let Some(hex) = number.strip_prefix('x').or_else(|| number.strip_prefix('X')) {
                u32::from_str_radix(hex, 16).unwrap_or_else(|_| panic!("bad hex char ref &{entity};"))
            } else {
                number.parse::<u32>().unwrap_or_else(|_| panic!("bad decimal char ref &{entity};"))
            };
            out.push(char::from_u32(code).unwrap_or_else(|| panic!("invalid char ref &{entity};")));
        } else {
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                other => panic!("unexpected XML entity &{other};"),
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

fn parse_attrs(raw: &str) -> HashMap<String, String> {
    let bytes = raw.as_bytes();
    let mut attrs = HashMap::new();
    let mut index = 0usize;
    while index < bytes.len() {
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        let name_start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() && bytes[index] != b'=' {
            index += 1;
        }
        let name = &raw[name_start..index];
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        assert_eq!(bytes.get(index), Some(&b'='), "attribute {name:?} missing '='");
        index += 1;
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let quote = *bytes.get(index).expect("attribute missing quote");
        assert!(quote == b'"' || quote == b'\'', "attribute {name:?} must be quoted");
        index += 1;
        let value_start = index;
        while index < bytes.len() && bytes[index] != quote {
            index += 1;
        }
        assert!(index < bytes.len(), "unterminated attribute {name:?}");
        let value = unescape_xml(&raw[value_start..index]);
        assert!(attrs.insert(name.to_string(), value).is_none(), "duplicate attribute {name:?}");
        index += 1;
    }
    attrs
}

fn parse_xml(input: &str) -> Element {
    let bytes = input.as_bytes();
    let mut pos = 0usize;
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    fn append(stack: &mut Vec<Element>, root: &mut Option<Element>, element: Element) {
        if let Some(parent) = stack.last_mut() {
            parent.children.push(element);
        } else {
            assert!(root.is_none(), "multiple root elements");
            *root = Some(element);
        }
    }

    while pos < bytes.len() {
        if bytes[pos] == b'<' {
            if input[pos..].starts_with("<?") {
                let end = input[pos..].find("?>").expect("unterminated XML declaration") + pos + 2;
                pos = end;
                continue;
            }
            if input[pos..].starts_with("<!DOCTYPE") {
                let end = input[pos..].find('>').expect("unterminated DOCTYPE") + pos + 1;
                pos = end;
                continue;
            }
            if input[pos..].starts_with("</") {
                let end = input[pos..].find('>').expect("unterminated closing tag") + pos;
                let tag = input[pos + 2..end].trim();
                let element = stack.pop().expect("closing tag without open element");
                assert_eq!(element.tag, tag, "mismatched closing tag");
                append(&mut stack, &mut root, element);
                pos = end + 1;
                continue;
            }
            let start = pos + 1;
            let mut index = start;
            let mut quote: Option<u8> = None;
            while index < bytes.len() {
                let byte = bytes[index];
                match quote {
                    Some(q) if byte == q => quote = None,
                    Some(_) => {}
                    None if byte == b'"' || byte == b'\'' => quote = Some(byte),
                    None if byte == b'>' => break,
                    _ => {}
                }
                index += 1;
            }
            assert!(index < bytes.len(), "unterminated start tag");
            let mut body = input[start..index].trim();
            let self_closing = body.ends_with('/');
            if self_closing {
                body = body[..body.len() - 1].trim_end();
            }
            let (tag, attr_src) = match body.find(char::is_whitespace) {
                Some(split) => (&body[..split], body[split..].trim()),
                None => (body, ""),
            };
            let element = Element {
                tag: tag.to_string(),
                attrs: parse_attrs(attr_src),
                text: String::new(),
                children: Vec::new(),
            };
            if self_closing {
                append(&mut stack, &mut root, element);
            } else {
                stack.push(element);
            }
            pos = index + 1;
        } else {
            let next = input[pos..].find('<').map(|offset| pos + offset).unwrap_or(bytes.len());
            let raw_text = &input[pos..next];
            if !raw_text.trim().is_empty() {
                let decoded = unescape_xml(raw_text);
                stack.last_mut().expect("text outside root element").text.push_str(&decoded);
            }
            pos = next;
        }
    }
    assert!(stack.is_empty(), "unclosed elements: {:?}", stack.iter().map(|e| &e.tag).collect::<Vec<_>>());
    root.expect("XML document has no root element")
}

fn percent_decode_uri(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            assert!(index + 2 < bytes.len(), "truncated percent escape in {src:?}");
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).expect("hex digits utf8");
            let value = u8::from_str_radix(hex, 16).unwrap_or_else(|_| panic!("bad percent escape %{hex}"));
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("percent-encoded URI must decode to valid UTF-8")
}

fn decode_file_uri(src: &str) -> PathBuf {
    assert!(src.starts_with("file:///"), "local file URI must start with file:///: {src}");
    assert!(!src.starts_with("file:////"), "unexpected extra slash in URI: {src}");
    assert!(src.is_ascii(), "URI must be ASCII percent-encoded: {src}");
    for raw in [" ", "#", "?", "&", "\"", "'", "<", ">", "\\", "\n", "\t", "\r"] {
        assert!(!src.contains(raw), "raw {raw:?} must be percent-encoded/escaped in URI: {src}");
    }
    assert!(!src.contains("&amp;"), "URI must be encoded before XML escaping: {src}");
    let decoded = percent_decode_uri(&src["file://".len()..]);
    #[cfg(windows)]
    {
        let drive_path = decoded.strip_prefix('/').unwrap();
        assert!(drive_path.as_bytes()[0].is_ascii_alphabetic() && drive_path[1..].starts_with(":/"));
        Path::new(drive_path).canonicalize().expect("resolve Windows media URI")
    }
    #[cfg(not(windows))]
    PathBuf::from(decoded)
}

fn clip(asset_id: Uuid, start_frame: i64, in_frame: i64, out_frame: i64) -> Clip {
    Clip {
        id: Uuid::new_v4(),
        asset_id,
        in_frame,
        out_frame,
        start_frame,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    }
}

fn asset(id: Uuid, name: &str, path: &Path, width: u32, height: u32, frames: i64, has_audio: bool) -> Asset {
    Asset {
        id,
        name: name.to_string(),
        extension: "mov".into(),
        width,
        height,
        frames,
        has_audio,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: Some(path.to_path_buf()),
        workspace_rel: None,
    }
}

fn caption(id: Uuid, start_frame: i64, end_frame: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id,
        start_frame,
        end_frame,
        text: text.to_string(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn overlay(id: Uuid, source: OverlaySource, start_frame: i64, end_frame: i64, track: usize) -> Overlay {
    Overlay {
        id,
        track,
        source,
        start_frame,
        end_frame,
        mode: if track == 1 { OverlayMode::Pip } else { OverlayMode::Full },
        x: 72,
        y: 8,
        width_pct: 24,
        opacity: 100,
        fade_frames: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: -96.0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Frac {
    num: i128,
    den: i128,
}

impl Frac {
    fn new(mut num: i128, mut den: i128) -> Self {
        assert!(den != 0);
        if den < 0 {
            num = -num;
            den = -den;
        }
        fn gcd(mut a: i128, mut b: i128) -> i128 {
            a = a.abs();
            b = b.abs();
            while b != 0 {
                let rem = a % b;
                a = b;
                b = rem;
            }
            a.max(1)
        }
        let g = gcd(num, den);
        Self { num: num / g, den: den / g }
    }

    fn parse_time(raw: &str) -> Self {
        let trimmed = raw.trim();
        let numeric = trimmed.strip_suffix('s').unwrap_or_else(|| panic!("not an FCPXML time: {raw:?}"));
        if let Some((num, den)) = numeric.split_once('/') {
            Self::new(
                num.parse().unwrap_or_else(|_| panic!("bad time numerator in {raw:?}")),
                den.parse().unwrap_or_else(|_| panic!("bad time denominator in {raw:?}")),
            )
        } else {
            let value: i128 = numeric.parse().unwrap_or_else(|_| panic!("bad time in {raw:?}"));
            Self::new(value, 1)
        }
    }

    fn sub(self, other: Self) -> Self {
        Self::new(self.num * other.den - other.num * self.den, self.den * other.den)
    }

    fn mul(self, other: Self) -> Self {
        Self::new(self.num * other.num, self.den * other.den)
    }

    fn frames(self, rate: Rate) -> Self {
        self.mul(Self::new(i128::from(rate.num), i128::from(rate.den)))
    }

    fn add(self, other: Self) -> Self {
        Self::new(self.num * other.den + other.num * self.den, self.den * other.den)
    }
}

fn sequence_and_spine(root: &Element) -> (&Element, &Element) {
    let sequence = root
        .child("library")
        .and_then(|lib| lib.child("event"))
        .and_then(|ev| ev.child("project"))
        .and_then(|proj| proj.child("sequence"))
        .expect("sequence");
    let spine = sequence.child("spine").expect("spine");
    (sequence, spine)
}

fn title_text(title: &Element) -> &str {
    title
        .child("text")
        .and_then(|text| text.child("text-style"))
        .map(|style| style.text.as_str())
        .expect("title text")
}

fn sound_fixture(id: Uuid, name: &str, duration_ms: u32) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: name.to_string(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }
}

async fn build_t01_fixture(base: &Path) -> (Store, Arc<Workspace>, Project, Revision) {
    let store = Store::open(&base.join("data")).expect("open store");
    let created = store.create("T01 handoff fixture".into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let mut project = workspace.snapshot().await;

    let media_dir = base.join("media");
    fs::create_dir_all(&media_dir).expect("create media dir");
    let path_a = media_dir.join("A.mov");
    let path_b = media_dir.join("B.mov");
    fs::write(&path_a, b"fixture A").expect("write A");
    fs::write(&path_b, b"fixture B").expect("write B");

    let a_id = Uuid::from_u128(0xA001);
    let b_id = Uuid::from_u128(0xB002);
    let music_id = Uuid::from_u128(0xC003);
    let sound_path = workspace.sound_path(music_id);
    fs::create_dir_all(sound_path.parent().expect("sound parent")).expect("sound dir");
    fs::write(&sound_path, b"fixture music").expect("write music");

    project.name = "T01 handoff fixture".into();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![
        asset(a_id, "A.mov", &path_a, 1920, 1080, 1500, true),
        asset(b_id, "B.mov", &path_b, 1920, 1080, 1500, true),
    ];
    project.artwork = Vec::new();
    project.sounds = vec![sound_fixture(music_id, "M.wav", 60_000)];
    project.revisions.clear();
    project.previews.clear();

    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "测试".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![
            clip(a_id, 0, 50, 550),
            clip(b_id, 500, 100, 475),
            clip(a_id, 875, 650, 1150),
            clip(b_id, 1375, 600, 1100),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 1875,
        focus_frame: 0,
        mix: Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![Cue::from_parts(music_id, "music", 10_000, 0, 0, 60_000, -12.0, 0, 0).unwrap()],
        },
        overlays: vec![Overlay {
            id: Uuid::new_v4(),
            track: 1,
            source: OverlaySource::Asset { id: b_id, in_frame: 1125 },
            start_frame: 800,
            end_frame: 950,
            mode: OverlayMode::Pip,
            x: 72,
            y: 8,
            width_pct: 24,
            opacity: 100,
            fade_frames: 0,
            scale: 1.0,
            focus_x: 50,
            focus_y: 50,
            speed: 1.0,
            gain_db: -96.0,
        }],
        captions: vec![
            caption(Uuid::new_v4(), 100, 175, "今天讲三个问题"),
            caption(Uuid::new_v4(), 850, 925, "打开设置，选择导出"),
        ],
    };
    project.revisions.push(revision.clone());
    project.current = Some(revision.id);
    (store, workspace, project, revision)
}

const ANCHOR_A: Uuid = Uuid::from_u128(0xA101);
const ANCHOR_B: Uuid = Uuid::from_u128(0xB102);
const ANCHOR_MUSIC: Uuid = Uuid::from_u128(0xC103);
const ANCHOR_MISSING: Uuid = Uuid::from_u128(0xDEAD);

async fn build_anchor_fixture(
    base: &Path,
    clips: Vec<Clip>,
    overlays: Vec<Overlay>,
    captions: Vec<Caption>,
    cues: Vec<Cue>,
) -> (Store, Arc<Workspace>, Project, Revision) {
    let store = Store::open(&base.join("data")).expect("open store");
    let created = store.create("锚点测试".into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let mut project = workspace.snapshot().await;

    let media_dir = base.join("media");
    fs::create_dir_all(&media_dir).expect("create media dir");
    let path_a = media_dir.join("A.mov");
    let path_b = media_dir.join("B.mov");
    fs::write(&path_a, b"fixture A").expect("write A");
    fs::write(&path_b, b"fixture B").expect("write B");
    let sound_path = workspace.sound_path(ANCHOR_MUSIC);
    fs::create_dir_all(sound_path.parent().expect("sound parent")).expect("sound dir");
    fs::write(&sound_path, b"fixture music").expect("write music");

    project.name = "锚点测试".into();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![
        asset(ANCHOR_A, "A.mov", &path_a, 1920, 1080, 2000, true),
        asset(ANCHOR_B, "B.mov", &path_b, 1280, 720, 2000, true),
    ];
    project.artwork = Vec::new();
    project.sounds = vec![sound_fixture(ANCHOR_MUSIC, "M.wav", 60_000)];
    project.revisions.clear();
    project.previews.clear();

    let frames = clips.iter().map(Clip::end_frame).max().unwrap_or(0).max(1);
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "测试".into(),
        turn_id: Uuid::new_v4(),
        clips,
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames,
        focus_frame: 0,
        mix: Mix { source_gain_db: 0.0, duck_music: false, cues },
        overlays,
        captions,
    };
    project.revisions.push(revision.clone());
    project.current = Some(revision.id);
    (store, workspace, project, revision)
}

async fn build_special_fixture(base: &Path) -> (Store, Arc<Workspace>, Project, Revision) {
    let store = Store::open(&base.join("data")).expect("open store");
    let created = store.create(PROJECT_NAME.to_string()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let mut project = workspace.snapshot().await;
    project.name = PROJECT_NAME.to_string();

    let media_dir = base.join(MEDIA_DIR);
    fs::create_dir_all(&media_dir).expect("create media dir");
    let path_a = media_dir.join(FILE_A_NAME);
    let path_b = media_dir.join(FILE_B_NAME);
    let path_unused = media_dir.join("未使用 & 隐藏 #99.mov");
    fs::write(&path_a, b"fixture a").expect("write A");
    fs::write(&path_b, b"fixture b").expect("write B");
    fs::write(&path_unused, b"fixture unused").expect("write unused");

    let a_id = Uuid::new_v4();
    let b_id = Uuid::new_v4();
    let unused_id = Uuid::new_v4();
    let art_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();

    let art_dir = workspace.dir.join("artwork");
    fs::create_dir_all(&art_dir).expect("create artwork dir");
    let art_path = art_dir.join(format!("{art_id}.jpg"));
    fs::write(&art_path, b"fixture jpg").expect("write art");
    let sound_path = workspace.sound_path(sound_id);
    fs::create_dir_all(sound_path.parent().expect("sound parent")).expect("create sounds dir");
    fs::write(&sound_path, b"fixture flac").expect("write sound");

    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![
        asset(a_id, FILE_A_NAME, &path_a, 1920, 1080, 500, true),
        asset(b_id, FILE_B_NAME, &path_b, 1280, 720, 400, false),
        asset(unused_id, "未使用 & <隐藏> #99.mov", &path_unused, 640, 360, 100, true),
    ];
    project.artwork = vec![Artwork {
        id: art_id,
        name: ART_NAME.to_string(),
        model: None,
        width: 800,
        height: 600,
        workspace_rel: None,
    }];
    project.sounds = vec![Sound {
        id: sound_id,
        turn_id: None,
        name: SOUND_NAME.to_string(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 5000,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }];

    let mix: Mix = serde_json::from_value(json!({
        "cues": [{
            "sound_id": sound_id,
            "role": "music",
            "at_ms": 1000,
            "in_ms": 0,
            "duration_ms": 2000,
            "gain_db": -6.0,
            "fade_in_ms": 0,
            "fade_out_ms": 0,
        }]
    }))
    .expect("deserialize mix");

    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "测试".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![
            clip(a_id, 0, 0, 125),
            clip(b_id, 125, 10, 85),
            clip(a_id, 200, 150, 275),
            clip(b_id, 325, 100, 150),
        ],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 375,
        focus_frame: 0,
        mix,
        overlays: vec![
            overlay(
                Uuid::new_v4(),
                OverlaySource::Asset { id: a_id, in_frame: 130 },
                50,
                100,
                1,
            ),
            overlay(
                Uuid::new_v4(),
                OverlaySource::Image { id: art_id },
                130,
                180,
                2,
            ),
        ],
        captions: vec![
            caption(Uuid::new_v4(), 20, 40, CAPTION_1),
            caption(Uuid::new_v4(), 140, 170, CAPTION_2),
        ],
    };
    project.revisions.push(revision.clone());
    project.current = Some(revision.id);
    project.previews.clear();
    (store, workspace, project, revision)
}

fn resource_maps<'a>(
    resources: &'a Element,
) -> (
    HashMap<String, &'a Element>,
    HashMap<String, &'a Element>,
    HashMap<String, &'a Element>,
) {
    let mut formats = HashMap::new();
    let mut assets = HashMap::new();
    let mut effects = HashMap::new();
    for child in &resources.children {
        let id = child.attr("id").unwrap_or_else(|| panic!("resource <{}> missing id", child.tag)).to_string();
        match child.tag.as_str() {
            "format" => assert!(formats.insert(id, child).is_none(), "duplicate format id"),
            "asset" => assert!(assets.insert(id, child).is_none(), "duplicate asset id"),
            "effect" => assert!(effects.insert(id, child).is_none(), "duplicate effect id"),
            other => panic!("unexpected resource tag <{other}>"),
        }
    }
    (formats, assets, effects)
}

fn all_elements<'a>(element: &'a Element, out: &mut Vec<&'a Element>) {
    out.push(element);
    for child in &element.children {
        all_elements(child, out);
    }
}

fn assert_reference_integrity(root: &Element, resources: &Element) {
    let formats = resource_maps(resources).0;
    let mut elements = Vec::new();
    all_elements(root, &mut elements);
    let mut all_ids = HashSet::new();
    for element in &elements {
        if let Some(id) = element.attr("id") {
            assert!(all_ids.insert(id.to_string()), "duplicate XML id {id:?}");
        }
    }
    let asset_or_effect_ids: HashSet<String> = resources
        .children
        .iter()
        .filter(|element| element.tag == "asset" || element.tag == "effect")
        .map(|element| element.attr("id").unwrap().to_string())
        .collect();
    let style_ids: HashSet<String> = descendants(root, "text-style-def")
        .into_iter()
        .filter_map(|element| element.attr("id").map(str::to_string))
        .collect();
    let mut used_resource_ids = HashSet::new();
    for element in &elements {
        if let Some(format_id) = element.attr("format") {
            assert!(formats.contains_key(format_id), "dangling format ref {format_id:?}");
            used_resource_ids.insert(format_id.to_string());
        }
        if let Some(reference) = element.attr("ref") {
            if element.tag == "text-style" {
                assert!(style_ids.contains(reference), "dangling text-style ref {reference:?}");
            } else {
                assert!(
                    asset_or_effect_ids.contains(reference),
                    "<{}> ref {reference:?} does not resolve to asset/effect",
                    element.tag
                );
                used_resource_ids.insert(reference.to_string());
            }
        }
        if let Some(lane) = element.attr("lane") {
            assert!(lane.parse::<i64>().is_ok(), "<{}> lane {lane:?} must be an integer", element.tag);
        }
    }
    for element in resources.children.iter() {
        let id = element.attr("id").unwrap();
        assert!(used_resource_ids.contains(id), "unused resource id {id:?} (<{}>)", element.tag);
    }
}

#[tokio::test]
async fn exports_special_names_encoded_uris_and_separate_source_formats() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, project, revision) = build_special_fixture(temp.path()).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);

    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE fcpxml>\n<fcpxml version=\"1.10\">"));
    assert!(xml.contains("&amp; &lt;标题&gt; &quot;引号&quot; &apos;单引号&apos; 100%# 中文"));
    assert!(xml.contains("&amp; &lt;文本&gt; &quot;引号&quot; &apos;单引号&apos; 100%# 中文"));
    assert!(xml.contains("100%# 中文&#10;第二行&#9;制表&#13;回车"));
    assert!(!xml.contains("中文\n第二行"));
    assert!(xml.contains("%E7%B4%A0%E6%9D%90"));
    assert!(xml.contains("%E4%B8%BB%E8%AE%B2"));
    assert!(xml.contains("%25"));
    assert!(xml.contains("%23"));
    assert!(xml.contains("%26"));
    assert!(xml.contains("%27"));
    #[cfg(unix)]
    {
        assert!(xml.contains("%3F"));
        assert!(xml.contains("%22"));
        assert!(xml.contains("%5C"), "POSIX backslash must be encoded as %5C: {xml}");
    }

    let root = parse_xml(&xml);
    assert_eq!(root.tag, "fcpxml");
    assert_eq!(root.attr("version"), Some("1.10"));
    let resources = root.child("resources").expect("resources");
    let (formats, assets, effects) = resource_maps(resources);
    assert_eq!(formats.len(), 4, "sequence + A(1920x1080) + B(1280x720) + image(800x600)");
    assert_eq!(assets.len(), 4, "A + B + image + sound; unused asset must be omitted");
    assert_eq!(effects.len(), 1);
    assert_reference_integrity(&root, resources);

    let library = root.child("library").expect("library");
    let event = library.child("event").expect("event");
    assert_eq!(event.attr("name"), Some(PROJECT_NAME));
    let project_element = event.child("project").expect("project");
    assert_eq!(project_element.attr("name"), Some(format!("{PROJECT_NAME} v1").as_str()));
    let sequence = project_element.child("sequence").expect("sequence");
    assert_eq!(sequence.attr("format"), Some("r1"));
    assert_eq!(sequence.attr("duration"), Some("375/25s"));
    assert_eq!(sequence.attr("tcStart"), Some("0s"));
    assert_eq!(sequence.attr("tcFormat"), Some("NDF"));

    let sequence_format = formats.get("r1").expect("sequence format");
    assert_eq!(sequence_format.attr("frameDuration"), Some("1/25s"));
    assert_eq!(sequence_format.attr("width"), Some("1920"));
    assert_eq!(sequence_format.attr("height"), Some("1080"));

    let asset_by_name = |name: &str| -> &Element {
        assets
            .values()
            .copied()
            .find(|asset| asset.attr("name") == Some(name))
            .unwrap_or_else(|| panic!("asset resource {name:?} missing"))
    };
    let asset_a = asset_by_name(FILE_A_NAME);
    let asset_b = asset_by_name(FILE_B_NAME);
    let asset_art = asset_by_name(ART_NAME);
    let asset_sound = asset_by_name(SOUND_NAME);
    assert!(!assets.values().any(|asset| asset.attr("name") == Some("未使用 & <隐藏> #99.mov")));

    let assert_visual_asset = |asset: &Element, expected_w: &str, expected_h: &str| -> String {
        let format_id = asset.attr("format").expect("visual asset needs source format").to_string();
        assert_ne!(format_id, "r1", "asset must not reuse the sequence format");
        let format = formats.get(&format_id).unwrap_or_else(|| panic!("format {format_id:?} missing"));
        assert_eq!(format.attr("frameDuration"), Some("1/25s"));
        assert_eq!(format.attr("width"), Some(expected_w));
        assert_eq!(format.attr("height"), Some(expected_h));
        assert_eq!(asset.attr("hasVideo"), Some("1"));
        format_id
    };
    let format_a = assert_visual_asset(asset_a, "1920", "1080");
    let format_b = assert_visual_asset(asset_b, "1280", "720");
    let format_art = assert_visual_asset(asset_art, "800", "600");
    assert_ne!(format_a, format_b, "different source dimensions need separate source formats");
    assert_ne!(format_art, format_a);
    assert_ne!(format_art, format_b);
    assert_eq!(asset_art.attr("duration"), Some("0s"));
    assert_eq!(asset_art.attr("hasAudio"), Some("0"));
    assert_eq!(asset_a.attr("hasAudio"), Some("1"));
    assert_eq!(asset_b.attr("hasAudio"), Some("0"));
    assert!(asset_sound.attr("format").is_none(), "audio-only asset omits format per DTD #IMPLIED");
    assert_eq!(asset_sound.attr("hasVideo"), Some("0"));
    assert_eq!(asset_sound.attr("hasAudio"), Some("1"));
    assert_eq!(asset_sound.attr("duration"), Some("5000/1000s"));

    let spine = sequence.child("spine").expect("spine");
    let main_clips = spine.children_named("asset-clip");
    assert_eq!(main_clips.len(), 4);
    let expected_main = [
        ("0/25s", "0/25s", "125/25s", format!("{FILE_A_NAME} #1"), asset_a.attr("id").unwrap()),
        ("125/25s", "10/25s", "75/25s", format!("{FILE_B_NAME} #2"), asset_b.attr("id").unwrap()),
        ("200/25s", "150/25s", "125/25s", format!("{FILE_A_NAME} #3"), asset_a.attr("id").unwrap()),
        ("325/25s", "100/25s", "50/25s", format!("{FILE_B_NAME} #4"), asset_b.attr("id").unwrap()),
    ];
    for (clip_element, (offset, start, duration, name, ref_id)) in main_clips.iter().zip(expected_main.iter()) {
        assert_eq!(clip_element.attr("offset"), Some(*offset));
        assert_eq!(clip_element.attr("start"), Some(*start));
        assert_eq!(clip_element.attr("duration"), Some(*duration));
        assert_eq!(clip_element.attr("name"), Some(name.as_str()));
        assert_eq!(clip_element.attr("ref"), Some(*ref_id));
    }
    assert_eq!(main_clips[0].attr("ref"), main_clips[2].attr("ref"));
    assert_eq!(main_clips[1].attr("ref"), main_clips[3].attr("ref"));
    assert_ne!(main_clips[0].attr("ref"), main_clips[1].attr("ref"));

    let nested_asset_clips = descendants(&resources, "asset-clip");
    assert!(nested_asset_clips.is_empty());
    let connected_asset_clips: Vec<&Element> = main_clips
        .iter()
        .flat_map(|clip| clip.children.iter().filter(|child| child.tag == "asset-clip"))
        .collect();
    assert_eq!(connected_asset_clips.len(), 2);
    let overlay_asset = connected_asset_clips
        .iter()
        .find(|clip| clip.attrs.get("lane").is_some_and(|lane| lane.parse::<i64>().is_ok_and(|v| v > 0)))
        .expect("overlay asset clip");
    assert_eq!(overlay_asset.attr("lane"), Some("1"));
    assert_eq!(overlay_asset.attr("ref"), main_clips[0].attr("ref"));
    assert_eq!(overlay_asset.attr("offset"), Some("50/25s"));
    assert_eq!(overlay_asset.attr("duration"), Some("50/25s"));
    let image_video = main_clips[1]
        .children
        .iter()
        .find(|child| child.tag == "video")
        .expect("image overlay video element");
    assert_eq!(image_video.attr("ref"), asset_art.attr("id"));
    assert_eq!(image_video.attr("lane"), Some("2"));
    assert_eq!(image_video.attr("offset"), Some("5/25s"));
    assert_eq!(image_video.attr("duration"), Some("50/25s"));

    let sound_clip = main_clips[0]
        .children
        .iter()
        .find(|child| child.tag == "asset-clip" && child.attr("lane") == Some("-1"))
        .expect("sound clip");
    assert_eq!(sound_clip.attr("ref"), asset_sound.attr("id"));
    assert_eq!(sound_clip.attr("name"), Some(SOUND_NAME));
    assert_eq!(sound_clip.attr("offset"), Some("1000/1000s"));
    assert_eq!(sound_clip.attr("start"), Some("0/1000s"));
    assert_eq!(sound_clip.attr("duration"), Some("2000/1000s"));

    let titles: Vec<&Element> = main_clips
        .iter()
        .flat_map(|clip| clip.children.iter().filter(|child| child.tag == "title"))
        .collect();
    assert_eq!(titles.len(), 2);
    assert_eq!(titles[0].attr("ref"), Some("r_title"));
    assert_eq!(titles[1].attr("ref"), Some("r_title"));
    assert_eq!(titles[0].attr("lane"), Some("3"));
    assert_eq!(titles[1].attr("lane"), Some("3"));
    assert_eq!(titles[0].attr("offset"), Some("20/25s"));
    assert_eq!(titles[1].attr("offset"), Some("15/25s"));
    assert_eq!(titles[0].attr("duration"), Some("20/25s"));
    assert_eq!(titles[1].attr("duration"), Some("30/25s"));
    let caption_texts: HashSet<String> = descendants(&root, "text-style")
        .into_iter()
        .filter(|style| !style.text.is_empty())
        .map(|style| style.text.clone())
        .collect();
    assert_eq!(
        caption_texts,
        HashSet::from([CAPTION_1.to_string(), CAPTION_2.to_string()])
    );

    let media_reps = descendants(&root, "media-rep");
    assert_eq!(media_reps.len(), 4);
    let mut uris = HashSet::new();
    let mut decoded_paths = HashSet::new();
    for media_rep in &media_reps {
        assert_eq!(media_rep.attr("kind"), Some("original-media"));
        let src = media_rep.attr("src").expect("media src");
        assert!(uris.insert(src.to_string()), "duplicate media-rep src {src}");
        let decoded = decode_file_uri(src);
        assert!(decoded.is_file(), "decoded media path must exist: {}", decoded.display());
        decoded_paths.insert(decoded);
    }
    let art_path = workspace.dir.join("artwork").join(format!("{}.jpg", project.artwork[0].id));
    let sound_path = workspace.sound_path(project.sounds[0].id);
    let media_dir = temp.path().join(MEDIA_DIR);
    #[cfg(windows)]
    let media_dir = media_dir.canonicalize().unwrap();
    let expected_paths: HashSet<PathBuf> = HashSet::from([
        media_dir.join(FILE_A_NAME),
        media_dir.join(FILE_B_NAME),
        art_path,
        sound_path,
    ]);
    assert_eq!(decoded_paths, expected_paths);

    let srt = render::export_srt(&revision);
    assert_eq!(
        srt,
        format!(
            "1\n00:00:00,800 --> 00:00:01,600\n{CAPTION_1}\n\n2\n00:00:05,600 --> 00:00:06,800\n{CAPTION_2}\n\n"
        )
    );
    assert!(srt.contains("& <文本>"));
}

#[tokio::test]
async fn deduplicates_shared_media_and_emits_no_unused_effect_or_resources() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&temp.path().join("data")).expect("open store");
    let created = store.create("去重测试".into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let mut project = workspace.snapshot().await;

    let shared_dir = temp.path().join("共享 目录 50%#1");
    fs::create_dir_all(&shared_dir).expect("shared dir");
    let shared_path = shared_dir.join("共享 素材 50%#1 & x.mov");
    fs::write(&shared_path, b"shared").expect("shared file");

    let asset_1 = Uuid::new_v4();
    let asset_2 = Uuid::new_v4();
    let unused_art = Uuid::new_v4();
    let unused_sound = Uuid::new_v4();
    project.name = "去重测试".into();
    project.rate = Some(Rate { num: 30_000, den: 1001 });
    project.assets = vec![
        asset(asset_1, "共享素材一", &shared_path, 640, 360, 300, true),
        asset(asset_2, "共享素材二", &shared_path, 640, 360, 300, true),
    ];
    project.artwork = vec![Artwork {
        id: unused_art,
        name: "未用图片".into(),
        model: None,
        width: 100,
        height: 100,
        workspace_rel: None,
    }];
    project.sounds = vec![Sound {
        id: unused_sound,
        turn_id: None,
        name: "未用声音".into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 1000,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }];
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "测试".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip(asset_1, 0, 0, 40), clip(asset_2, 40, 10, 60)],
        rate: Rate { num: 30_000, den: 1001 },
        width: 1280,
        height: 720,
        frames: 90,
        focus_frame: 0,
        mix: Mix::default(),
        overlays: Vec::new(),
        captions: Vec::new(),
    };
    project.revisions.push(revision.clone());
    project.current = Some(revision.id);

    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    let (formats, assets, effects) = resource_maps(resources);
    assert_eq!(formats.len(), 2, "sequence format + one shared source format");
    assert_eq!(assets.len(), 1, "same media path must not create duplicate asset resources");
    assert!(effects.is_empty(), "no captions means no unused title effect");
    assert_reference_integrity(&root, resources);

    let sequence = root
        .child("library")
        .and_then(|library| library.child("event"))
        .and_then(|event| event.child("project"))
        .and_then(|project| project.child("sequence"))
        .expect("sequence");
    assert_eq!(sequence.attr("format"), Some("r1"));
    assert_eq!(formats["r1"].attr("frameDuration"), Some("1001/30000s"));
    assert_eq!(formats["r1"].attr("width"), Some("1280"));
    assert_eq!(formats["r1"].attr("height"), Some("720"));

    let source_format = formats.values().find(|format| format.attr("id") != Some("r1")).expect("source format");
    assert_eq!(source_format.attr("frameDuration"), Some("1001/30000s"));
    assert_eq!(source_format.attr("width"), Some("640"));
    assert_eq!(source_format.attr("height"), Some("360"));
    let asset_resource = assets.values().next().expect("shared asset");
    assert_eq!(asset_resource.attr("format"), source_format.attr("id"));
    assert_eq!(asset_resource.attr("name"), Some("共享素材一"));

    let spine = sequence.child("spine").expect("spine");
    let main_clips = spine.children_named("asset-clip");
    assert_eq!(main_clips.len(), 2);
    assert_eq!(main_clips[0].attr("ref"), asset_resource.attr("id"));
    assert_eq!(main_clips[1].attr("ref"), asset_resource.attr("id"));
    assert_eq!(main_clips[0].attr("name"), Some("共享素材一 #1"));
    assert_eq!(main_clips[1].attr("name"), Some("共享素材二 #2"));

    let media_reps = descendants(&root, "media-rep");
    assert_eq!(media_reps.len(), 1);
    #[cfg(windows)]
    let shared_path = shared_path.canonicalize().unwrap();
    assert_eq!(decode_file_uri(media_reps[0].attr("src").expect("src")), shared_path);
    assert!(render::export_srt(&revision).is_empty());
}

#[tokio::test]
async fn keeps_same_physical_path_resources_separate_across_media_categories() {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&temp.path().join("data")).expect("open store");
    let created = store.create("跨类别同路径".into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    let mut project = workspace.snapshot().await;

    let art_id = Uuid::new_v4();
    let video_on_art_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let video_on_sound_id = Uuid::new_v4();
    let art_path = workspace.dir.join("artwork").join(format!("{art_id}.jpg"));
    fs::create_dir_all(art_path.parent().expect("art parent")).expect("art dir");
    fs::write(&art_path, b"shared art path").expect("write art file");
    let sound_path = workspace.sound_path(sound_id);
    fs::create_dir_all(sound_path.parent().expect("sound parent")).expect("sound dir");
    fs::write(&sound_path, b"shared sound path").expect("write sound file");

    project.name = "跨类别同路径".into();
    project.rate = Some(Rate { num: 25, den: 1 });
    project.assets = vec![
        asset(video_on_art_id, "视频引用图片路径", &art_path, 1920, 1080, 300, true),
        asset(video_on_sound_id, "视频引用声音路径", &sound_path, 1280, 720, 200, true),
    ];
    project.artwork = vec![Artwork {
        id: art_id,
        name: "图片资源".into(),
        model: None,
        width: 800,
        height: 600,
        workspace_rel: None,
    }];
    project.sounds = vec![Sound {
        id: sound_id,
        turn_id: None,
        name: "声音资源".into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 2000,
            lufs: None,
            true_peak_db: None,
            strongest_ms: 0,
            rms_bin_ms: 0,
            attacks_ms: Vec::new(),
            quiet_ms: Vec::new(),
            rms_db: Vec::new(),
        },
        workspace_rel: None,
    }];
    let mix: Mix = serde_json::from_value(json!({
        "cues": [{
            "sound_id": sound_id,
            "role": "music",
            "at_ms": 0,
            "in_ms": 0,
            "duration_ms": 1000,
            "gain_db": 0.0,
            "fade_in_ms": 0,
            "fade_out_ms": 0,
        }]
    }))
    .expect("deserialize mix");
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "测试".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip(video_on_art_id, 0, 0, 100), clip(video_on_sound_id, 100, 0, 50)],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 150,
        focus_frame: 0,
        mix,
        overlays: vec![overlay(Uuid::new_v4(), OverlaySource::Image { id: art_id }, 20, 60, 1)],
        captions: Vec::new(),
    };
    project.revisions.push(revision.clone());
    project.current = Some(revision.id);

    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    let (formats, assets, effects) = resource_maps(resources);
    assert_eq!(formats.len(), 4, "sequence + two video formats + image format");
    assert_eq!(assets.len(), 4, "two video assets + artwork + sound must stay distinct");
    assert!(effects.is_empty());
    assert_reference_integrity(&root, resources);

    let asset_by_name = |name: &str| -> &Element {
        assets
            .values()
            .copied()
            .find(|asset| asset.attr("name") == Some(name))
            .unwrap_or_else(|| panic!("asset resource {name:?} missing"))
    };
    let video_art = asset_by_name("视频引用图片路径");
    let video_sound = asset_by_name("视频引用声音路径");
    let art = asset_by_name("图片资源");
    let sound = asset_by_name("声音资源");
    let ids: HashSet<&str> = [video_art, video_sound, art, sound]
        .into_iter()
        .map(|element| element.attr("id").unwrap())
        .collect();
    assert_eq!(ids.len(), 4, "cross-category resources need distinct IDs");

    assert_eq!(video_art.attr("hasVideo"), Some("1"));
    assert_eq!(video_art.attr("hasAudio"), Some("1"));
    assert_eq!(video_art.attr("duration"), Some("300/25s"));
    let video_art_format = video_art.attr("format").expect("video format");
    assert_eq!(formats[video_art_format].attr("width"), Some("1920"));
    assert_eq!(formats[video_art_format].attr("height"), Some("1080"));

    assert_eq!(art.attr("hasVideo"), Some("1"));
    assert_eq!(art.attr("hasAudio"), Some("0"));
    assert_eq!(art.attr("duration"), Some("0s"));
    let art_format = art.attr("format").expect("image format");
    assert_ne!(art_format, video_art_format);
    assert_eq!(formats[art_format].attr("width"), Some("800"));
    assert_eq!(formats[art_format].attr("height"), Some("600"));

    assert_eq!(video_sound.attr("hasVideo"), Some("1"));
    assert_eq!(video_sound.attr("hasAudio"), Some("1"));
    assert_eq!(video_sound.attr("duration"), Some("200/25s"));
    let video_sound_format = video_sound.attr("format").expect("video format");
    assert_eq!(formats[video_sound_format].attr("width"), Some("1280"));
    assert_eq!(formats[video_sound_format].attr("height"), Some("720"));

    assert_eq!(sound.attr("hasVideo"), Some("0"));
    assert_eq!(sound.attr("hasAudio"), Some("1"));
    assert_eq!(sound.attr("duration"), Some("2000/1000s"));
    assert!(sound.attr("format").is_none(), "sound must not inherit video format from shared path");

    let sequence = root
        .child("library")
        .and_then(|library| library.child("event"))
        .and_then(|event| event.child("project"))
        .and_then(|project| project.child("sequence"))
        .expect("sequence");
    let spine = sequence.child("spine").expect("spine");
    let main_clips = spine.children_named("asset-clip");
    assert_eq!(main_clips.len(), 2);
    assert_eq!(main_clips[0].attr("ref"), video_art.attr("id"));
    assert_eq!(main_clips[1].attr("ref"), video_sound.attr("id"));

    let overlay_video = main_clips[0]
        .children
        .iter()
        .find(|child| child.tag == "video")
        .expect("overlay video element");
    assert_eq!(overlay_video.attr("ref"), art.attr("id"));
    let sound_clip = main_clips[0]
        .children
        .iter()
        .find(|child| child.tag == "asset-clip" && child.attr("lane") == Some("-1"))
        .expect("sound clip");
    assert_eq!(sound_clip.attr("ref"), sound.attr("id"));
    assert_ne!(sound_clip.attr("ref"), video_sound.attr("id"));

    let media_reps = descendants(&root, "media-rep");
    assert_eq!(media_reps.len(), 4, "each category keeps its own media-rep");
    let mut path_counts: HashMap<PathBuf, usize> = HashMap::new();
    for media_rep in media_reps {
        let decoded = decode_file_uri(media_rep.attr("src").expect("src"));
        assert!(decoded.is_file());
        *path_counts.entry(decoded).or_insert(0) += 1;
    }
    assert_eq!(path_counts.get(&art_path), Some(&2), "video asset and artwork both reference art path");
    assert_eq!(
        path_counts.get(&sound_path),
        Some(&2),
        "video asset and sound both reference sound path"
    );
}

fn resource_asset_by_name<'a>(assets: &HashMap<String, &'a Element>, name: &str) -> &'a Element {
    assets
        .values()
        .copied()
        .find(|asset| asset.attr("name") == Some(name))
        .unwrap_or_else(|| panic!("asset resource {name:?} missing"))
}

fn assert_linear_time_map(
    time_map: &Element,
    rate: Rate,
    expected_t0: Frac,
    expected_v0: Frac,
    expected_t1: Frac,
    expected_v1: Frac,
) {
    let points = time_map.children_named("timept");
    assert_eq!(points.len(), 2, "timeMap must have two linear endpoints");
    let t0 = Frac::parse_time(points[0].attr("time").expect("timept time")).frames(rate);
    let v0 = Frac::parse_time(points[0].attr("value").expect("timept value")).frames(rate);
    let t1 = Frac::parse_time(points[1].attr("time").expect("timept time")).frames(rate);
    let v1 = Frac::parse_time(points[1].attr("value").expect("timept value")).frames(rate);
    assert_eq!((t0, v0), (expected_t0, expected_v0), "timeMap first point");
    assert_eq!((t1, v1), (expected_t1, expected_v1), "timeMap last point");
}

fn assert_maps_linearly(
    time_map: &Element,
    rate: Rate,
    at_time_frames: Frac,
    expected_source_frames: Frac,
) {
    let points = time_map.children_named("timept");
    let t0 = Frac::parse_time(points[0].attr("time").expect("timept time")).frames(rate);
    let v0 = Frac::parse_time(points[0].attr("value").expect("timept value")).frames(rate);
    let t1 = Frac::parse_time(points[1].attr("time").expect("timept time")).frames(rate);
    let v1 = Frac::parse_time(points[1].attr("value").expect("timept value")).frames(rate);
    let lhs = at_time_frames.sub(t0).mul(v1.sub(v0));
    let rhs = expected_source_frames.sub(v0).mul(t1.sub(t0));
    assert_eq!(lhs, rhs, "linear mapping mismatch");
}

#[tokio::test]
async fn t01_connected_anchors_cross_cut_and_music_lane_match_expected() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, project, revision) = build_t01_fixture(temp.path()).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    let (_formats, assets, _effects) = resource_maps(resources);
    assert_reference_integrity(&root, resources);

    let asset_a = resource_asset_by_name(&assets, "A.mov");
    let asset_b = resource_asset_by_name(&assets, "B.mov");
    let asset_music = resource_asset_by_name(&assets, "M.wav");

    let sequence = root
        .child("library")
        .and_then(|library| library.child("event"))
        .and_then(|event| event.child("project"))
        .and_then(|project| project.child("sequence"))
        .expect("sequence");
    let spine = sequence.child("spine").expect("spine");
    let main_clips = spine.children_named("asset-clip");
    assert_eq!(main_clips.len(), 4);
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["asset-clip", "asset-clip", "asset-clip", "asset-clip"]);
    assert!(spine.children_named("gap").is_empty(), "continuous T01 spine must not gain gaps");
    let expected_main = [
        ("0/25s", "50/25s", "500/25s", asset_a.attr("id").unwrap()),
        ("500/25s", "100/25s", "375/25s", asset_b.attr("id").unwrap()),
        ("875/25s", "650/25s", "500/25s", asset_a.attr("id").unwrap()),
        ("1375/25s", "600/25s", "500/25s", asset_b.attr("id").unwrap()),
    ];
    for (clip, (offset, start, duration, reference)) in main_clips.iter().zip(expected_main.iter()) {
        assert_eq!(clip.attr("offset"), Some(*offset));
        assert_eq!(clip.attr("start"), Some(*start));
        assert_eq!(clip.attr("duration"), Some(*duration));
        assert_eq!(clip.attr("ref"), Some(*reference));
    }

    // ov1 starts at timeline 800 inside c2 [500,875): relative offset 300 (not 300 + c2.in_frame 100).
    let c2_overlays: Vec<&Element> = main_clips[1]
        .children_named("asset-clip")
        .into_iter()
        .filter(|child| child.attr("lane").is_some_and(|lane| lane.starts_with('-')))
        .collect();
    assert!(c2_overlays.is_empty(), "c2 has no negative audio lane");
    let overlay = main_clips[1]
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("ov1 connected to c2");
    assert_eq!(overlay.attr("ref"), asset_b.attr("id"));
    assert_eq!(overlay.attr("offset"), Some("300/25s"));
    assert_eq!(overlay.attr("start"), Some("1125/25s"));
    assert_eq!(overlay.attr("duration"), Some("150/25s"));
    let overlay_abs_start: i64 = 500 + 300;
    let overlay_abs_end = overlay_abs_start + 150;
    assert!(overlay_abs_start < 875 && overlay_abs_end > 875, "ov1 remains continuous across cut 875");
    assert_eq!(overlay.attr("duration"), Some("150/25s"), "cross-cut duration must not be truncated");
    assert_eq!(
        overlay.child("adjust-transform").and_then(|el| el.attr("scale")),
        Some("0.240 0.240")
    );
    assert_eq!(
        overlay.child("adjust-volume").and_then(|el| el.attr("amount")),
        Some("-96dB")
    );
    assert!(main_clips[0].children_named("asset-clip").iter().all(|c| c.attr("lane") != Some("1")));
    assert!(main_clips[2].children_named("asset-clip").iter().all(|c| c.attr("lane") != Some("1")));
    assert!(main_clips[3].children_named("asset-clip").iter().all(|c| c.attr("lane") != Some("1")));

    // Editable captions are titles on lane 2 with parent-relative offsets (no parent in_frame).
    let title_checks = [
        (0usize, "100/25s", "75/25s", "Caption 1", "今天讲三个问题", "ts1"),
        (1usize, "350/25s", "75/25s", "Caption 2", "打开设置，选择导出", "ts2"),
    ];
    for (parent_index, offset, duration, name, text, style_id) in title_checks {
        let titles = main_clips[parent_index].children_named("title");
        assert_eq!(titles.len(), 1, "one caption under parent {parent_index}");
        let title = titles[0];
        assert_eq!(title.attr("ref"), Some("r_title"));
        assert_eq!(title.attr("lane"), Some("2"));
        assert_eq!(title.attr("name"), Some(name));
        assert_eq!(title.attr("offset"), Some(offset));
        assert_eq!(title.attr("duration"), Some(duration));
        let text_el = title.child("text").expect("title text");
        let style_use = text_el.child("text-style").expect("text-style use");
        assert_eq!(style_use.attr("ref"), Some(style_id));
        assert_eq!(style_use.text, text);
        let style_def = title.child("text-style-def").expect("text-style-def");
        assert_eq!(style_def.attr("id"), Some(style_id));
        let style = style_def.child("text-style").expect("style definition");
        assert_eq!(style.attr("font"), Some("PingFang SC"));
        assert_eq!(style.attr("fontSize"), Some("48"));
        assert_eq!(style.attr("fontColor"), Some("1 1 1 1"));
        assert_eq!(style.attr("alignment"), Some("center"));
    }
    assert!(main_clips[2].children_named("title").is_empty());
    assert!(main_clips[3].children_named("title").is_empty());
    // cap2 spans [850,925), crossing the cut at 875, and keeps its full 75-frame duration.
    let cap2_start: i64 = 500 + 350;
    assert!(cap2_start < 875 && cap2_start + 75 > 875);

    // music1 is anchored to c1 with relative 10000ms (250 frames), not + c1.in_frame 50f.
    let music = main_clips[0]
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("music1 on lane -1");
    assert_eq!(music.attr("ref"), asset_music.attr("id"));
    assert_eq!(music.attr("name"), Some("M.wav"));
    assert_eq!(music.attr("offset"), Some("10000/1000s"));
    assert_eq!(music.attr("start"), Some("0/1000s"));
    assert_eq!(music.attr("duration"), Some("60000/1000s"));
    assert_eq!(music.attr("lane"), Some("-1"));
    assert_eq!(music.child("adjust-volume").and_then(|el| el.attr("amount")), Some("-12.0dB"));
    for index in 1..4 {
        assert!(
            main_clips[index]
                .children_named("asset-clip")
                .iter()
                .all(|child| child.attr("lane") != Some("-1")),
            "music must only be emitted once"
        );
    }

    assert_eq!(
        render::export_srt(&revision),
        "1\n00:00:04,000 --> 00:00:07,000\n今天讲三个问题\n\n2\n00:00:34,000 --> 00:00:37,000\n打开设置，选择导出\n\n"
    );
}

#[tokio::test]
async fn multiple_overlays_captions_and_cues_anchor_to_own_parents_with_global_lanes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let clips = vec![
        clip(ANCHOR_A, 0, 10, 110),
        clip(ANCHOR_B, 100, 20, 170),
        clip(ANCHOR_A, 250, 30, 180),
    ];
    let overlays = vec![
        overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_A, in_frame: 200 }, 40, 90, 1),
        overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_B, in_frame: 300 }, 120, 260, 2),
        overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_A, in_frame: 400 }, 300, 360, 1),
    ];
    let captions = vec![
        caption(Uuid::new_v4(), 80, 110, "跨切点"),
        caption(Uuid::new_v4(), 250, 280, "新片段起点"),
    ];
    let cues = vec![
        Cue::from_parts(ANCHOR_MUSIC, "music", 3_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        Cue::from_parts(ANCHOR_MUSIC, "music", 8_000, 500, 0, 2_000, -3.0, 0, 0).unwrap(),
    ];
    let (_store, workspace, project, revision) =
        build_anchor_fixture(temp.path(), clips, overlays, captions, cues).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let sequence = root
        .child("library")
        .and_then(|lib| lib.child("event"))
        .and_then(|ev| ev.child("project"))
        .and_then(|proj| proj.child("sequence"))
        .expect("sequence");
    let main_clips = sequence.child("spine").expect("spine").children_named("asset-clip");
    assert_eq!(main_clips.len(), 3);

    let overlay_at = |parent: usize, lane: &str| -> &Element {
        main_clips[parent]
            .children_named("asset-clip")
            .into_iter()
            .filter(|child| child.attr("lane") == Some(lane))
            .find(|child| child.child("adjust-volume").is_some())
            .unwrap_or_else(|| panic!("overlay lane {lane} missing on parent {parent}"))
    };
    let ov1 = overlay_at(0, "1");
    assert_eq!(ov1.attr("offset"), Some("40/25s"));
    assert_eq!(ov1.attr("start"), Some("200/25s"));
    assert_eq!(ov1.attr("duration"), Some("50/25s"));
    let ov2 = overlay_at(1, "2");
    assert_eq!(ov2.attr("offset"), Some("20/25s"));
    assert_eq!(ov2.attr("start"), Some("300/25s"));
    assert_eq!(ov2.attr("duration"), Some("140/25s"));
    let ov3 = overlay_at(2, "1");
    assert_eq!(ov3.attr("offset"), Some("50/25s"));
    assert_eq!(ov3.attr("start"), Some("400/25s"));
    assert_eq!(ov3.attr("duration"), Some("60/25s"));
    for parent in [0usize, 1, 2] {
        let overlay_count = main_clips[parent]
            .children_named("asset-clip")
            .iter()
            .filter(|child| child.attr("lane").is_some_and(|lane| !lane.starts_with('-')))
            .count();
        assert_eq!(overlay_count, 1, "each overlay attached to exactly one parent");
    }

    let titles1 = main_clips[0].children_named("title");
    assert_eq!(titles1.len(), 1);
    assert_eq!(titles1[0].attr("lane"), Some("3"));
    assert_eq!(titles1[0].attr("offset"), Some("80/25s"));
    assert_eq!(titles1[0].attr("duration"), Some("30/25s"));
    assert_eq!(
        titles1[0].child("text").and_then(|t| t.child("text-style")).map(|s| s.text.as_str()),
        Some("跨切点")
    );
    assert!(main_clips[1].children_named("title").is_empty());
    let titles3 = main_clips[2].children_named("title");
    assert_eq!(titles3.len(), 1);
    assert_eq!(titles3[0].attr("lane"), Some("3"));
    assert_eq!(titles3[0].attr("offset"), Some("0/25s"));
    assert_eq!(titles3[0].attr("duration"), Some("30/25s"));

    let cue1 = main_clips[0]
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("cue1 lane -1 on c1");
    assert_eq!(cue1.attr("offset"), Some("3000/1000s"));
    assert_eq!(cue1.attr("start"), Some("0/1000s"));
    assert_eq!(cue1.attr("duration"), Some("1000/1000s"));
    assert_eq!(cue1.child("adjust-volume").and_then(|el| el.attr("amount")), Some("-6.0dB"));
    let cue2 = main_clips[1]
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-2"))
        .expect("cue2 lane -2 on c2");
    assert_eq!(Frac::parse_time(cue2.attr("offset").unwrap()).frames(Rate { num: 25, den: 1 }), Frac::new(100, 1));
    assert_eq!(cue2.attr("start"), Some("500/1000s"));
    assert_eq!(cue2.attr("duration"), Some("2000/1000s"));
    assert_eq!(cue2.child("adjust-volume").and_then(|el| el.attr("amount")), Some("-3.0dB"));
    assert!(
        main_clips[2]
            .children_named("asset-clip")
            .iter()
            .all(|child| child.attr("lane") != Some("-1") && child.attr("lane") != Some("-2")),
        "c3 has no music cues"
    );
}

#[tokio::test]
async fn speed_time_maps_match_source_in_out_duration_and_dtd_child_order() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut speed_125 = clip(ANCHOR_A, 0, 50, 550);
    speed_125.speed = 1.25;
    speed_125.scale = 1.2;
    speed_125.gain_db = -3.0;
    let mut speed_200 = clip(ANCHOR_A, 400, 100, 300);
    speed_200.speed = 2.0;
    speed_200.gain_db = 1.5;
    let mut speed_round = clip(ANCHOR_A, 500, 0, 101);
    speed_round.speed = 2.0;
    let static_clip = clip(ANCHOR_B, 551, 10, 60);
    let mut speed_fractional_start = clip(ANCHOR_A, 601, 51, 151);
    speed_fractional_start.speed = 1.25;
    let clips = vec![speed_125, speed_200, speed_round, static_clip, speed_fractional_start];
    let mut speed_overlay = overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_B, in_frame: 10 },
        420,
        520,
        1,
    );
    speed_overlay.speed = 2.0;
    let (_store, workspace, project, revision) =
        build_anchor_fixture(temp.path(), clips, vec![speed_overlay], Vec::new(), Vec::new()).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let sequence = root
        .child("library")
        .and_then(|lib| lib.child("event"))
        .and_then(|ev| ev.child("project"))
        .and_then(|proj| proj.child("sequence"))
        .expect("sequence");
    let main_clips = sequence.child("spine").expect("spine").children_named("asset-clip");
    assert_eq!(main_clips.len(), 5);
    let expected_scope = [
        ("0/25s", "400/25s"),
        ("400/25s", "100/25s"),
        ("500/25s", "51/25s"),
        ("551/25s", "50/25s"),
        ("601/25s", "80/25s"),
    ];
    for (clip, (offset, duration)) in main_clips.iter().zip(expected_scope.iter()) {
        assert_eq!(clip.attr("offset"), Some(*offset));
        assert_eq!(clip.attr("duration"), Some(*duration));
    }
    let rate = Rate { num: 25, den: 1 };

    // 1.25x: source [50,550) over 400 timeline frames. Local start is 40f,
    // map is anchored at media origin 0 -> 0 and ends at 440f -> 550f.
    let c1 = main_clips[0];
    assert_eq!(c1.attr("start"), Some("40/25s"));
    let tags: Vec<&str> = c1.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(tags, vec!["timeMap", "adjust-transform", "adjust-volume"]);
    let tm1 = c1.child("timeMap").expect("1.25x timeMap");
    assert_linear_time_map(
        tm1,
        rate,
        Frac::new(0, 1),
        Frac::new(0, 1),
        Frac::new(440, 1),
        Frac::new(550, 1),
    );
    assert_maps_linearly(tm1, rate, Frac::new(40, 1), Frac::new(50, 1));
    assert_maps_linearly(tm1, rate, Frac::new(440, 1), Frac::new(550, 1));

    // 2x: source [100,300) over 100 timeline frames.
    let c2 = main_clips[1];
    assert_eq!(c2.attr("start"), Some("50/25s"));
    let tm2 = c2.child("timeMap").expect("2x timeMap");
    assert_linear_time_map(
        tm2,
        rate,
        Frac::new(0, 1),
        Frac::new(0, 1),
        Frac::new(150, 1),
        Frac::new(300, 1),
    );
    assert_maps_linearly(tm2, rate, Frac::new(50, 1), Frac::new(100, 1));
    assert_maps_linearly(tm2, rate, Frac::new(150, 1), Frac::new(300, 1));
    // adjust-volume still follows timeMap and adjust-transform in the 2x clip,
    // and the connected speed overlay follows the main clip's intrinsic params.
    let c2_tags: Vec<&str> = c2.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(c2_tags, vec!["timeMap", "adjust-volume", "asset-clip"]);
    let overlay_speed = c2
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("2x connected overlay");
    assert_eq!(overlay_speed.attr("offset"), Some("20/25s"));
    assert_eq!(overlay_speed.attr("start"), Some("5/25s"));
    assert_eq!(overlay_speed.attr("duration"), Some("100/25s"));
    let overlay_tags: Vec<&str> = overlay_speed.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(overlay_tags, vec!["timeMap", "adjust-transform", "adjust-volume"]);
    let overlay_map = overlay_speed.child("timeMap").expect("overlay timeMap");
    assert_linear_time_map(
        overlay_map,
        rate,
        Frac::new(0, 1),
        Frac::new(0, 1),
        Frac::new(105, 1),
        Frac::new(210, 1),
    );
    assert_maps_linearly(overlay_map, rate, Frac::new(5, 1), Frac::new(10, 1));
    assert_maps_linearly(overlay_map, rate, Frac::new(105, 1), Frac::new(210, 1));

    // 2x with odd 101 source frames: duration rounds to 51 timeline frames,
    // and the end value is the exact source out (101), never 102.
    let c3 = main_clips[2];
    assert_eq!(c3.attr("start"), Some("0s"));
    let tm3 = c3.child("timeMap").expect("rounded 2x timeMap");
    assert_linear_time_map(
        tm3,
        rate,
        Frac::new(0, 1),
        Frac::new(0, 1),
        Frac::new(51, 1),
        Frac::new(101, 1),
    );
    assert_maps_linearly(tm3, rate, Frac::new(51, 1), Frac::new(101, 1));

    // Static clip keeps the existing in_frame start attribute and no timeMap.
    let c4 = main_clips[3];
    assert_eq!(c4.attr("start"), Some("10/25s"));
    assert!(c4.child("timeMap").is_none());
    assert!(c4.children.iter().all(|child| child.tag != "timeMap"));

    // 1.25x with a fractional retimed start (in=51 => 40.8 timeline frames).
    let c5 = main_clips[4];
    assert_eq!(c5.attr("start"), Some("204/125s"));
    let tm5 = c5.child("timeMap").expect("fractional start timeMap");
    assert_linear_time_map(
        tm5,
        rate,
        Frac::new(0, 1),
        Frac::new(0, 1),
        Frac::new(604, 5),
        Frac::new(151, 1),
    );
    assert_maps_linearly(tm5, rate, Frac::new(204, 5), Frac::new(51, 1));
    assert_maps_linearly(tm5, rate, Frac::new(604, 5), Frac::new(151, 1));
}

#[tokio::test]
async fn missing_first_clip_and_nonzero_timeline_start_have_safe_fallbacks() {
    let rate = Rate { num: 25, den: 1 };

    // Missing first spine media: the omitted clip's [0,100) interval becomes a
    // leading gap so pre-first anchors preserve absolute time instead of being
    // clamped into the later valid clip.
    let temp = tempfile::tempdir().expect("tempdir");
    let clips = vec![
        clip(ANCHOR_MISSING, 0, 0, 100),
        clip(ANCHOR_B, 100, 0, 100),
    ];
    let overlays = vec![overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_B, in_frame: 50 },
        20,
        40,
        1,
    )];
    let captions = vec![
        caption(Uuid::new_v4(), 20, 40, "首段缺失回退"),
        caption(Uuid::new_v4(), 110, 130, "正常片段"),
    ];
    let cues = vec![
        Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        Cue::from_parts(ANCHOR_MUSIC, "music", 6_000, 200, 0, 1_000, -3.0, 0, 0).unwrap(),
    ];
    let (_store, workspace, project, revision) =
        build_anchor_fixture(temp.path(), clips, overlays, captions, cues).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (_formats, assets, _effects) = resource_maps(resources);
    let asset_b = resource_asset_by_name(&assets, "B.mov");
    let asset_music = resource_asset_by_name(&assets, "M.wav");
    assert!(assets.values().all(|asset| asset.attr("name") != Some("A.mov")));
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("200/25s"));
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["gap", "asset-clip"]);
    let gap = &spine.children[0];
    assert_eq!(gap.attr("name"), Some("Gap 1"));
    assert_eq!(gap.attr("offset"), Some("0/25s"));
    assert_eq!(gap.attr("duration"), Some("100/25s"));
    let gap_tags: Vec<&str> = gap.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(gap_tags, vec!["asset-clip", "title", "asset-clip"]);
    let gap_overlay = &gap.children[0];
    assert_eq!(gap_overlay.attr("lane"), Some("1"));
    assert_eq!(gap_overlay.attr("ref"), asset_b.attr("id"));
    assert_eq!(gap_overlay.attr("offset"), Some("20/25s"));
    assert_eq!(gap_overlay.attr("start"), Some("50/25s"));
    assert_eq!(gap_overlay.attr("duration"), Some("20/25s"));
    let gap_title = &gap.children[1];
    assert_eq!(gap_title.attr("lane"), Some("2"));
    assert_eq!(gap_title.attr("offset"), Some("20/25s"));
    assert_eq!(gap_title.attr("duration"), Some("20/25s"));
    assert_eq!(title_text(gap_title), "首段缺失回退");
    let gap_cue = &gap.children[2];
    assert_eq!(gap_cue.attr("lane"), Some("-1"));
    assert_eq!(gap_cue.attr("ref"), asset_music.attr("id"));
    assert_eq!(gap_cue.attr("offset"), Some("1000/1000s"));
    assert_eq!(Frac::parse_time(gap_cue.attr("offset").unwrap()).frames(rate), Frac::new(25, 1));
    assert_eq!(gap_cue.attr("start"), Some("0/1000s"));
    assert_eq!(gap_cue.attr("duration"), Some("1000/1000s"));
    let gap_abs = Frac::parse_time(gap.attr("offset").unwrap())
        .frames(rate)
        .add(Frac::parse_time(gap_title.attr("offset").unwrap()).frames(rate));
    assert_eq!(gap_abs, Frac::new(20, 1), "gap caption stays at absolute timeline 20f");

    let main_clip = &spine.children[1];
    assert_eq!(main_clip.attr("offset"), Some("100/25s"));
    assert_eq!(main_clip.attr("start"), Some("0/25s"));
    assert_eq!(main_clip.attr("duration"), Some("100/25s"));
    assert_eq!(main_clip.attr("ref"), asset_b.attr("id"));
    let main_titles = main_clip.children_named("title");
    assert_eq!(main_titles.len(), 1);
    assert_eq!(main_titles[0].attr("lane"), Some("2"));
    assert_eq!(main_titles[0].attr("offset"), Some("10/25s"));
    assert_eq!(main_titles[0].attr("duration"), Some("20/25s"));
    assert_eq!(title_text(main_titles[0]), "正常片段");
    let main_cue = main_clip
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-2"))
        .expect("cue inside valid clip");
    assert_eq!(main_cue.attr("offset"), Some("2s"));
    assert_eq!(Frac::parse_time(main_cue.attr("offset").unwrap()).frames(rate), Frac::new(50, 1));
    assert_eq!(main_cue.attr("start"), Some("200/1000s"));
    assert_eq!(main_cue.attr("duration"), Some("1000/1000s"));
    // The two captions share caption lane 2 but are in distinct parent slots
    // with non-overlapping absolute ranges [20,40) and [110,130).
    let main_abs = Frac::parse_time(main_clip.attr("offset").unwrap())
        .frames(rate)
        .add(Frac::parse_time(main_titles[0].attr("offset").unwrap()).frames(rate));
    assert_eq!(main_abs, Frac::new(110, 1));

    // Nonzero first clip plus inter-clip gap: a leading gap holds pre-first
    // overlay/caption/cue; anchors in clips and gaps stay parent-relative.
    let temp = tempfile::tempdir().expect("tempdir");
    let clips = vec![
        clip(ANCHOR_A, 100, 10, 110),
        clip(ANCHOR_B, 300, 20, 120),
    ];
    let overlays = vec![
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 5 },
            20,
            40,
            1,
        ),
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 50 },
            110,
            130,
            1,
        ),
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_A, in_frame: 100 },
            250,
            270,
            1,
        ),
    ];
    let captions = vec![
        caption(Uuid::new_v4(), 20, 40, "前置字幕"),
        caption(Uuid::new_v4(), 180, 220, "跨父片段尾"),
        caption(Uuid::new_v4(), 250, 270, "间隙字幕"),
    ];
    let cues = vec![
        Cue::from_parts(ANCHOR_MUSIC, "music", 4_800, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 1_000, -3.0, 0, 0).unwrap(),
    ];
    let (_store, workspace, project, revision) =
        build_anchor_fixture(temp.path(), clips, overlays, captions, cues).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("400/25s"));
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["gap", "asset-clip", "gap", "asset-clip"]);
    let leading_gap = &spine.children[0];
    assert_eq!(leading_gap.attr("name"), Some("Gap 1"));
    assert_eq!(leading_gap.attr("offset"), Some("0/25s"));
    assert_eq!(leading_gap.attr("duration"), Some("100/25s"));
    let leading_overlay = leading_gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("leading overlay");
    assert_eq!(leading_overlay.attr("offset"), Some("20/25s"));
    assert_eq!(leading_overlay.attr("start"), Some("5/25s"));
    assert_eq!(leading_overlay.attr("duration"), Some("20/25s"));
    let leading_title = leading_gap
        .children_named("title")
        .into_iter()
        .next()
        .expect("leading caption");
    assert_eq!(leading_title.attr("lane"), Some("2"));
    assert_eq!(leading_title.attr("offset"), Some("20/25s"));
    assert_eq!(leading_title.attr("duration"), Some("20/25s"));
    assert_eq!(title_text(leading_title), "前置字幕");
    let leading_cue = leading_gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-2"))
        .expect("leading cue");
    assert_eq!(leading_cue.attr("offset"), Some("1000/1000s"));
    assert_eq!(Frac::parse_time(leading_cue.attr("offset").unwrap()).frames(rate), Frac::new(25, 1));
    assert_eq!(
        Frac::parse_time(leading_gap.attr("offset").unwrap())
            .frames(rate)
            .add(Frac::parse_time(leading_cue.attr("offset").unwrap()).frames(rate)),
        Frac::new(25, 1),
        "1000ms cue remains at absolute 1s, not clamped to the first clip at 4s"
    );

    let c1 = &spine.children[1];
    assert_eq!(c1.attr("offset"), Some("100/25s"));
    assert_eq!(c1.attr("duration"), Some("100/25s"));
    let c1_overlay = c1
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("c1 overlay");
    assert_eq!(c1_overlay.attr("offset"), Some("10/25s"));
    assert_eq!(c1_overlay.attr("duration"), Some("20/25s"));
    let c1_title = c1.children_named("title").into_iter().next().expect("cross-tail caption");
    assert_eq!(c1_title.attr("lane"), Some("2"));
    assert_eq!(c1_title.attr("offset"), Some("80/25s"));
    assert_eq!(c1_title.attr("duration"), Some("40/25s"), "caption crossing clip end keeps full duration");
    assert_eq!(title_text(c1_title), "跨父片段尾");
    let c1_cue = c1
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("c1 cue");
    assert_eq!(c1_cue.attr("offset"), Some("4/5s"));
    assert_eq!(Frac::parse_time(c1_cue.attr("offset").unwrap()).frames(rate), Frac::new(20, 1));
    assert_eq!(c1_cue.attr("duration"), Some("1000/1000s"));

    let inter_gap = &spine.children[2];
    assert_eq!(inter_gap.attr("name"), Some("Gap 2"));
    assert_eq!(inter_gap.attr("offset"), Some("200/25s"));
    assert_eq!(inter_gap.attr("duration"), Some("100/25s"));
    let gap_overlay = inter_gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("gap overlay");
    assert_eq!(gap_overlay.attr("offset"), Some("50/25s"));
    assert_eq!(gap_overlay.attr("start"), Some("100/25s"));
    assert_eq!(gap_overlay.attr("duration"), Some("20/25s"));
    let gap_title = inter_gap.children_named("title").into_iter().next().expect("gap caption");
    assert_eq!(gap_title.attr("lane"), Some("2"));
    assert_eq!(gap_title.attr("offset"), Some("50/25s"));
    assert_eq!(gap_title.attr("duration"), Some("20/25s"));
    assert_eq!(title_text(gap_title), "间隙字幕");
    assert_eq!(
        Frac::parse_time(inter_gap.attr("offset").unwrap())
            .frames(rate)
            .add(Frac::parse_time(gap_overlay.attr("offset").unwrap()).frames(rate)),
        Frac::new(250, 1)
    );
    let c2 = &spine.children[3];
    assert_eq!(c2.attr("offset"), Some("300/25s"));
    assert_eq!(c2.attr("duration"), Some("100/25s"));
    assert!(c2.children.is_empty());
}

#[tokio::test]
async fn gaps_cover_inter_clip_missing_middle_and_tail_with_relative_anchors() {
    let rate = Rate { num: 25, den: 1 };

    // Inter-clip gap [200,300): captions/overlay/cue anchor to the gap and
    // cross-slot duration stays intact; the following clip is unaffected.
    let temp = tempfile::tempdir().expect("tempdir");
    let clips = vec![
        clip(ANCHOR_A, 100, 10, 110),
        clip(ANCHOR_B, 300, 20, 120),
    ];
    let overlays = vec![
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_A, in_frame: 50 },
            230,
            260,
            1,
        ),
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 40 },
            320,
            340,
            2,
        ),
    ];
    let captions = vec![
        caption(Uuid::new_v4(), 280, 330, "跨间隙"),
        caption(Uuid::new_v4(), 230, 250, "间隙前段"),
        caption(Uuid::new_v4(), 330, 360, "后段"),
    ];
    let cues = vec![
        Cue::from_parts(ANCHOR_MUSIC, "music", 10_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        Cue::from_parts(ANCHOR_MUSIC, "music", 13_200, 0, 0, 1_000, -3.0, 0, 0).unwrap(),
    ];
    let (_store, workspace, project, revision) =
        build_anchor_fixture(temp.path(), clips, overlays, captions, cues).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("400/25s"));
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["gap", "asset-clip", "gap", "asset-clip"]);
    let leading = &spine.children[0];
    assert_eq!(leading.attr("offset"), Some("0/25s"));
    assert_eq!(leading.attr("duration"), Some("100/25s"));
    assert!(leading.children.is_empty());
    let gap = &spine.children[2];
    assert_eq!(gap.attr("name"), Some("Gap 2"));
    assert_eq!(gap.attr("offset"), Some("200/25s"));
    assert_eq!(gap.attr("duration"), Some("100/25s"));
    let gap_overlay = gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("gap overlay");
    assert_eq!(gap_overlay.attr("offset"), Some("30/25s"));
    assert_eq!(gap_overlay.attr("start"), Some("50/25s"));
    assert_eq!(gap_overlay.attr("duration"), Some("30/25s"));
    let gap_titles = gap.children_named("title");
    assert_eq!(gap_titles.len(), 2);
    let cross = gap_titles
        .iter()
        .copied()
        .find(|title| title_text(title) == "跨间隙")
        .expect("cross-gap caption");
    assert_eq!(cross.attr("lane"), Some("3"));
    assert_eq!(cross.attr("offset"), Some("80/25s"));
    assert_eq!(cross.attr("duration"), Some("50/25s"));
    let early = gap_titles
        .iter()
        .copied()
        .find(|title| title_text(title) == "间隙前段")
        .expect("early gap caption");
    assert_eq!(early.attr("lane"), Some("3"));
    assert_eq!(early.attr("offset"), Some("30/25s"));
    assert_eq!(early.attr("duration"), Some("20/25s"));
    assert_eq!(
        Frac::parse_time(gap.attr("offset").unwrap())
            .frames(rate)
            .add(Frac::parse_time(cross.attr("offset").unwrap()).frames(rate)),
        Frac::new(280, 1)
    );
    assert_eq!(
        Frac::parse_time(gap.attr("offset").unwrap())
            .frames(rate)
            .add(Frac::parse_time(cross.attr("offset").unwrap()).frames(rate))
            .add(Frac::parse_time(cross.attr("duration").unwrap()).frames(rate)),
        Frac::new(330, 1),
        "cross-gap caption keeps full duration beyond gap end"
    );
    let gap_cue = gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("gap cue");
    assert_eq!(gap_cue.attr("offset"), Some("2s"));
    assert_eq!(Frac::parse_time(gap_cue.attr("offset").unwrap()).frames(rate), Frac::new(50, 1));
    assert_eq!(
        Frac::parse_time(gap.attr("offset").unwrap())
            .frames(rate)
            .add(Frac::parse_time(gap_cue.attr("offset").unwrap()).frames(rate)),
        Frac::new(250, 1)
    );
    let c2 = &spine.children[3];
    assert_eq!(c2.attr("offset"), Some("300/25s"));
    assert_eq!(c2.attr("duration"), Some("100/25s"));
    let c2_overlay = c2
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("2"))
        .expect("post-gap overlay");
    assert_eq!(c2_overlay.attr("offset"), Some("20/25s"));
    assert_eq!(c2_overlay.attr("start"), Some("40/25s"));
    assert_eq!(c2_overlay.attr("duration"), Some("20/25s"));
    let c2_title = c2.children_named("title").into_iter().next().expect("post-gap caption");
    assert_eq!(c2_title.attr("lane"), Some("3"));
    assert_eq!(c2_title.attr("offset"), Some("30/25s"));
    assert_eq!(c2_title.attr("duration"), Some("30/25s"));
    assert_eq!(title_text(c2_title), "后段");
    let c2_cue = c2
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-2"))
        .expect("post-gap cue");
    assert_eq!(c2_cue.attr("offset"), Some("6/5s"));
    assert_eq!(Frac::parse_time(c2_cue.attr("offset").unwrap()).frames(rate), Frac::new(30, 1));

    // Missing middle clip asset: its [100,200) interval remains occupied by a gap.
    let temp = tempfile::tempdir().expect("tempdir");
    let clips = vec![
        clip(ANCHOR_A, 0, 0, 100),
        clip(ANCHOR_MISSING, 100, 0, 100),
        clip(ANCHOR_B, 200, 0, 100),
    ];
    let overlays = vec![
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_A, in_frame: 10 },
            120,
            140,
            1,
        ),
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 20 },
            220,
            240,
            1,
        ),
    ];
    let captions = vec![
        caption(Uuid::new_v4(), 130, 160, "缺段字幕"),
        caption(Uuid::new_v4(), 250, 270, "后段字幕"),
    ];
    let cues = vec![
        Cue::from_parts(ANCHOR_MUSIC, "music", 6_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        Cue::from_parts(ANCHOR_MUSIC, "music", 9_000, 0, 0, 1_000, -3.0, 0, 0).unwrap(),
    ];
    let (_store, workspace, project, revision) =
        build_anchor_fixture(temp.path(), clips, overlays, captions, cues).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("300/25s"));
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["asset-clip", "gap", "asset-clip"]);
    assert_eq!(spine.children[0].attr("offset"), Some("0/25s"));
    assert_eq!(spine.children[0].attr("duration"), Some("100/25s"));
    let missing_gap = &spine.children[1];
    assert_eq!(missing_gap.attr("name"), Some("Gap 1"));
    assert_eq!(missing_gap.attr("offset"), Some("100/25s"));
    assert_eq!(missing_gap.attr("duration"), Some("100/25s"));
    let gap_overlay = missing_gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("missing-interval overlay");
    assert_eq!(gap_overlay.attr("offset"), Some("20/25s"));
    assert_eq!(gap_overlay.attr("start"), Some("10/25s"));
    assert_eq!(gap_overlay.attr("duration"), Some("20/25s"));
    let gap_title = missing_gap.children_named("title").into_iter().next().expect("missing-interval caption");
    assert_eq!(gap_title.attr("lane"), Some("2"));
    assert_eq!(gap_title.attr("offset"), Some("30/25s"));
    assert_eq!(gap_title.attr("duration"), Some("30/25s"));
    assert_eq!(title_text(gap_title), "缺段字幕");
    let gap_cue = missing_gap
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("missing-interval cue");
    assert_eq!(gap_cue.attr("offset"), Some("2s"));
    assert_eq!(Frac::parse_time(gap_cue.attr("offset").unwrap()).frames(rate), Frac::new(50, 1));
    let c2 = &spine.children[2];
    assert_eq!(c2.attr("offset"), Some("200/25s"));
    assert_eq!(c2.attr("duration"), Some("100/25s"));
    let c2_overlay = c2
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("after-missing overlay");
    assert_eq!(c2_overlay.attr("offset"), Some("20/25s"));
    assert_eq!(c2_overlay.attr("start"), Some("20/25s"));
    assert_eq!(c2_overlay.attr("duration"), Some("20/25s"));
    let c2_title = c2.children_named("title").into_iter().next().expect("after-missing caption");
    assert_eq!(c2_title.attr("offset"), Some("50/25s"));
    assert_eq!(c2_title.attr("duration"), Some("20/25s"));
    assert_eq!(title_text(c2_title), "后段字幕");
    let c2_cue = c2
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-2"))
        .expect("after-missing cue");
    assert_eq!(c2_cue.attr("offset"), Some("1s"));
    assert_eq!(Frac::parse_time(c2_cue.attr("offset").unwrap()).frames(rate), Frac::new(25, 1));

    // Tail gap [200,250) up to revision.frames carries late anchors.
    let temp = tempfile::tempdir().expect("tempdir");
    let clips = vec![clip(ANCHOR_A, 100, 0, 100)];
    let overlays = vec![
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 10 },
            120,
            140,
            1,
        ),
        overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_A, in_frame: 10 },
            210,
            230,
            1,
        ),
    ];
    let captions = vec![caption(Uuid::new_v4(), 220, 240, "尾部字幕")];
    let cues = vec![
        Cue::from_parts(ANCHOR_MUSIC, "music", 5_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
        Cue::from_parts(ANCHOR_MUSIC, "music", 8_400, 0, 0, 1_000, -3.0, 0, 0).unwrap(),
    ];
    let (_store, workspace, project, mut revision) =
        build_anchor_fixture(temp.path(), clips, overlays, captions, cues).await;
    revision.frames = 250;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("250/25s"));
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["gap", "asset-clip", "gap"]);
    let leading = &spine.children[0];
    assert_eq!(leading.attr("offset"), Some("0/25s"));
    assert_eq!(leading.attr("duration"), Some("100/25s"));
    let c1 = &spine.children[1];
    assert_eq!(c1.attr("offset"), Some("100/25s"));
    assert_eq!(c1.attr("duration"), Some("100/25s"));
    let c1_overlay = c1
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("in-clip overlay");
    assert_eq!(c1_overlay.attr("offset"), Some("20/25s"));
    assert_eq!(c1_overlay.attr("start"), Some("10/25s"));
    assert_eq!(c1_overlay.attr("duration"), Some("20/25s"));
    let c1_cue = c1
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("in-clip cue");
    assert_eq!(c1_cue.attr("offset"), Some("1s"));
    assert_eq!(Frac::parse_time(c1_cue.attr("offset").unwrap()).frames(rate), Frac::new(25, 1));
    let tail = &spine.children[2];
    assert_eq!(tail.attr("name"), Some("Gap 2"));
    assert_eq!(tail.attr("offset"), Some("200/25s"));
    assert_eq!(tail.attr("duration"), Some("50/25s"));
    let tail_overlay = tail
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("tail overlay");
    assert_eq!(tail_overlay.attr("offset"), Some("10/25s"));
    assert_eq!(tail_overlay.attr("start"), Some("10/25s"));
    assert_eq!(tail_overlay.attr("duration"), Some("20/25s"));
    let tail_title = tail.children_named("title").into_iter().next().expect("tail caption");
    assert_eq!(tail_title.attr("lane"), Some("2"));
    assert_eq!(tail_title.attr("offset"), Some("20/25s"));
    assert_eq!(tail_title.attr("duration"), Some("20/25s"));
    assert_eq!(title_text(tail_title), "尾部字幕");
    let tail_cue = tail
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-2"))
        .expect("tail cue");
    assert_eq!(tail_cue.attr("offset"), Some("2/5s"));
    assert_eq!(Frac::parse_time(tail_cue.attr("offset").unwrap()).frames(rate), Frac::new(10, 1));
    assert_eq!(
        Frac::parse_time(tail.attr("offset").unwrap())
            .frames(rate)
            .add(Frac::parse_time(tail_title.attr("offset").unwrap()).frames(rate)),
        Frac::new(220, 1)
    );
}

#[tokio::test]
async fn malformed_speeds_ranges_and_zero_duration_items_are_safely_skipped() {
    let rate = Rate { num: 25, den: 1 };
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, _project, mut revision) =
        build_anchor_fixture(temp.path(), vec![clip(ANCHOR_A, 0, 0, 100)], Vec::new(), Vec::new(), Vec::new())
            .await;
    revision.frames = 250;
    revision.clips.push(clip(ANCHOR_B, 200, 0, 50));
    let mut speed_zero = clip(ANCHOR_A, 100, 0, 100);
    speed_zero.speed = 0.0;
    let mut speed_negative = clip(ANCHOR_A, 105, 0, 100);
    speed_negative.speed = -1.5;
    let mut speed_nan = clip(ANCHOR_A, 110, 0, 100);
    speed_nan.speed = f32::NAN;
    let mut speed_inf = clip(ANCHOR_A, 115, 0, 100);
    speed_inf.speed = f32::INFINITY;
    let mut bad_range = clip(ANCHOR_A, 120, 50, 50);
    bad_range.speed = 1.0;
    let mut reversed_range = clip(ANCHOR_A, 125, 80, 20);
    reversed_range.speed = 1.0;
    let mut negative_in = clip(ANCHOR_A, 130, -10, 40);
    negative_in.speed = 1.0;
    let mut too_fast = clip(ANCHOR_A, 135, 0, 10);
    too_fast.speed = 16.0;
    revision.clips.extend([
        speed_zero,
        speed_negative,
        speed_nan,
        speed_inf,
        bad_range,
        reversed_range,
        negative_in,
        too_fast,
    ]);

    let mut valid_overlay = overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_B, in_frame: 10 },
        20,
        40,
        1,
    );
    valid_overlay.speed = 0.5;
    let zero_overlay = overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_B, in_frame: 0 },
        60,
        60,
        1,
    );
    let reversed_overlay = overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_B, in_frame: 0 },
        70,
        60,
        1,
    );
    let mut malformed_overlays = Vec::new();
    for (speed, start, end) in [
        (0.0, 25, 35),
        (-2.0, 25, 35),
        (f32::NAN, 25, 35),
        (f32::INFINITY, 25, 35),
    ] {
        let mut item = overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 0 },
            start,
            end,
            1,
        );
        item.speed = speed;
        malformed_overlays.push(item);
    }
    let mut negative_in_overlay = overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_B, in_frame: -5 },
        30,
        40,
        1,
    );
    negative_in_overlay.speed = 1.0;
    revision.overlays = vec![
        valid_overlay,
        zero_overlay,
        reversed_overlay,
        negative_in_overlay,
    ];
    revision.overlays.extend(malformed_overlays);
    revision.captions = vec![
        caption(Uuid::new_v4(), 120, 140, "间隙仍可用"),
        caption(Uuid::new_v4(), 50, 50, "零时长"),
        caption(Uuid::new_v4(), 60, 50, "反向"),
    ];

    let xml = render::export_fcpxml(&workspace, &_project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("250/25s"));
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["asset-clip", "gap", "asset-clip"]);
    let c1 = &spine.children[0];
    assert_eq!(c1.attr("offset"), Some("0/25s"));
    assert_eq!(c1.attr("duration"), Some("100/25s"));
    let overlays = c1
        .children_named("asset-clip")
        .into_iter()
        .filter(|child| child.attr("lane") == Some("1"))
        .collect::<Vec<_>>();
    assert_eq!(overlays.len(), 1, "only the valid 0.5x overlay is emitted");
    let overlay = overlays[0];
    assert_eq!(overlay.attr("offset"), Some("20/25s"));
    assert_eq!(overlay.attr("start"), Some("20/25s"));
    assert_eq!(overlay.attr("duration"), Some("20/25s"));
    let time_map = overlay.child("timeMap").expect("0.5x overlay timeMap");
    assert_linear_time_map(
        time_map,
        rate,
        Frac::new(0, 1),
        Frac::new(0, 1),
        Frac::new(40, 1),
        Frac::new(20, 1),
    );
    let gap = &spine.children[1];
    assert_eq!(gap.attr("name"), Some("Gap 1"));
    assert_eq!(gap.attr("offset"), Some("100/25s"));
    assert_eq!(gap.attr("duration"), Some("100/25s"));
    let gap_titles = gap.children_named("title");
    assert_eq!(gap_titles.len(), 1, "zero/reversed captions are skipped");
    assert_eq!(gap_titles[0].attr("offset"), Some("20/25s"));
    assert_eq!(gap_titles[0].attr("duration"), Some("20/25s"));
    assert_eq!(title_text(gap_titles[0]), "间隙仍可用");
    let c2 = &spine.children[2];
    assert_eq!(c2.attr("offset"), Some("200/25s"));
    assert_eq!(c2.attr("duration"), Some("50/25s"));
    assert!(c2.children.is_empty());
    assert!(!xml.contains("offset=\"-"));
    assert!(!xml.contains("start=\"-"));
    assert!(!xml.contains("duration=\"-"));
    assert!(!xml.contains("9223372036854775807"), "malformed speeds must not emit saturated huge durations");
}

#[tokio::test]
async fn empty_or_invalid_timeline_and_zero_duration_cue_are_safe() {
    // No valid main clip: explicit blank spine output, no fabricated asset-clip
    // or dangling/unused media resources.
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, project, revision) = build_anchor_fixture(
        temp.path(),
        vec![clip(ANCHOR_MISSING, 0, 0, 100)],
        vec![overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 0 },
            20,
            40,
            1,
        )],
        vec![caption(Uuid::new_v4(), 20, 40, "无主轨")],
        vec![Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 1_000, -6.0, 0, 0).unwrap()],
    )
    .await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (formats, assets, effects) = resource_maps(resources);
    assert_eq!(formats.len(), 1);
    assert!(assets.is_empty());
    assert!(effects.is_empty());
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("100/25s"));
    assert!(spine.children.is_empty());
    assert!(!xml.contains("<asset-clip"));
    assert!(!xml.contains("<gap"));
    assert!(!xml.contains("<title"));

    // Empty timeline with frames=0 also stays blank.
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, project, mut revision) =
        build_anchor_fixture(temp.path(), vec![clip(ANCHOR_A, 0, 0, 100)], Vec::new(), Vec::new(), Vec::new())
            .await;
    revision.frames = 0;
    revision.clips.clear();
    revision.overlays.clear();
    revision.captions.clear();
    revision.mix.cues.clear();
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("0/25s"));
    assert!(spine.children.is_empty());

    // Zero-duration overlays/captions are skipped; a zero-duration cue is kept
    // and remains DTD-valid without panicking.
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, project, revision) = build_anchor_fixture(
        temp.path(),
        vec![clip(ANCHOR_A, 0, 0, 100)],
        vec![
            overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_B, in_frame: 0 }, 50, 50, 1),
            overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_B, in_frame: 0 }, 70, 60, 1),
        ],
        vec![
            caption(Uuid::new_v4(), 50, 50, "零时长"),
            caption(Uuid::new_v4(), 70, 60, "反向"),
        ],
        vec![Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 0, -6.0, 0, 0).unwrap()],
    )
    .await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let (_formats, assets, effects) = resource_maps(resources);
    assert_eq!(assets.len(), 2, "A video asset and M music asset");
    assert!(effects.is_empty(), "no titles emitted means no r_title");
    let (_sequence, spine) = sequence_and_spine(&root);
    let spine_tags: Vec<&str> = spine.children.iter().map(|child| child.tag.as_str()).collect();
    assert_eq!(spine_tags, vec!["asset-clip"]);
    let main_clip = &spine.children[0];
    assert!(main_clip.children_named("title").is_empty());
    let cue = main_clip
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("-1"))
        .expect("zero-duration cue kept");
    assert_eq!(cue.attr("offset"), Some("1000/1000s"));
    assert_eq!(cue.attr("start"), Some("0/1000s"));
    assert_eq!(cue.attr("duration"), Some("0/1000s"));
}

#[tokio::test]
async fn extreme_frames_and_ntsc_rates_format_without_panicking() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (_store, workspace, mut project, mut revision) =
        build_anchor_fixture(temp.path(), vec![clip(ANCHOR_A, 0, 0, 100)], Vec::new(), Vec::new(), Vec::new())
            .await;
    let ntsc = Rate { num: 30_000, den: 1001 };
    project.assets[0].frames = i64::MAX;
    revision.rate = ntsc;
    revision.frames = 1_000;
    revision.clips[0].out_frame = i64::MAX;
    revision.overlays = vec![overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_A, in_frame: 0 },
        50,
        i64::MAX,
        1,
    )];
    revision.captions = vec![caption(Uuid::new_v4(), 50, i64::MAX, "极端帧数")];

    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let root = parse_xml(&xml);
    let resources = root.child("resources").expect("resources");
    assert_reference_integrity(&root, resources);
    let expected_max_duration = format!("{}/30000s", i128::from(i64::MAX) * 1001);
    assert!(xml.contains(&format!("duration=\"{expected_max_duration}\" hasVideo=\"1\"")));
    let expected_title_duration = format!("{}/30000s", (i128::from(i64::MAX) - 50) * 1001);
    let (sequence, spine) = sequence_and_spine(&root);
    assert_eq!(sequence.attr("duration"), Some("1001000/30000s"));
    assert_eq!(spine.children.len(), 1);
    let clip = &spine.children[0];
    assert_eq!(clip.attr("offset"), Some("0/30000s"));
    assert_eq!(clip.attr("start"), Some("0/30000s"));
    assert_eq!(clip.attr("duration"), Some(expected_max_duration.as_str()));
    let overlay = clip
        .children_named("asset-clip")
        .into_iter()
        .find(|child| child.attr("lane") == Some("1"))
        .expect("extreme overlay");
    assert_eq!(overlay.attr("offset"), Some("50050/30000s"));
    let title = clip.children_named("title").into_iter().next().expect("extreme title");
    assert_eq!(title.attr("offset"), Some("50050/30000s"));
    assert_eq!(title.attr("duration"), Some(expected_title_duration.as_str()));
}

#[tokio::test]
#[ignore = "manual: set CUTLINE_T16B_GAP_SAMPLE_DIR to write gap anchor samples for verify_fcpxml.py"]
async fn writes_t16b_gap_samples_for_external_verification() {
    let dir = PathBuf::from(
        std::env::var_os("CUTLINE_T16B_GAP_SAMPLE_DIR")
            .expect("set CUTLINE_T16B_GAP_SAMPLE_DIR to a new or empty directory"),
    );
    if dir.exists() {
        assert!(
            fs::read_dir(&dir).expect("read sample dir").next().is_none(),
            "sample directory must be empty: {}",
            dir.display()
        );
    } else {
        fs::create_dir_all(&dir).expect("create sample dir");
    }

    // Missing first asset: leading gap [0,100) with pre-first overlay/caption/cue.
    {
        let clips = vec![
            clip(ANCHOR_MISSING, 0, 0, 100),
            clip(ANCHOR_B, 100, 0, 100),
        ];
        let overlays = vec![overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 50 },
            20,
            40,
            1,
        )];
        let captions = vec![
            caption(Uuid::new_v4(), 20, 40, "首段缺失间隙字幕"),
            caption(Uuid::new_v4(), 110, 130, "有效片段字幕"),
        ];
        let cues = vec![
            Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
            Cue::from_parts(ANCHOR_MUSIC, "music", 6_000, 200, 0, 1_000, -3.0, 0, 0).unwrap(),
        ];
        let (_store, workspace, project, revision) =
            build_anchor_fixture(&dir.join("missing-first-fixture"), clips, overlays, captions, cues).await;
        let output = dir.join("missing-first-gap.fcpxml");
        fs::write(&output, render::export_fcpxml(&workspace, &project, &revision)).expect("write missing-first sample");
        println!("fcpxml gap sample: {}", output.display());
    }

    // Nonzero first clip: leading gap [0,100), clip [100,200), gap [200,300), clip [300,400).
    {
        let clips = vec![
            clip(ANCHOR_A, 100, 10, 110),
            clip(ANCHOR_B, 300, 20, 120),
        ];
        let overlays = vec![
            overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_B, in_frame: 5 }, 20, 40, 1),
            overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_B, in_frame: 50 }, 110, 130, 1),
            overlay(Uuid::new_v4(), OverlaySource::Asset { id: ANCHOR_A, in_frame: 100 }, 250, 270, 1),
        ];
        let captions = vec![
            caption(Uuid::new_v4(), 20, 40, "前置字幕"),
            caption(Uuid::new_v4(), 180, 220, "跨父片段尾"),
            caption(Uuid::new_v4(), 250, 270, "间隙字幕"),
        ];
        let cues = vec![
            Cue::from_parts(ANCHOR_MUSIC, "music", 4_800, 0, 0, 1_000, -6.0, 0, 0).unwrap(),
            Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 1_000, -3.0, 0, 0).unwrap(),
        ];
        let (_store, workspace, project, revision) =
            build_anchor_fixture(&dir.join("nonzero-first-fixture"), clips, overlays, captions, cues).await;
        let output = dir.join("nonzero-start-gap.fcpxml");
        fs::write(&output, render::export_fcpxml(&workspace, &project, &revision)).expect("write nonzero-start sample");
        println!("fcpxml gap sample: {}", output.display());
    }

    // Missing middle clip asset: [100,200) gap occupies the missing media interval.
    {
        let clips = vec![
            clip(ANCHOR_A, 0, 0, 100),
            clip(ANCHOR_MISSING, 100, 0, 100),
            clip(ANCHOR_B, 200, 0, 100),
        ];
        let overlays = vec![overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_A, in_frame: 10 },
            120,
            140,
            1,
        )];
        let captions = vec![caption(Uuid::new_v4(), 130, 160, "缺段字幕")];
        let cues = vec![Cue::from_parts(ANCHOR_MUSIC, "music", 6_000, 0, 0, 1_000, -6.0, 0, 0).unwrap()];
        let (_store, workspace, project, revision) =
            build_anchor_fixture(&dir.join("missing-middle-fixture"), clips, overlays, captions, cues).await;
        let output = dir.join("missing-middle-gap.fcpxml");
        fs::write(&output, render::export_fcpxml(&workspace, &project, &revision)).expect("write missing-middle sample");
        println!("fcpxml gap sample: {}", output.display());
    }

    // Tail gap [200,250) up to revision.frames.
    {
        let clips = vec![clip(ANCHOR_A, 100, 0, 100)];
        let overlays = vec![overlay(
            Uuid::new_v4(),
            OverlaySource::Asset { id: ANCHOR_B, in_frame: 10 },
            210,
            230,
            1,
        )];
        let captions = vec![caption(Uuid::new_v4(), 220, 240, "尾部字幕")];
        let cues = vec![Cue::from_parts(ANCHOR_MUSIC, "music", 8_400, 0, 0, 1_000, -6.0, 0, 0).unwrap()];
        let (_store, workspace, project, mut revision) =
            build_anchor_fixture(&dir.join("tail-gap-fixture"), clips, overlays, captions, cues).await;
        revision.frames = 250;
        let output = dir.join("tail-gap.fcpxml");
        fs::write(&output, render::export_fcpxml(&workspace, &project, &revision)).expect("write tail sample");
        println!("fcpxml gap sample: {}", output.display());
    }
}

#[tokio::test]
#[ignore = "manual: set CUTLINE_T16B_SAMPLE_DIR to write a speed/anchor sample for verify_fcpxml.py"]
async fn writes_t16b_speed_sample_for_external_verification() {
    let dir = PathBuf::from(
        std::env::var_os("CUTLINE_T16B_SAMPLE_DIR")
            .expect("set CUTLINE_T16B_SAMPLE_DIR to a new or empty directory"),
    );
    if dir.exists() {
        assert!(
            fs::read_dir(&dir).expect("read sample dir").next().is_none(),
            "sample directory must be empty: {}",
            dir.display()
        );
    } else {
        fs::create_dir_all(&dir).expect("create sample dir");
    }
    let mut speed_125 = clip(ANCHOR_A, 0, 50, 550);
    speed_125.speed = 1.25;
    speed_125.scale = 1.2;
    speed_125.gain_db = -3.0;
    let mut speed_200 = clip(ANCHOR_B, 400, 100, 300);
    speed_200.speed = 2.0;
    speed_200.gain_db = 1.5;
    let mut overlay_speed = overlay(
        Uuid::new_v4(),
        OverlaySource::Asset { id: ANCHOR_A, in_frame: 100 },
        360,
        460,
        1,
    );
    overlay_speed.speed = 2.0;
    let (_store, workspace, project, revision) = build_anchor_fixture(
        &dir,
        vec![speed_125, speed_200],
        vec![overlay_speed],
        vec![caption(Uuid::new_v4(), 450, 480, "变速样例字幕")],
        vec![Cue::from_parts(ANCHOR_MUSIC, "music", 1_000, 0, 0, 1_000, -12.0, 0, 0).unwrap()],
    )
    .await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let output = dir.join("speed-anchor-sample.fcpxml");
    fs::write(&output, xml).expect("write speed sample fcpxml");
    println!("fcpxml speed sample: {}", output.display());
    println!("workspace: {}", workspace.dir.display());
}

#[tokio::test]
#[ignore = "manual: set CUTLINE_T16A_SAMPLE_DIR to write a special-character sample for verify_fcpxml.py"]
async fn writes_special_sample_for_external_verification() {
    let dir = PathBuf::from(
        std::env::var_os("CUTLINE_T16A_SAMPLE_DIR")
            .expect("set CUTLINE_T16A_SAMPLE_DIR to a new or empty directory"),
    );
    if dir.exists() {
        assert!(
            fs::read_dir(&dir).expect("read sample dir").next().is_none(),
            "sample directory must be empty: {}",
            dir.display()
        );
    } else {
        fs::create_dir_all(&dir).expect("create sample dir");
    }
    let (_store, workspace, project, revision) = build_special_fixture(&dir).await;
    let xml = render::export_fcpxml(&workspace, &project, &revision);
    let output = dir.join("sample.fcpxml");
    fs::write(&output, xml).expect("write sample fcpxml");
    println!("fcpxml sample: {}", output.display());
    println!("workspace: {}", workspace.dir.display());
}
