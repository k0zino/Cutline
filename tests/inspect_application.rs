//! T06-A：固定旧 `inspect_project` 行为，并验证只读应用函数与旧 Pi 入口返回相同项目事实。

use std::{path::PathBuf, sync::Arc};

use cutline::{
    agent::{self, Outcome},
    application::inspect::{
        InspectProjectContent, InspectProjectRequest, InspectProjectResult, ProjectContext,
        inspect_project, inspect_project_value,
    },
    audio::{Analysis, Cue, Mix, Sound},
    cover::Artwork,
    media::Engines,
    project::{
        Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay, OverlayMode, OverlaySource,
        Project, Revision,
    },
    store::{Store, Workspace},
    time::Rate,
};
use serde_json::{Value, json};
use uuid::Uuid;

struct Fixture {
    _temp: tempfile::TempDir,
    _store: Store,
    workspace: Arc<Workspace>,
}

async fn open_fixture(name: &str) -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let store = Store::open(&temp.path().join("data")).expect("open store");
    let created = store.create(name.into()).await.expect("create project");
    let workspace = store.get(created.id).await.expect("workspace");
    Fixture { _temp: temp, _store: store, workspace }
}

struct Populated {
    asset_id: Uuid,
    revision_id: Uuid,
    source_path: PathBuf,
}

async fn populate_v1(workspace: &Workspace, with_media: bool) -> Populated {
    let asset = Asset {
        id: Uuid::new_v4(),
        name: "sample.mp4".into(),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames: 100,
        has_audio: true,
        cuts: vec![50],
        samples: vec![0, 50, 99],
        external_path: None,
        workspace_rel: None,
    };
    let sound = Sound {
        id: Uuid::new_v4(),
        turn_id: None,
        name: "背景音乐".into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 5000,
            lufs: Some(-14.0),
            true_peak_db: Some(-1.0),
            strongest_ms: 250,
            rms_bin_ms: 100,
            attacks_ms: vec![100],
            quiet_ms: vec![(0, 100)],
            rms_db: vec![-20, -19],
        },
        workspace_rel: None,
    };
    let artwork = Artwork {
        id: Uuid::new_v4(),
        name: "badge".into(),
        model: Some("art-v1".into()),
        width: 240,
        height: 160,
        workspace_rel: None,
    };
    let clip = Clip {
        id: Uuid::new_v4(),
        asset_id: asset.id,
        in_frame: 0,
        out_frame: 100,
        start_frame: 0,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: 0.0,
        transition_in: None,
    };
    let overlay = Overlay {
        id: Uuid::new_v4(),
        track: 1,
        source: OverlaySource::Asset { id: asset.id, in_frame: 0 },
        start_frame: 10,
        end_frame: 30,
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
    };
    let caption = Caption {
        transcript_asset: None,
        id: Uuid::new_v4(),
        start_frame: 5,
        end_frame: 15,
        text: "你好".into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    };
    let mut mix = Mix::default();
    mix.cues.push(
        Cue::from_parts(sound.id, "music", 1000, 0, 0, 2000, -12.0, 0, 0).expect("valid cue"),
    );
    let revision = Revision {
        id: Uuid::new_v4(),
        number: 1,
        parent: None,
        actor: "user".into(),
        turn_id: Uuid::new_v4(),
        clips: vec![clip],
        rate: Rate { num: 25, den: 1 },
        width: 1920,
        height: 1080,
        frames: 100,
        focus_frame: 0,
        mix,
        overlays: vec![overlay],
        captions: vec![caption],
    };
    let revision_id = revision.id;
    workspace
        .update(|project| {
            project.rate = Some(Rate { num: 25, den: 1 });
            project.assets.push(asset.clone());
            project.sounds.push(sound);
            project.artwork.push(artwork);
            project.revisions.push(revision);
            project.current = Some(revision_id);
            Ok(())
        })
        .await
        .expect("populate project");
    let source_path = workspace.source_path(&asset);
    if with_media {
        std::fs::write(&source_path, b"fixture media placeholder").expect("write fixture source");
        std::fs::create_dir_all(source_path.parent().expect("media dir")).expect("media dir exists");
        std::fs::write(workspace.asset_transcript_path(asset.id), b"{}").expect("write fixture transcript");
    }
    Populated { asset_id: asset.id, revision_id, source_path }
}

async fn legacy_inspect(workspace: &Workspace, arguments: Value) -> Result<(String, String), String> {
    let provider = agent::Provider::from_env().expect("default provider config");
    let engines = Engines::from_env();
    let outcome: Outcome = agent::use_tool(
        "inspect_project",
        arguments,
        &provider,
        &engines,
        workspace,
        Uuid::new_v4(),
    )
    .await
    .map_err(|error| error.to_string())?;
    let (summary, content) = outcome.into_pi();
    assert_eq!(content.len(), 1, "inspect_project returns one text block");
    let text = content[0]["text"].as_str().expect("text block").to_string();
    Ok((summary, text))
}

async fn assert_same_as_legacy(
    workspace: &Workspace,
    project: &Project,
    arguments: &Value,
) -> InspectProjectResult {
    let before = serde_json::to_value(project).expect("serialize project before");
    let result = inspect_project_value(ProjectContext::new(workspace, project), arguments)
        .expect("application inspect should succeed");
    let (legacy_summary, legacy_text) = legacy_inspect(workspace, arguments.clone())
        .await
        .expect("legacy inspect should succeed");
    assert_eq!(legacy_summary, result.summary);
    assert_eq!(result.summary, format!(
        "{} 个素材 · {} 个片段",
        project.assets.len(),
        project.current().map_or(0, |revision| revision.clips.len())
    ));
    match &result.content {
        InspectProjectContent::CompactText(text) => assert_eq!(&legacy_text, text),
        InspectProjectContent::Json(value) => {
            let legacy_value: Value = serde_json::from_str(&legacy_text).expect("legacy JSON");
            assert_eq!(&legacy_value, value);
            assert_eq!(legacy_text, value.to_string());
        }
    }
    let after = serde_json::to_value(workspace.snapshot().await).expect("serialize project after");
    assert_eq!(before, after, "inspect_project must stay read-only");
    result
}

#[tokio::test]
async fn empty_project_compact_and_json_match_fixed_legacy_behavior() {
    let fixture = open_fixture("Inspect 空项目").await;
    let project = fixture.workspace.snapshot().await;
    assert!(project.assets.is_empty());

    let compact_args = json!({"compact": true});
    let result = assert_same_as_legacy(&fixture.workspace, &project, &compact_args).await;
    let expected = format!(
        "Project \"Inspect 空项目\" | rate: unset | work_dir: {}\nAssets: (none)\nTimeline: empty (expected_revision: null)",
        fixture.workspace.work_dir().display()
    );
    assert_eq!(result.summary, "0 个素材 · 0 个片段");
    assert_eq!(result.content, InspectProjectContent::CompactText(expected));

    let json_args = json!({});
    let result = assert_same_as_legacy(&fixture.workspace, &project, &json_args).await;
    let InspectProjectContent::Json(view) = result.content else {
        panic!("default inspect must return JSON");
    };
    assert_eq!(view["project_name"], "Inspect 空项目");
    assert_eq!(view["frame_rate"], Value::Null);
    assert_eq!(view["assets"], json!([]));
    assert_eq!(view["sounds"], json!([]));
    assert_eq!(view["background_images"], json!([]));
    assert_eq!(view["current_revision"], Value::Null);
    assert_eq!(view["current_revision_paths"], Value::Null);
    assert_eq!(view["work_dir"], json!(fixture.workspace.work_dir()));

    // detail="json" forces JSON even when compact=true; old/new agree.
    let detailed = json!({"compact": true, "detail": "json"});
    let result = assert_same_as_legacy(&fixture.workspace, &project, &detailed).await;
    assert!(matches!(result.content, InspectProjectContent::Json(_)));
}

#[tokio::test]
async fn v1_project_short_ids_and_compact_digest_match_fixed_legacy_behavior() {
    let fixture = open_fixture("Inspect 有版本").await;
    let populated = populate_v1(&fixture.workspace, true).await;
    let project = fixture.workspace.snapshot().await;

    let compact_args = json!({"compact": true, "detail": "compact"});
    let result = assert_same_as_legacy(&fixture.workspace, &project, &compact_args).await;
    let expected = format!(
        "Project \"Inspect 有版本\" | rate: 25.00 fps (25/1) | work_dir: {}
Assets (1):
  a1: \"sample.mp4\" (100f / 4.00s, 1920x1080, audio=true, transcript=cached)
Artwork: img1=\"badge\"(240x160)
Sounds: s1=\"背景音乐\"(5000ms,peak@250ms)
Current Timeline: v1 (100f / 4.00s, 1920x1080, 2 visual tracks, 1 captions, 1 audio cues)
  c1 [track 1]: a1[0..100] -> tl 0..100
  ov1 [track 2]: a1[0..] -> tl 10..30 (Pip)
  cap1: tl 5..15 \"你好\"
  mix: source_gain=0.0dB, duck_music=false, cues=1",
        fixture.workspace.work_dir().display()
    );
    assert_eq!(result.summary, "1 个素材 · 1 个片段");
    assert_eq!(result.content, InspectProjectContent::CompactText(expected));

    let json_args = json!({"compact": false});
    let result = assert_same_as_legacy(&fixture.workspace, &project, &json_args).await;
    let InspectProjectContent::Json(view) = result.content else {
        panic!("non-compact inspect must return JSON");
    };
    assert_eq!(view["frame_rate"], json!({"num": 25, "den": 1}));
    assert_eq!(view["assets"][0]["alias"], "a1");
    assert_eq!(view["assets"][0]["asset_id"], json!(populated.asset_id));
    assert_eq!(view["assets"][0]["has_transcript"], true);
    assert_eq!(view["assets"][0]["path"], json!(populated.source_path));
    assert_eq!(view["sounds"][0]["alias"], "s1");
    assert_eq!(view["sounds"][0]["duration_ms"], 5000);
    assert_eq!(view["background_images"][0]["alias"], "img1");
    assert_eq!(view["current_revision"]["id"], json!(populated.revision_id));
    let original = view["current_revision_paths"]["original_audio_path"]
        .as_str()
        .expect("original audio path");
    assert!(original.contains(&populated.revision_id.to_string()));
    assert_eq!(
        view["current_revision_paths"]["video_path"],
        json!(fixture.workspace.revision_dir(populated.revision_id).join("preview.mp4"))
    );

    // Direct typed request entry point agrees with the JSON-value entry point.
    let direct = inspect_project(
        ProjectContext::new(&fixture.workspace, &project),
        &InspectProjectRequest { compact: true, detail: None },
    );
    assert_eq!(direct.summary, "1 个素材 · 1 个片段");
    assert!(matches!(direct.content, InspectProjectContent::CompactText(_)));
}

#[tokio::test]
async fn missing_media_project_keeps_short_ids_and_does_not_create_files() {
    let fixture = open_fixture("Inspect 缺素材").await;
    let populated = populate_v1(&fixture.workspace, false).await;
    assert!(!populated.source_path.exists());
    let project = fixture.workspace.snapshot().await;

    let result = assert_same_as_legacy(&fixture.workspace, &project, &json!({"compact": true})).await;
    let InspectProjectContent::CompactText(text) = result.content else {
        panic!("compact inspect");
    };
    assert!(text.contains("a1: \"sample.mp4\" (100f / 4.00s, 1920x1080, audio=true, transcript=no)"));
    assert!(text.contains("c1 [track 1]: a1[0..100] -> tl 0..100"));
    assert!(!populated.source_path.exists(), "inspect must not create missing source files");

    let result = assert_same_as_legacy(&fixture.workspace, &project, &json!({})).await;
    let InspectProjectContent::Json(view) = result.content else {
        panic!("JSON inspect");
    };
    assert_eq!(view["assets"][0]["alias"], "a1");
    assert_eq!(view["assets"][0]["has_transcript"], false);
    assert_eq!(view["assets"][0]["path"], json!(populated.source_path));
    assert_eq!(view["current_revision"]["id"], json!(populated.revision_id));
    assert!(!populated.source_path.exists());

    let revisions_before = fixture.workspace.snapshot().await.revisions.len();
    let result = assert_same_as_legacy(&fixture.workspace, &project, &json!({"compact": true, "detail": "json"})).await;
    assert!(matches!(result.content, InspectProjectContent::Json(_)));
    assert_eq!(fixture.workspace.snapshot().await.revisions.len(), revisions_before);
}

#[tokio::test]
async fn invalid_inspect_arguments_keep_legacy_error_text_without_mutation() {
    let fixture = open_fixture("Inspect 错误").await;
    populate_v1(&fixture.workspace, true).await;
    let project = fixture.workspace.snapshot().await;
    let before = serde_json::to_value(&project).expect("serialize project");

    for arguments in [json!({"bad": true}), json!({"compact": "yes"}), json!({"detail": 1}), json!([])] {
        let app_error = inspect_project_value(ProjectContext::new(&fixture.workspace, &project), &arguments)
            .expect_err("invalid arguments must be rejected");
        assert_eq!(app_error.code, "invalid_arguments");
        assert_eq!(app_error.message, "inspect_project 参数无效");
        let legacy_error = legacy_inspect(&fixture.workspace, arguments).await.expect_err("legacy must reject");
        assert_eq!(legacy_error, "inspect_project 参数无效");
    }
    let after = serde_json::to_value(fixture.workspace.snapshot().await).expect("serialize project after");
    assert_eq!(before, after);
}
