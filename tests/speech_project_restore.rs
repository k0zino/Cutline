//! T29 接入阶段（纯 Project/编译层）：`Operation::InsertSource`、SpanMap 插入投影与
//! `CompiledSpeechPlan::to_project_edit_with_assets` 的端到端验证。
//!
//! 本文件不涉及 Store 持久化、API、Pi、MCP 或接缝记录落盘；只用真实 `Project`
//! fixture 验证 `project::plan` 可执行结果。

use std::collections::{BTreeMap, HashMap};

use cutline::{
    audio::{Analysis, Cue, Mix, Sound},
    project::{
        self, Asset, Caption, CaptionColor, CaptionPosition, CaptionStyle, Clip, Overlay,
        OverlayMode, OverlaySource, Project, Revision, Transition, TransitionKind, Turn,
    },
    speech::{
        CompiledSpeechPlan, RestorePauseAmount, SPEECH_EDIT_SCHEMA_V1, SpeechCompileInput,
        SpeechCompileLedger, SpeechEditErrorCode, SpeechFrameRange, SpeechSnapshot,
        SpeechSpanMap, SpeechTimelineProjection, SpeechTimingSnapshot,
        compile_speech_request, compile_speech_request_value, parse_speech_request_value,
    },
    time::Rate,
};
use serde_json::{Value, json};
use uuid::Uuid;

fn rate25() -> Rate {
    Rate { num: 25, den: 1 }
}

fn ntsc() -> Rate {
    Rate { num: 30000, den: 1001 }
}

fn asset(id: Uuid, frames: i64) -> Asset {
    Asset {
        id,
        name: format!("asset-{id}"),
        extension: "mp4".into(),
        width: 1920,
        height: 1080,
        frames,
        has_audio: true,
        cuts: Vec::new(),
        samples: Vec::new(),
        external_path: None,
        workspace_rel: None,
    }
}

fn sound(id: Uuid) -> Sound {
    Sound {
        id,
        turn_id: None,
        name: "music".into(),
        credit: None,
        synth: None,
        analysis: Analysis {
            duration_ms: 20_000,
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

fn clip(id: Uuid, asset_id: Uuid, start_frame: i64, in_frame: i64, out_frame: i64) -> Clip {
    Clip {
        id,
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

fn caption(id: Uuid, start: i64, end: i64, text: &str) -> Caption {
    Caption {
        transcript_asset: None,
        id,
        start_frame: start,
        end_frame: end,
        text: text.into(),
        style: CaptionStyle::Subtitle,
        position: CaptionPosition::Bottom,
        color: CaptionColor::White,
        size: 100,
        highlight: None,
    }
}

fn overlay(
    id: Uuid,
    asset_id: Uuid,
    start: i64,
    end: i64,
    in_frame: i64,
) -> Overlay {
    Overlay {
        id,
        track: 1,
        source: OverlaySource::Asset {
            id: asset_id,
            in_frame,
        },
        start_frame: start,
        end_frame: end,
        mode: OverlayMode::Pip,
        x: 72,
        y: 8,
        width_pct: 24,
        opacity: 100,
        fade_frames: 2,
        scale: 1.0,
        focus_x: 50,
        focus_y: 50,
        speed: 1.0,
        gain_db: -96.0,
    }
}

fn cue(sound_id: Uuid, role: &str, at_ms: u32, in_ms: u32, duration_ms: u32, gain_db: f32) -> Cue {
    Cue::from_parts(
        sound_id,
        role,
        at_ms,
        in_ms,
        0,
        duration_ms,
        gain_db,
        100,
        100,
    )
    .expect("valid cue")
}

fn role_name(cue: &Cue) -> String {
    serde_json::to_value(&cue.role)
        .expect("role serializes")
        .as_str()
        .expect("role string")
        .to_owned()
}

#[allow(clippy::too_many_arguments)]
fn revision(
    number: usize,
    parent: Option<Uuid>,
    rate: Rate,
    clips: Vec<Clip>,
    frames: i64,
    mix: Mix,
    overlays: Vec<Overlay>,
    captions: Vec<Caption>,
) -> Revision {
    Revision {
        id: Uuid::new_v4(),
        number,
        parent,
        actor: "test".into(),
        turn_id: Uuid::new_v4(),
        clips,
        rate,
        width: 1920,
        height: 1080,
        frames,
        focus_frame: 0,
        mix,
        overlays,
        captions,
    }
}

fn project_with(
    rate: Rate,
    assets: Vec<Asset>,
    sounds: Vec<Sound>,
    revisions: Vec<Revision>,
    current: Option<Uuid>,
) -> Project {
    Project {
        id: Uuid::new_v4(),
        name: "speech-project-restore".into(),
        created_at: 0,
        rate: Some(rate),
        assets,
        revisions,
        current,
        previews: BTreeMap::new(),
        preview_tasks: BTreeMap::new(),
        timings: BTreeMap::new(),
        turns: Vec::new(),
        artwork: Vec::new(),
        covers: Vec::new(),
        sounds,
        workspace_dir: None,
        workspace_files: Vec::new(),
        workspace_issues: Vec::new(),
    }
}

fn two_clip_project(rate: Rate, gaps: (i64, i64)) -> (Project, Uuid, Uuid, Uuid) {
    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let (c1_out, c2_in) = gaps;
    let rev = revision(
        1,
        None,
        rate,
        vec![
            clip(c1, asset_id, 0, 0, c1_out),
            clip(c2, asset_id, c1_out, c2_in, c2_in + 48),
        ],
        c1_out + 48,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    let current = rev.id;
    (
        project_with(
            rate,
            vec![asset(asset_id, 300)],
            Vec::new(),
            vec![rev],
            Some(current),
        ),
        asset_id,
        c1,
        c2,
    )
}

fn edit_from_json(value: Value) -> project::Edit {
    serde_json::from_value(value).expect("valid Edit JSON")
}

fn insert_edit_json(asset_id: impl Into<String>, in_frame: i64, out_frame: i64, timeline_frame: i64) -> Value {
    json!({
        "expected_revision": "v1",
        "operations": [{
            "op": "insert_source",
            "asset_id": asset_id.into(),
            "in_frame": in_frame,
            "out_frame": out_frame,
            "timeline_frame": timeline_frame,
        }]
    })
}

fn plan_ok(project: &Project, edit: project::Edit) -> Revision {
    let turn = Turn::new("insert/restore".into(), None, None);
    project::plan(project, &turn, edit).expect("plan must succeed")
}

fn find_caption<'a>(revision: &'a Revision, id: Uuid) -> &'a Caption {
    revision
        .captions
        .iter()
        .find(|item| item.id == id)
        .expect("caption present")
}

fn find_overlay<'a>(revision: &'a Revision, id: Uuid) -> &'a Overlay {
    revision
        .overlays
        .iter()
        .find(|item| item.id == id)
        .expect("overlay present")
}

fn insert_fields(edit: &project::Edit) -> Vec<(String, i64, i64, i64, f32)> {
    edit.operations
        .iter()
        .filter_map(|operation| match operation {
            project::Operation::InsertSource {
                asset_id,
                in_frame,
                out_frame,
                timeline_frame,
                speed,
                ..
            } => Some((asset_id.clone(), *in_frame, *out_frame, *timeline_frame, *speed)),
            _ => None,
        })
        .collect()
}

fn overlay_fields(edit: &project::Edit) -> Vec<(String, i64, i64, f32)> {
    edit.overlay_ops
        .iter()
        .filter_map(|operation| match operation {
            project::OverlayOp::Add {
                source: project::OverlaySourceInput::Asset { id, in_frame },
                start_frame,
                end_frame,
                ..
            } => Some((id.clone(), *start_frame, *end_frame, *in_frame as f32)),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Operation schema / validation
// ---------------------------------------------------------------------------

#[test]
fn insert_source_serde_defaults_deny_unknown_and_preserve_legacy_operations() {
    let edit = edit_from_json(json!({
        "expected_revision": null,
        "operations": [
            {"op": "append", "asset_id": "a1", "in_frame": 0, "out_frame": 10},
            {"op": "trim_start", "clip_id": "c1", "frames": 1},
            {"op": "trim_end", "clip_id": "c1", "frames": 1},
            {"op": "move", "clip_id": "c1", "after_clip_id": "c2"},
            {"op": "remove", "clip_id": "c1"},
            {"op": "remove_range", "start_frame": 0, "end_frame": 2},
            {"op": "remove_ranges", "ranges": [{"start_frame": 0, "end_frame": 2}]},
            {"op": "keep_range", "start_frame": 0, "end_frame": 2},
            {"op": "keep_ranges", "ranges": [{"start_frame": 0, "end_frame": 2}]},
            {"op": "split", "frame": 1},
            {"op": "splits", "frames": [1]},
            {"op": "set_clip", "clip_id": "c1", "scale": null, "focus_x": null,
             "focus_y": null, "speed": null, "gain_db": null, "transition_in": null},
            {"op": "insert_source", "asset_id": "a1", "in_frame": 5,
             "out_frame": 15, "timeline_frame": 0}
        ]
    }));
    assert_eq!(edit.operations.len(), 13);
    let project::Operation::InsertSource {
        asset_id,
        in_frame,
        out_frame,
        timeline_frame,
        scale,
        focus_x,
        focus_y,
        speed,
        gain_db,
        transition_in,
    } = &edit.operations[12]
    else {
        panic!("insert_source variant expected");
    };
    assert_eq!(asset_id, "a1");
    assert_eq!((*in_frame, *out_frame, *timeline_frame), (5, 15, 0));
    assert_eq!((*scale, *focus_x, *focus_y, *speed, *gain_db), (1.0, 50, 50, 1.0, 0.0));
    assert!(transition_in.is_none());

    // Unknown fields inside insert_source are rejected by deny_unknown_fields.
    let unknown_field: Result<project::Edit, _> = serde_json::from_value(json!({
        "expected_revision": null,
        "operations": [{
            "op": "insert_source",
            "asset_id": "a1",
            "in_frame": 0,
            "out_frame": 10,
            "timeline_frame": 0,
            "extra": 1
        }]
    }));
    assert!(unknown_field.is_err());

    let unknown_op: Result<project::Edit, _> = serde_json::from_value(json!({
        "expected_revision": null,
        "operations": [{"op": "restore_range", "asset_id": "a1"}]
    }));
    assert!(unknown_op.is_err());
}

#[test]
fn insert_source_rejects_invalid_ranges_speed_points_assets_and_limits() {
    let (project, asset_id, _c1, _c2) = two_clip_project(rate25(), (60, 72));
    let cases = [
        (insert_edit_json(asset_id.to_string(), 0, 301, 60), "素材入点或出点超出范围"),
        (insert_edit_json(asset_id.to_string(), -1, 10, 60), "素材入点或出点超出范围"),
        (insert_edit_json(asset_id.to_string(), 10, 10, 60), "素材入点或出点超出范围"),
        (insert_edit_json(asset_id.to_string(), 10, 9, 60), "素材入点或出点超出范围"),
        (json!({"expected_revision": "v1", "operations": [{
            "op": "insert_source", "asset_id": asset_id.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 60, "speed": 0.24
        }]}), "倍速须在"),
        (json!({"expected_revision": "v1", "operations": [{
            "op": "insert_source", "asset_id": asset_id.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 60, "speed": 4.01
        }]}), "倍速须在"),
        (insert_edit_json(asset_id.to_string(), 10, 20, -1), "须在时间线范围"),
        (insert_edit_json(asset_id.to_string(), 10, 20, 109), "须在时间线范围"),
        (insert_edit_json(asset_id.to_string(), 10, 20, 30), "必须在主轨片段边界"),
        (insert_edit_json(Uuid::new_v4().to_string(), 10, 20, 60), "找不到该素材"),
        (insert_edit_json("a9", 10, 20, 60), "找不到视频素材"),
        (json!({"expected_revision": "v1", "operations": [{
            "op": "insert_source", "asset_id": asset_id.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 60, "scale": 0.9
        }]}), "缩放倍数"),
        (json!({"expected_revision": "v1", "operations": [{
            "op": "insert_source", "asset_id": asset_id.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 60, "focus_x": 101
        }]}), "焦点坐标"),
        (json!({"expected_revision": "v1", "operations": [{
            "op": "insert_source", "asset_id": asset_id.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 60, "gain_db": 19.0
        }]}), "片段音量增益"),
        (json!({"expected_revision": "v1", "operations": [{
            "op": "insert_source", "asset_id": asset_id.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 60,
            "transition_in": {"kind": "fade", "duration_frames": 40}
        }]}), "转场时长"),
    ];
    for (edit_value, expected) in cases {
        let edit = edit_from_json(edit_value.clone());
        let turn = Turn::new("reject".into(), None, None);
        let error = project::plan(&project, &turn, edit).err().unwrap_or_else(|| panic!("must reject {edit_value}"));
        assert!(
            error.to_string().contains(expected),
            "expected message containing {expected:?}, got {error:#}"
        );
    }

    // MAX_CLIPS: an existing 256-clip revision cannot accept another inserted clip.
    let asset_id = Uuid::new_v4();
    let max_clips = 256usize;
    let clips = (0..max_clips)
        .map(|i| clip(Uuid::new_v4(), asset_id, i as i64, 0, 1))
        .collect();
    let rev = revision(
        1,
        None,
        rate25(),
        clips,
        max_clips as i64,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 100)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let edit = edit_from_json(insert_edit_json(asset_id.to_string(), 0, 1, max_clips as i64));
    let turn = Turn::new("too many".into(), None, None);
    let error = project::plan(&project, &turn, edit).err().expect("must enforce MAX_CLIPS");
    assert!(error.to_string().contains("256"), "unexpected error: {error:#}");

    // MAX_SECONDS (25 fps -> 45_000 frames for 1800 s).
    let long_asset = Uuid::new_v4();
    let project = project_with(
        rate25(),
        vec![asset(long_asset, 50_000)],
        Vec::new(),
        Vec::new(),
        None,
    );
    let edit = edit_from_json(json!({
        "expected_revision": null,
        "operations": [{
            "op": "insert_source", "asset_id": long_asset.to_string(),
            "in_frame": 0, "out_frame": 45_001, "timeline_frame": 0
        }]
    }));
    let turn = Turn::new("too long".into(), None, None);
    let error = project::plan(&project, &turn, edit).err().expect("must enforce MAX_SECONDS");
    assert!(error.to_string().contains("30 分钟"), "unexpected error: {error:#}");

    // Empty timeline only accepts insertion at frame 0.
    let empty_asset = Uuid::new_v4();
    let empty_project = project_with(
        rate25(),
        vec![asset(empty_asset, 100)],
        Vec::new(),
        Vec::new(),
        None,
    );
    let edit = edit_from_json(json!({
        "expected_revision": null,
        "operations": [{
            "op": "insert_source", "asset_id": empty_asset.to_string(),
            "in_frame": 0, "out_frame": 10, "timeline_frame": 1
        }]
    }));
    let turn = Turn::new("empty".into(), None, None);
    assert!(project::plan(&empty_project, &turn, edit).is_err());

}

#[test]
fn insert_source_into_empty_start_middle_end_preserves_existing_clip_sources() {
    // Empty timeline -> first revision.
    let asset_id = Uuid::new_v4();
    let empty_project = project_with(
        rate25(),
        vec![asset(asset_id, 100)],
        Vec::new(),
        Vec::new(),
        None,
    );
    let edit = edit_from_json(json!({
        "expected_revision": null,
        "operations": [{
            "op": "insert_source", "asset_id": "a1",
            "in_frame": 10, "out_frame": 30, "timeline_frame": 0,
            "scale": 1.5, "focus_x": 60, "focus_y": 40, "speed": 2.0,
            "gain_db": -3.5,
            "transition_in": {"kind": "fade", "duration_frames": 4}
        }]
    }));
    let planned = plan_ok(&empty_project, edit);
    assert_eq!(planned.number, 1);
    assert!(planned.parent.is_none());
    assert_eq!(planned.frames, 10, "20 source frames at 2x = 10 timeline frames");
    assert_eq!(planned.clips.len(), 1);
    let new_clip = &planned.clips[0];
    assert_eq!(new_clip.asset_id, asset_id);
    assert_eq!(new_clip.in_frame, 10);
    assert_eq!(new_clip.out_frame, 30);
    assert_eq!(new_clip.start_frame, 0);
    assert_eq!(new_clip.scale, 1.5);
    assert_eq!((new_clip.focus_x, new_clip.focus_y), (60, 40));
    assert_eq!(new_clip.speed, 2.0);
    assert_eq!(new_clip.gain_db, -3.5);
    assert_eq!(
        new_clip.transition_in,
        Some(Transition { kind: TransitionKind::Fade, duration_frames: 4 })
    );
    assert_eq!(planned.rate.num, 25);

    // Start / middle / end on a two-clip revision.
    let (project, asset_id, c1, c2) = two_clip_project(rate25(), (60, 72));
    let base = project.current().expect("current").clone();

    for (frame, expected_starts, expected_new_start, expected_frames) in [
        (0i64, vec![0i64, 12, 72], 0i64, 120i64),
        (60, vec![0, 60, 72], 60, 120),
        (108, vec![0, 60, 108], 108, 120),
    ] {
        let rev = plan_ok(&project, edit_from_json(insert_edit_json(asset_id.to_string(), 60, 72, frame)));
        assert_eq!(rev.clips.len(), 3, "frame={frame}");
        assert_eq!(rev.frames, expected_frames, "frame={frame}");
        assert_eq!(
            rev.clips.iter().map(|c| c.start_frame).collect::<Vec<_>>(),
            expected_starts,
            "frame={frame}"
        );
        // Existing clip ids and source ranges are untouched (no re-cut).
        let old1 = rev.clips.iter().find(|c| c.id == c1).expect("c1 survives");
        let old2 = rev.clips.iter().find(|c| c.id == c2).expect("c2 survives");
        assert_eq!((old1.in_frame, old1.out_frame), (0, 60));
        assert_eq!((old2.in_frame, old2.out_frame), (72, 120));
        // Existing clip order is stable (insertion only adds one new clip).
        let surviving_order: Vec<Uuid> = rev
            .clips
            .iter()
            .filter(|c| c.id == c1 || c.id == c2)
            .map(|c| c.id)
            .collect();
        assert_eq!(surviving_order, vec![c1, c2]);

        let inserted: Vec<&Clip> = rev
            .clips
            .iter()
            .filter(|c| c.id != c1 && c.id != c2)
            .collect();
        assert_eq!(inserted.len(), 1);
        let inserted = inserted[0];
        assert_ne!(inserted.id, base.clips[0].id);
        assert_eq!(inserted.start_frame, expected_new_start);
        assert_eq!((inserted.in_frame, inserted.out_frame), (60, 72));
        assert_eq!(inserted.asset_id, asset_id);
        assert_eq!(inserted.duration(), 12);
        // Defaults remain defaults.
        assert_eq!(inserted.scale, 1.0);
        assert_eq!((inserted.focus_x, inserted.focus_y), (50, 50));
        assert_eq!(inserted.speed, 1.0);
        assert_eq!(inserted.gain_db, 0.0);
        assert!(inserted.transition_in.is_none());
    }
}

// ---------------------------------------------------------------------------
// Projection of captions / overlays / music cues
// ---------------------------------------------------------------------------

#[test]
fn insertion_projects_captions_overlays_and_music_cues_at_25fps() {
    let asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let caps = [
        (Uuid::new_v4(), 10, 20, "early"),
        (Uuid::new_v4(), 50, 60, "ends-at-seam"),
        (Uuid::new_v4(), 60, 70, "starts-at-seam"),
        (Uuid::new_v4(), 50, 70, "crosses-seam"),
        (Uuid::new_v4(), 70, 80, "after"),
    ];
    let captions = caps
        .iter()
        .map(|&(id, s, e, text)| caption(id, s, e, text))
        .collect();
    let ov_cross = Uuid::new_v4();
    let ov_after = Uuid::new_v4();
    let overlays = vec![
        overlay(ov_cross, asset_id, 50, 70, 5),
        overlay(ov_after, asset_id, 70, 80, 20),
    ];
    let mut mix = Mix {
        source_gain_db: -1.0,
        duck_music: true,
        cues: vec![
            cue(sound_id, "music", 1000, 0, 1000, -12.0),
            cue(sound_id, "music", 2400, 0, 1000, -10.0),
            cue(sound_id, "music", 2800, 0, 1000, -8.0),
            cue(sound_id, "ambience", 2000, 0, 1000, -20.0),
            cue(sound_id, "effect", 2800, 0, 1000, -6.0),
        ],
    };
    mix.cues[1].in_ms = 11;
    mix.cues[2].in_ms = 22;
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c1, asset_id, 0, 0, 60),
            clip(c2, asset_id, 60, 72, 120),
        ],
        108,
        mix,
        overlays,
        captions,
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );

    let planned = plan_ok(&project, edit_from_json(insert_edit_json(asset_id.to_string(), 60, 72, 60)));
    assert_eq!(planned.frames, 120);

    assert_eq!(find_caption(&planned, caps[0].0).start_frame, 10);
    assert_eq!(find_caption(&planned, caps[0].0).end_frame, 20);
    let ends = find_caption(&planned, caps[1].0);
    assert_eq!((ends.start_frame, ends.end_frame), (50, 60));
    let starts = find_caption(&planned, caps[2].0);
    assert_eq!((starts.start_frame, starts.end_frame), (72, 82));
    assert_eq!(starts.text, "starts-at-seam");
    let crosses = find_caption(&planned, caps[3].0);
    assert_eq!((crosses.start_frame, crosses.end_frame), (50, 82));
    assert_eq!(crosses.text, "crosses-seam");
    let after = find_caption(&planned, caps[4].0);
    assert_eq!((after.start_frame, after.end_frame), (82, 92));

    let cross_ov = find_overlay(&planned, ov_cross);
    assert_eq!((cross_ov.start_frame, cross_ov.end_frame), (50, 82));
    assert_eq!(
        cross_ov.source,
        OverlaySource::Asset { id: asset_id, in_frame: 5 },
        "overlay content before insertion is not trimmed"
    );
    assert_eq!(cross_ov.speed, 1.0);
    assert_eq!(cross_ov.mode, OverlayMode::Pip);
    let after_ov = find_overlay(&planned, ov_after);
    assert_eq!((after_ov.start_frame, after_ov.end_frame), (82, 92));
    assert_eq!(after_ov.source, OverlaySource::Asset { id: asset_id, in_frame: 20 });

    // Insertion real duration = 12 frames = 480 ms at 25 fps.
    assert_eq!(role_name(&planned.mix.cues[0]), "music");
    assert_eq!(planned.mix.cues[0].at_ms, 1000, "anchor before seam unchanged");
    assert_eq!(planned.mix.cues[1].at_ms, 2880, "anchor at seam moves after restored segment");
    assert_eq!(planned.mix.cues[1].in_ms, 11);
    assert_eq!(planned.mix.cues[2].at_ms, 3280, "anchor after seam shifts by +480ms");
    assert_eq!(planned.mix.cues[2].in_ms, 22);
    assert_eq!(role_name(&planned.mix.cues[3]), "ambience");
    assert_eq!(planned.mix.cues[3].at_ms, 2000, "anchor before seam unchanged");
    assert_eq!(role_name(&planned.mix.cues[4]), "effect");
    assert_eq!(planned.mix.cues[4].at_ms, 3280, "effect follows source mapping");
    assert_eq!(planned.mix.cues[4].duration_ms, 1000);
    assert_eq!(planned.mix.source_gain_db, -1.0);
    assert!(planned.mix.duck_music);
}

#[test]
fn insertion_projection_at_ntsc_preserves_ms_remainder_and_seam_boundaries() {
    let asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let cap_early = Uuid::new_v4();
    let cap_ends = Uuid::new_v4();
    let cap_starts = Uuid::new_v4();
    let cap_cross = Uuid::new_v4();
    let ov_cross = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        ntsc(),
        vec![
            clip(c1, asset_id, 0, 0, 60),
            clip(c2, asset_id, 60, 72, 120),
        ],
        108,
        Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                cue(sound_id, "music", 2002, 0, 1000, -12.0),
                cue(sound_id, "music", 2500, 0, 1000, -12.0),
                cue(sound_id, "effect", 2500, 0, 1000, -6.0),
            ],
        },
        vec![overlay(ov_cross, asset_id, 50, 66, 7)],
        vec![
            caption(cap_early, 10, 20, "early"),
            caption(cap_ends, 50, 60, "ends"),
            caption(cap_starts, 60, 66, "starts"),
            caption(cap_cross, 50, 66, "cross"),
        ],
    );
    let current = rev.id;
    let project = project_with(
        ntsc(),
        vec![asset(asset_id, 300)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );
    // 30-frame insertion at parent frame 60: result total 138 frames.
    let planned = plan_ok(&project, edit_from_json(insert_edit_json(asset_id.to_string(), 60, 90, 60)));
    assert_eq!(planned.frames, 138);

    assert_eq!(
        (find_caption(&planned, cap_early).start_frame, find_caption(&planned, cap_early).end_frame),
        (10, 20)
    );
    assert_eq!(
        (find_caption(&planned, cap_ends).start_frame, find_caption(&planned, cap_ends).end_frame),
        (50, 60)
    );
    assert_eq!(
        (find_caption(&planned, cap_starts).start_frame, find_caption(&planned, cap_starts).end_frame),
        (90, 96)
    );
    assert_eq!(
        (find_caption(&planned, cap_cross).start_frame, find_caption(&planned, cap_cross).end_frame),
        (50, 96)
    );
    let ov = find_overlay(&planned, ov_cross);
    assert_eq!((ov.start_frame, ov.end_frame), (50, 96));
    assert_eq!(ov.source, OverlaySource::Asset { id: asset_id, in_frame: 7 });

    // Frame 60 at 30000/1001 has rounded ms boundary 2002; mapping after 30
    // inserted frames lands at frame 90 (3003ms) preserving the 0ms remainder.
    assert_eq!(planned.mix.cues[0].at_ms, 3003);
    // 2500ms falls in frame 74 (2469ms, remainder 31ms). After +30 frames the
    // base rounded boundary is 3470ms; remainder yields 3501ms (inside frame 104).
    assert_eq!(planned.mix.cues[1].at_ms, 3501);
    assert_eq!(role_name(&planned.mix.cues[2]), "effect");
    assert_eq!(planned.mix.cues[2].at_ms, 3501);
}

// ---------------------------------------------------------------------------
// T29 compiled plan -> Project Edit -> Project::plan end-to-end
// ---------------------------------------------------------------------------

fn word_json(id: &str, source_start: i64, source_end: i64, timeline_start: i64, timeline_end: i64) -> Value {
    json!({
        "id": id,
        "source_start_frame": source_start,
        "source_end_frame": source_end,
        "timeline_start_frame": timeline_start,
        "timeline_end_frame": timeline_end,
    })
}

fn speech_request(expected_revision: &str, request_id: &str, snapshot_id: &str, edits: Value) -> Value {
    json!({
        "schema": SPEECH_EDIT_SCHEMA_V1,
        "project_id": "p1",
        "expected_revision": expected_revision,
        "index_snapshot": snapshot_id,
        "request_id": request_id,
        "edits": edits,
    })
}

fn compile_ok(request: &Value, snapshot: &SpeechSnapshot, timing: &SpeechTimingSnapshot) -> CompiledSpeechPlan {
    let parsed = parse_speech_request_value(request).expect("valid speech request");
    compile_speech_request(&parsed, &SpeechCompileInput::new(snapshot, timing)).expect("compile ok")
}

#[test]
fn remove_and_multiple_restores_execute_as_one_project_plan_with_consistent_projection() {
    let asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let c3 = Uuid::new_v4();
    let cap_before = Uuid::new_v4();
    let cap_c2 = Uuid::new_v4();
    let cap_c3 = Uuid::new_v4();
    let ov_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c1, asset_id, 0, 0, 20),
            clip(c2, asset_id, 20, 30, 50),
            clip(c3, asset_id, 40, 60, 80),
        ],
        60,
        Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                cue(sound_id, "music", 0, 0, 500, -12.0),
                cue(sound_id, "music", 2000, 0, 1000, -12.0),
                cue(sound_id, "effect", 2000, 0, 1000, -6.0),
            ],
        },
        vec![overlay(ov_id, asset_id, 50, 58, 10)],
        vec![
            caption(cap_before, 0, 4, "before"),
            caption(cap_c2, 22, 30, "c2"),
            caption(cap_c3, 50, 58, "c3"),
        ],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 200)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );

    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxMulti",
        "project_id": "p1",
        "revision_id": "v1",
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
    .expect("valid snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxMulti",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1", "source_id": "assetA",
                "source_in_frame": 0, "source_out_frame": 20,
                "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 20,
                "sentences": [{"id": "s1", "words": [word_json("w1", 5, 10, 5, 10)]}]
            },
            {
                "id": "c2", "source_id": "assetA",
                "source_in_frame": 30, "source_out_frame": 50,
                "speed": 1.0, "timeline_start_frame": 20, "timeline_end_frame": 40,
                "sentences": []
            },
            {
                "id": "c3", "source_id": "assetA",
                "source_in_frame": 60, "source_out_frame": 80,
                "speed": 1.0, "timeline_start_frame": 40, "timeline_end_frame": 60,
                "sentences": []
            }
        ],
        "joins": [
            {"id": "j1", "timeline_frame": 20, "left_source_frame": 20,
             "right_source_frame": 30, "recoverable_source_start_frame": 20,
             "recoverable_source_end_frame": 30, "restore_speed": 1.0},
            {"id": "j2", "timeline_frame": 40, "left_source_frame": 50,
             "right_source_frame": 60, "recoverable_source_start_frame": 50,
             "recoverable_source_end_frame": 60, "restore_speed": 1.0}
        ],
        "shots": []
    }))
    .expect("valid timing");
    let request = speech_request(
        "v1",
        "multi-join-remove",
        "idxMulti",
        json!([
            {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
            {"op": "restore_pause", "join": "j1", "amount": "one_breath"},
            {"op": "restore_pause", "join": "j2", "amount": "one_breath"}
        ]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.parent_total_frames, 60);
    assert_eq!(plan.result_total_frames, 75);
    assert_eq!(plan.join_records.len(), 2);

    let mut assets = HashMap::new();
    assets.insert("assetA".to_owned(), asset_id);
    let edit = plan.to_project_edit_with_assets(&assets).expect("mapped edit");
    assert_eq!(edit.expected_revision.as_deref(), Some("v1"));
    assert_eq!(edit.operations.len(), 3);
    match &edit.operations[0] {
        project::Operation::RemoveRanges { ranges } => {
            assert_eq!(ranges.len(), 1);
            assert_eq!((ranges[0].start_frame, ranges[0].end_frame), (5, 10));
        }
        _ => panic!("remove ranges must run first"),
    }
    assert_eq!(
        insert_fields(&edit),
        vec![
            (asset_id.to_string(), 20, 30, 15, 1.0),
            (asset_id.to_string(), 50, 60, 45, 1.0),
        ]
    );

    let planned = plan_ok(&project, edit);
    assert_eq!(planned.frames, 75);
    let clips: Vec<(i64, i64, i64)> = planned
        .clips
        .iter()
        .map(|c| (c.start_frame, c.in_frame, c.out_frame))
        .collect();
    assert_eq!(
        clips,
        vec![
            (0, 0, 5),    // c1 left surviving piece
            (5, 10, 20),  // c1 right surviving piece
            (15, 20, 30), // restored j1
            (25, 30, 50), // c2 shifted, source unchanged
            (45, 50, 60), // restored j2
            (55, 60, 80), // c3 shifted, source unchanged
        ]
    );
    // Existing c2/c3 keep identity and source range (not re-cut).
    let new_c2 = planned.clips.iter().find(|c| c.id == c2).expect("c2");
    let new_c3 = planned.clips.iter().find(|c| c.id == c3).expect("c3");
    assert_eq!((new_c2.in_frame, new_c2.out_frame), (30, 50));
    assert_eq!((new_c3.in_frame, new_c3.out_frame), (60, 80));
    let inserted: Vec<&Clip> = planned
        .clips
        .iter()
        .filter(|c| c.id != c1 && c.id != c2 && c.id != c3)
        .collect();
    assert_eq!(inserted.len(), 3, "c1 split right piece plus two restores");
    assert_eq!(inserted.iter().map(|c| c.id).collect::<std::collections::HashSet<_>>().len(), 3);

    // Captions, overlay and audio anchors match the T29 pure projection.
    for (id, old_start, old_end) in [
        (cap_before, 0, 4),
        (cap_c2, 22, 30),
        (cap_c3, 50, 58),
    ] {
        let old_range = SpeechFrameRange::new(old_start, old_end);
        let expected = plan.timeline_projection.project_range(old_range).expect("survives");
        let actual = find_caption(&planned, id);
        assert_eq!(
            (actual.start_frame, actual.end_frame),
            (expected.start_frame, expected.end_frame),
            "caption range {old_range:?}"
        );
    }
    let ov_expected = plan.timeline_projection.project_range(SpeechFrameRange::new(50, 58)).expect("overlay survives");
    let actual_ov = find_overlay(&planned, ov_id);
    assert_eq!(
        (actual_ov.start_frame, actual_ov.end_frame),
        (ov_expected.start_frame, ov_expected.end_frame)
    );
    assert_eq!(actual_ov.source, OverlaySource::Asset { id: asset_id, in_frame: 10 });
    for i in [0usize, 1, 2] {
        let old_ms = [0u32, 2000, 2000][i];
        let expected = plan.timeline_projection.project_ms(rate25(), old_ms).expect("anchor maps");
        assert_eq!(planned.mix.cues[i].at_ms, expected, "cue {i}");
    }
    assert_eq!(planned.mix.cues[0].at_ms, 0);
    assert_eq!(planned.mix.cues[1].at_ms, 2600);
    assert_eq!(planned.mix.cues[2].at_ms, 2600);
}

#[test]
fn remove_words_only_targets_c4_occurrence_and_keeps_c9_source_and_timeline_projection() {
    let asset_id = Uuid::new_v4();
    let c4 = Uuid::new_v4();
    let c9 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c4, asset_id, 0, 100, 260),
            clip(c9, asset_id, 160, 100, 260),
        ],
        320,
        Mix::default(),
        Vec::new(),
        vec![caption(cap_id, 180, 200, "c9 caption")],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 320)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let s12_ids: Vec<String> = (31..=39).map(|i| format!("w{i}")).collect();
    let s51_ids: Vec<String> = (101..=109).map(|i| format!("w{i}")).collect();
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idx8",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [
            {"id": "c4", "sentences": [
                {"id": "s12", "words": s12_ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()},
                {"id": "s13", "words": [{"id": "w40"}, {"id": "w41"}]}
            ]},
            {"id": "c9", "sentences": [
                {"id": "s51", "words": s51_ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()}
            ]}
        ],
        "joins": [],
        "shots": []
    }))
    .expect("snapshot");
    let s12_words: Vec<Value> = (0..9)
        .map(|i| word_json(&format!("w{}", 31 + i), 120 + 5 * i, 125 + 5 * i, 20 + 5 * i, 25 + 5 * i))
        .collect();
    let s51_words: Vec<Value> = (0..9)
        .map(|i| word_json(&format!("w{}", 101 + i), 120 + 5 * i, 125 + 5 * i, 180 + 5 * i, 185 + 5 * i))
        .collect();
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idx8",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c4", "source_id": "assetA",
                "source_in_frame": 100, "source_out_frame": 260,
                "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 160,
                "sentences": [
                    {"id": "s12", "words": s12_words},
                    {"id": "s13", "words": [
                        word_json("w40", 200, 205, 100, 105),
                        word_json("w41", 205, 210, 105, 110)
                    ]}
                ]
            },
            {
                "id": "c9", "source_id": "assetA",
                "source_in_frame": 100, "source_out_frame": 260,
                "speed": 1.0, "timeline_start_frame": 160, "timeline_end_frame": 320,
                "sentences": [{"id": "s51", "words": s51_words}]
            }
        ],
        "joins": [],
        "shots": []
    }))
    .expect("timing");
    let request = speech_request(
        "v1",
        "c4-only",
        "idx8",
        json!([{"op": "remove_words", "clip": "c4", "first": "w33", "last_inclusive": "w38"}]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.removed_timeline_ranges, vec![SpeechFrameRange::new(30, 60)]);
    let edit = plan.to_project_edit().expect("no restore uses legacy conversion");
    assert_eq!(edit.operations.len(), 1);
    let mut assets = HashMap::new();
    assets.insert("assetA".to_owned(), asset_id);
    let mapped_edit = plan.to_project_edit_with_assets(&assets).expect("mapped conversion");
    assert_eq!(insert_fields(&mapped_edit), Vec::new());

    let planned = plan_ok(&project, edit);
    assert_eq!(planned.frames, 290);
    assert_eq!(planned.clips.len(), 3);
    assert_eq!(
        planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![(0, 100, 130), (30, 160, 260), (130, 100, 260)]
    );
    assert_eq!(planned.clips[0].id, c4, "first surviving c4 piece keeps id");
    assert_eq!(planned.clips[2].id, c9, "other occurrence keeps identity");
    assert_eq!(
        (planned.clips[2].in_frame, planned.clips[2].out_frame),
        (100, 260),
        "c9 source range untouched"
    );
    assert_eq!((planned.clips[2].start_frame, planned.clips[2].end_frame()), (130, 290));
    let expected_cap = plan.timeline_projection.project_range(SpeechFrameRange::new(180, 200)).unwrap();
    let actual_cap = find_caption(&planned, cap_id);
    assert_eq!((actual_cap.start_frame, actual_cap.end_frame), (expected_cap.start_frame, expected_cap.end_frame));
    assert_eq!((actual_cap.start_frame, actual_cap.end_frame), (150, 170));
}

// ---------------------------------------------------------------------------
// T29 restore mapping errors / idempotency / cover mapping
// ---------------------------------------------------------------------------

fn restore_plan_fixture() -> (Project, Uuid, Uuid, CompiledSpeechPlan, Value) {
    let asset_id = Uuid::new_v4();
    let shot_asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c1, asset_id, 0, 0, 60),
            clip(c2, asset_id, 60, 72, 120),
        ],
        108,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300), asset(shot_asset_id, 100)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": [{"id": "s21", "words": [{"id": "w21"}]}]}
        ],
        "joins": [
            {"id": "j2", "left_source": "assetA", "right_source": "assetA",
             "breath_available": true, "state": "available"}
        ],
        "shots": [{"id": "shot7"}]
    }))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1", "source_id": "assetA",
                "source_in_frame": 0, "source_out_frame": 60,
                "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 60,
                "sentences": []
            },
            {
                "id": "c2", "source_id": "assetA",
                "source_in_frame": 72, "source_out_frame": 120,
                "speed": 1.0, "timeline_start_frame": 60, "timeline_end_frame": 108,
                "sentences": [{"id": "s21", "words": [word_json("w21", 72, 92, 60, 80)]}]
            }
        ],
        "joins": [
            {"id": "j2", "timeline_frame": 60, "left_source_frame": 60,
             "right_source_frame": 72, "recoverable_source_start_frame": 60,
             "recoverable_source_end_frame": 72, "restore_speed": 1.0}
        ],
        "shots": [
            {"id": "shot7", "asset_id": "assetShot", "source_in_frame": 0,
             "source_out_frame": 100, "speed": 1.0, "track": 1}
        ]
    }))
    .expect("timing");
    let request = speech_request(
        "v1",
        "restore-cover-1",
        "idxR",
        json!([
            {"op": "restore_pause", "join": "j2", "amount": "one_breath"},
            {"op": "cover_speech", "clip": "c2", "sentence": "s21", "shot": "shot7"}
        ]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    (project, asset_id, shot_asset_id, plan, request)
}

#[test]
fn compiled_restore_maps_to_project_edit_with_explicit_assets_and_idempotent_replay() {
    let (project, asset_id, shot_asset_id, plan, request) = restore_plan_fixture();
    assert_eq!(plan.join_records[0].restored_source_range, SpeechFrameRange::new(60, 72));
    assert_eq!(plan.join_records[0].timeline_insert_frame, 60);

    let mut assets = HashMap::new();
    assets.insert("assetA".to_owned(), asset_id);
    assets.insert("assetShot".to_owned(), shot_asset_id);
    let edit = plan.to_project_edit_with_assets(&assets).expect("mapped edit");
    assert_eq!(edit.expected_revision.as_deref(), Some("v1"));
    assert_eq!(edit.operations.len(), 1);
    assert_eq!(
        insert_fields(&edit),
        vec![(asset_id.to_string(), 60, 72, 60, 1.0)]
    );
    assert_eq!(
        overlay_fields(&edit),
        vec![(shot_asset_id.to_string(), 72, 92, 0.0)]
    );

    let planned = plan_ok(&project, edit);
    assert_eq!(planned.frames, 120);
    assert_eq!(planned.clips.len(), 3);
    assert_eq!(
        planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![(0, 0, 60), (60, 60, 72), (72, 72, 120)]
    );
    assert_eq!(planned.overlays.len(), 1);
    assert_eq!(
        planned.overlays[0].source,
        OverlaySource::Asset { id: shot_asset_id, in_frame: 0 }
    );
    assert_eq!((planned.overlays[0].start_frame, planned.overlays[0].end_frame), (72, 92));

    // Same request through the in-memory ledger replays the same plan; mapping
    // twice yields identical operation geometry (no random IDs inside Edit).
    let (project2, _, _, _, _) = restore_plan_fixture();
    let rev_id = project2.current().unwrap().id.to_string();
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": rev_id,
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": [{"id": "s21", "words": [{"id": "w21"}]}]}
        ],
        "joins": [
            {"id": "j2", "left_source": "assetA", "right_source": "assetA",
             "breath_available": true, "state": "available"}
        ],
        "shots": [{"id": "shot7"}]
    }))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": rev_id,
        "current_revision_id": rev_id,
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1", "source_id": "assetA",
                "source_in_frame": 0, "source_out_frame": 60,
                "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 60,
                "sentences": []
            },
            {
                "id": "c2", "source_id": "assetA",
                "source_in_frame": 72, "source_out_frame": 120,
                "speed": 1.0, "timeline_start_frame": 60, "timeline_end_frame": 108,
                "sentences": [{"id": "s21", "words": [word_json("w21", 72, 92, 60, 80)]}]
            }
        ],
        "joins": [
            {"id": "j2", "timeline_frame": 60, "left_source_frame": 60,
             "right_source_frame": 72, "recoverable_source_start_frame": 60,
             "recoverable_source_end_frame": 72, "restore_speed": 1.0}
        ],
        "shots": [
            {"id": "shot7", "asset_id": "assetShot", "source_in_frame": 0,
             "source_out_frame": 100, "speed": 1.0, "track": 1}
        ]
    }))
    .expect("timing");
    let mut request2 = request.clone();
    request2["expected_revision"] = json!(rev_id);
    let parsed = parse_speech_request_value(&request2).expect("parsed");
    let mut ledger = SpeechCompileLedger::new();
    let first = ledger
        .compile_and_record(&parsed, &SpeechCompileInput::new(&snapshot, &timing))
        .expect("first compile");
    let replay = ledger
        .compile_and_record(&parsed, &SpeechCompileInput::new(&snapshot, &timing))
        .expect("replay");
    assert!(!first.replayed);
    assert!(replay.replayed);
    assert_eq!(first.plan, replay.plan);
    assert_eq!(ledger.submission_count(), 1);

    let mut assets2 = HashMap::new();
    assets2.insert("assetA".to_owned(), asset_id);
    assets2.insert("assetShot".to_owned(), shot_asset_id);
    let edit_a = replay.plan.to_project_edit_with_assets(&assets2).expect("edit a");
    let edit_b = replay.plan.to_project_edit_with_assets(&assets2).expect("edit b");
    assert_eq!(insert_fields(&edit_a), insert_fields(&edit_b));
    assert_eq!(overlay_fields(&edit_a), overlay_fields(&edit_b));
}

#[test]
fn compiled_restore_fractional_speed_preserves_speed_and_real_projected_duration() {
    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let cap_after = Uuid::new_v4();
    let cap_cross = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c1, asset_id, 0, 0, 30),
            clip(c2, asset_id, 30, 41, 71),
        ],
        60,
        Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![cue(Uuid::new_v4(), "music", 1200, 0, 500, -12.0)],
        },
        Vec::new(),
        vec![
            caption(cap_after, 30, 40, "seam"),
            caption(cap_cross, 25, 35, "cross"),
        ],
    );
    let sound_id = rev.mix.cues[0].sound_id;
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 200)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSpeed",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [{"id": "c1", "sentences": []}, {"id": "c2", "sentences": []}],
        "joins": [
            {"id": "j2", "left_source": "assetA", "right_source": "assetA",
             "breath_available": true, "state": "available"}
        ],
        "shots": []
    }))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxSpeed",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1", "source_id": "assetA",
                "source_in_frame": 0, "source_out_frame": 30,
                "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 30,
                "sentences": []
            },
            {
                "id": "c2", "source_id": "assetA",
                "source_in_frame": 41, "source_out_frame": 71,
                "speed": 1.0, "timeline_start_frame": 30, "timeline_end_frame": 60,
                "sentences": []
            }
        ],
        "joins": [
            {"id": "j2", "timeline_frame": 30, "left_source_frame": 30,
             "right_source_frame": 41, "recoverable_source_start_frame": 30,
             "recoverable_source_end_frame": 41, "restore_speed": 1.1}
        ],
        "shots": []
    }))
    .expect("timing");
    let request = speech_request(
        "v1",
        "restore-speed-1.1",
        "idxSpeed",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let plan = compile_ok(&request, &snapshot, &timing);
    assert_eq!(plan.join_records[0].restored_source_range, SpeechFrameRange::new(30, 41));
    assert_eq!(plan.join_records[0].restored_timeline_range, SpeechFrameRange::new(30, 40));

    let mut assets = HashMap::new();
    assets.insert("assetA".to_owned(), asset_id);
    let edit = plan.to_project_edit_with_assets(&assets).expect("mapped edit");
    assert_eq!(insert_fields(&edit), vec![(asset_id.to_string(), 30, 41, 30, 1.1)]);
    let planned = plan_ok(&project, edit);
    assert_eq!(planned.frames, 70);
    let inserted = &planned.clips[1];
    assert_eq!(inserted.speed, 1.1);
    assert_eq!((inserted.in_frame, inserted.out_frame), (30, 41));
    assert_eq!(inserted.start_frame, 30);
    assert_eq!(inserted.duration(), 10);
    let shifted_c2 = planned.clips.iter().find(|c| c.id == c2).expect("c2");
    assert_eq!((shifted_c2.in_frame, shifted_c2.out_frame), (41, 71));
    assert_eq!(shifted_c2.start_frame, 40);
    assert_eq!(
        (find_caption(&planned, cap_after).start_frame, find_caption(&planned, cap_after).end_frame),
        (40, 50)
    );
    assert_eq!(
        (find_caption(&planned, cap_cross).start_frame, find_caption(&planned, cap_cross).end_frame),
        (25, 45)
    );
    // 10 timeline frames at 25 fps = 400ms shift; frame 30 boundary 1200ms -> 1600ms.
    assert_eq!(planned.mix.cues[0].at_ms, 1600);
}

#[test]
fn compiled_restore_mapping_errors_locked_regions_and_asset_existence() {
    let (project, asset_id, _shot_asset_id, plan, _request) = restore_plan_fixture();

    // No mapping keeps the legacy explicit unsupported_compile contract.
    let error = plan.to_project_edit().err().expect("no-map restore must reject");
    assert_eq!(error.code, SpeechEditErrorCode::UnsupportedCompile);
    assert_eq!(error.path, "join_records");
    assert_eq!(error.context["join_records"], 1);

    let empty = HashMap::new();
    let error = plan
        .to_project_edit_with_assets(&empty)
        .err().expect("missing mapping must reject");
    assert_eq!(error.code, SpeechEditErrorCode::UnsupportedCompile);
    assert_eq!(error.path, "join_records[0].left_source");
    assert_eq!(error.context["reason"], "unresolved_source_asset");
    assert_eq!(error.context["source_id"], "assetA");
    assert_eq!(error.context["join"], "j2");

    // Mapped UUID that is not actually in the project fails at Project::plan,
    // proving real asset existence is validated by the project layer.
    let mut assets = HashMap::new();
    assets.insert("assetA".to_owned(), Uuid::new_v4());
    assets.insert("assetShot".to_owned(), Uuid::new_v4());
    let edit = plan.to_project_edit_with_assets(&assets).expect("mapping converts");
    let turn = Turn::new("missing asset".into(), None, None);
    let error = project::plan(&project, &turn, edit).err().expect("project must reject missing asset");
    assert!(error.to_string().contains("找不到该素材"), "unexpected error: {error:#}");

    // Wrong map for a join whose right source differs from left source is rejected.
    let mut mismatched = plan.clone();
    mismatched.join_records[0].right_source = "assetB".into();
    let mut good = HashMap::new();
    good.insert("assetA".to_owned(), asset_id);
    let error = mismatched
        .to_project_edit_with_assets(&good)
        .err().expect("mismatched join source must reject");
    assert_eq!(error.code, SpeechEditErrorCode::JoinSourceMismatch);
    assert_eq!(error.path, "join_records[0].right_source");

    // T29-A lock/protection enforcement remains at the snapshot layer; Project's
    // clip/overlay/caption model has no lock field yet, so it is a recorded gap.
    let locked_join: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [
            {"id": "c1", "sentences": []},
            {"id": "c2", "sentences": [{"id": "s21", "words": [{"id": "w21"}]}]}
        ],
        "joins": [
            {"id": "j2", "left_source": "assetA", "right_source": "assetA",
             "breath_available": true, "state": "available", "locked": true}
        ],
        "shots": [{"id": "shot7"}]
    }))
    .expect("locked snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxR",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [
            {
                "id": "c1", "source_id": "assetA",
                "source_in_frame": 0, "source_out_frame": 60,
                "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 60,
                "sentences": []
            },
            {
                "id": "c2", "source_id": "assetA",
                "source_in_frame": 72, "source_out_frame": 120,
                "speed": 1.0, "timeline_start_frame": 60, "timeline_end_frame": 108,
                "sentences": [{"id": "s21", "words": [word_json("w21", 72, 92, 60, 80)]}]
            }
        ],
        "joins": [
            {"id": "j2", "timeline_frame": 60, "left_source_frame": 60,
             "right_source_frame": 72, "recoverable_source_start_frame": 60,
             "recoverable_source_end_frame": 72, "restore_speed": 1.0}
        ],
        "shots": []
    }))
    .expect("timing");
    let request = speech_request(
        "v1",
        "locked-join",
        "idxR",
        json!([{"op": "restore_pause", "join": "j2", "amount": "one_breath"}]),
    );
    let parsed = parse_speech_request_value(&request).expect("parsed");
    let mut ledger = SpeechCompileLedger::new();
    let error = ledger
        .compile_and_record(&parsed, &SpeechCompileInput::new(&locked_join, &timing))
        .expect_err("locked join must reject");
    assert_eq!(error.code, SpeechEditErrorCode::LockedRegion);
    assert_eq!(error.path, "$.edits[0].join");
    assert_eq!(error.context["reason"], "locked");
    assert_eq!(ledger.submission_count(), 0);

    // Restore amount is exposed in join record for callers/reporting.
    assert_eq!(plan.join_records[0].amount, RestorePauseAmount::OneBreath);
    let _ = compile_speech_request_value;
}


// ---------------------------------------------------------------------------
// P1: mixed speed / trim / NTSC music/ambience/effect projection
// ---------------------------------------------------------------------------

#[test]
fn insert_with_respeed_projects_captions_and_audio_anchors_by_span_ratio() {
    for (speed, new_duration, expected_ms) in [
        (2.0f32, 50i64, 800u32),
        (1.25, 80, 1280),
        (0.5, 200, 3200),
    ] {
        let asset_id = Uuid::new_v4();
        let sound_id = Uuid::new_v4();
        let c1 = Uuid::new_v4();
        let c2 = Uuid::new_v4();
        let cap_id = Uuid::new_v4();
        let rev = revision(
            1,
            None,
            rate25(),
            vec![
                clip(c1, asset_id, 0, 0, 100),
                clip(c2, asset_id, 100, 100, 150),
            ],
            150,
            Mix {
                source_gain_db: 0.0,
                duck_music: false,
                cues: vec![
                    cue(sound_id, "music", 1600, 0, 1000, -12.0),
                    cue(sound_id, "ambience", 1600, 1, 1000, -20.0),
                    cue(sound_id, "effect", 1600, 2, 1000, -6.0),
                ],
            },
            Vec::new(),
            vec![caption(cap_id, 30, 50, "inside respeeded clip")],
        );
        let current = rev.id;
        let project = project_with(
            rate25(),
            vec![asset(asset_id, 300)],
            vec![sound(sound_id)],
            vec![rev],
            Some(current),
        );
        let edit = edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "set_clip", "clip_id": c1.to_string(), "speed": speed},
                {"op": "insert_source", "asset_id": "a1", "in_frame": 200,
                 "out_frame": 212, "timeline_frame": new_duration}
            ]
        }));
        let planned = plan_ok(&project, edit);
        assert_eq!(planned.frames, new_duration + 12 + 50, "speed={speed}");
        let cap = find_caption(&planned, cap_id);
        assert_eq!(
            (cap.start_frame, cap.end_frame),
            (
                ((30.0 * new_duration as f64) / 100.0).round() as i64,
                ((50.0 * new_duration as f64) / 100.0).round() as i64
            ),
            "speed={speed}"
        );
        let roles: Vec<String> = planned.mix.cues.iter().map(role_name).collect();
        assert_eq!(roles, ["music", "ambience", "effect"], "speed={speed}");
        let positions: Vec<u32> = planned.mix.cues.iter().map(|cue| cue.at_ms).collect();
        assert_eq!(
            positions,
            vec![expected_ms, expected_ms, expected_ms],
            "speed={speed}: music/ambience use span ratio; effect source mapping agrees here"
        );
        assert_eq!(planned.mix.cues[1].in_ms, 1);
        assert_eq!(planned.mix.cues[2].in_ms, 2);
    }
}

#[test]
fn insert_with_fractional_trim_keeps_anchors_inside_surviving_span() {
    let asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let mut first = clip(c1, asset_id, 0, 0, 100);
    first.speed = 1.5;
    let mut second = clip(c2, asset_id, 67, 67, 100);
    second.speed = 1.5;
    let rev = revision(
        1,
        None,
        rate25(),
        vec![first, second],
        89,
        Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                cue(sound_id, "music", 2640, 0, 1000, -12.0),
                cue(sound_id, "ambience", 2640, 1, 1000, -20.0),
                cue(sound_id, "effect", 2640, 2, 1000, -6.0),
            ],
        },
        Vec::new(),
        vec![caption(cap_id, 66, 67, "last surviving c1 frame")],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );
    let planned = plan_ok(
        &project,
        edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "trim_start", "clip_id": c1.to_string(), "frames": 20},
                {"op": "insert_source", "asset_id": "a1", "in_frame": 200,
                 "out_frame": 212, "timeline_frame": 53}
            ]
        })),
    );
    assert_eq!(
        planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![(0, 20, 100), (53, 200, 212), (65, 67, 100)]
    );
    assert_eq!(planned.clips[0].duration(), 53);
    let cap = find_caption(&planned, cap_id);
    assert_eq!((cap.start_frame, cap.end_frame), (52, 53));
    assert_eq!(role_name(&planned.mix.cues[0]), "music");
    assert_eq!(role_name(&planned.mix.cues[1]), "ambience");
    assert_eq!(planned.mix.cues[0].at_ms, 2080, "ratio maps frame 66 -> frame 52");
    assert_eq!(planned.mix.cues[1].at_ms, 2080);
    // Effect keeps the existing source-mapping contract; with non-integral 1.5x
    // rounding it maps source frame 99 to timeline frame 53 (2120ms). This was
    // already the no-insertion behavior and is not changed by this fix.
    assert_eq!(role_name(&planned.mix.cues[2]), "effect");
    assert_eq!(planned.mix.cues[2].at_ms, 2120);
}

#[test]
fn insert_with_respeed_at_ntsc_preserves_remainder_across_unequal_span() {
    let asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        ntsc(),
        vec![
            clip(c1, asset_id, 0, 0, 100),
            clip(c2, asset_id, 100, 100, 150),
        ],
        150,
        Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                cue(sound_id, "music", 2680, 0, 1000, -12.0),
                cue(sound_id, "ambience", 2680, 1, 1000, -20.0),
                cue(sound_id, "effect", 2680, 2, 1000, -6.0),
            ],
        },
        Vec::new(),
        vec![caption(cap_id, 80, 90, "respeeded NTSC")],
    );
    let current = rev.id;
    let project = project_with(
        ntsc(),
        vec![asset(asset_id, 300)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );
    let planned = plan_ok(
        &project,
        edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "set_clip", "clip_id": c1.to_string(), "speed": 2.0},
                {"op": "insert_source", "asset_id": "a1", "in_frame": 200,
                 "out_frame": 212, "timeline_frame": 50}
            ]
        })),
    );
    let cap = find_caption(&planned, cap_id);
    assert_eq!((cap.start_frame, cap.end_frame), (40, 45));
    let positions: Vec<u32> = planned.mix.cues.iter().map(|cue| cue.at_ms).collect();
    // 2680ms is parent frame 80 (2669ms boundary + 11ms remainder). At 2x
    // speed it maps to frame 40 (1335ms boundary) + 11ms = 1346ms.
    assert_eq!(positions, vec![1346, 1346, 1346]);
}


// ---------------------------------------------------------------------------
// P2: T29 pure projection and Project plan agree across deletions / insertions
// ---------------------------------------------------------------------------

#[test]
fn t29_projection_and_project_plan_merge_ranges_across_collapsed_deletion() {
    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let ov_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![clip(c1, asset_id, 0, 0, 100)],
        100,
        Mix::default(),
        vec![overlay(ov_id, asset_id, 30, 70, 30)],
        vec![caption(cap_id, 30, 70, "spans deletion")],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxDel",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [{"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}]}]}],
        "joins": [],
        "shots": []
    }))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxDel",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [{
            "id": "c1", "source_id": "assetA",
            "source_in_frame": 0, "source_out_frame": 100,
            "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 100,
            "sentences": [{"id": "s1", "words": [word_json("w1", 40, 60, 40, 60)]}]
        }],
        "joins": [],
        "shots": []
    }))
    .expect("timing");
    let request = speech_request(
        "v1",
        "delete-span",
        "idxDel",
        json!([{"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"}]),
    );
    let compiled = compile_ok(&request, &snapshot, &timing);
    assert_eq!(compiled.removed_timeline_ranges, vec![SpeechFrameRange::new(40, 60)]);
    let parent = SpeechFrameRange::new(30, 70);
    assert_eq!(
        compiled.timeline_projection.project_ranges(parent),
        vec![SpeechFrameRange::new(30, 50)],
        "result-adjacent pieces across a collapsed deletion merge into one interval"
    );
    assert_eq!(
        compiled.timeline_projection.project_range(parent),
        Some(SpeechFrameRange::new(30, 50))
    );
    assert_eq!(compiled.timeline_projection.project_point(50), None);

    let planned = plan_ok(&project, compiled.to_project_edit().expect("remove edit"));
    assert_eq!(planned.frames, 80);
    let cap = find_caption(&planned, cap_id);
    let ov = find_overlay(&planned, ov_id);
    assert_eq!((cap.start_frame, cap.end_frame), (30, 50));
    assert_eq!((ov.start_frame, ov.end_frame), (30, 50));
    assert_eq!(ov.source, OverlaySource::Asset { id: asset_id, in_frame: 30 });
}

#[test]
fn t29_projection_and_project_plan_agree_for_adjacent_and_multiple_deletions() {
    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let ov_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![clip(c1, asset_id, 0, 0, 90)],
        90,
        Mix::default(),
        vec![overlay(ov_id, asset_id, 20, 80, 20)],
        vec![caption(cap_id, 20, 80, "spans multiple deletions")],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxDel2",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [{
            "id": "c1",
            "sentences": [{"id": "s1", "words": [
                {"id": "w1"}, {"id": "w2"}, {"id": "w3"}
            ]}]
        }],
        "joins": [],
        "shots": []
    }))
    .expect("snapshot");
    let timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxDel2",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [{
            "id": "c1", "source_id": "assetA",
            "source_in_frame": 0, "source_out_frame": 90,
            "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 90,
            "sentences": [{"id": "s1", "words": [
                word_json("w1", 30, 40, 30, 40),
                word_json("w2", 40, 50, 40, 50),
                word_json("w3", 60, 70, 60, 70)
            ]}]
        }],
        "joins": [],
        "shots": []
    }))
    .expect("timing");
    for (request_id, edits, expected_removed) in [
        (
            "adjacent-delete",
            json!([
                {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
                {"op": "remove_words", "clip": "c1", "first": "w2", "last_inclusive": "w2"}
            ]),
            vec![SpeechFrameRange::new(30, 50)],
        ),
        (
            "separate-delete",
            json!([
                {"op": "remove_words", "clip": "c1", "first": "w1", "last_inclusive": "w1"},
                {"op": "remove_words", "clip": "c1", "first": "w3", "last_inclusive": "w3"}
            ]),
            vec![SpeechFrameRange::new(30, 40), SpeechFrameRange::new(60, 70)],
        ),
    ] {
        let request = speech_request("v1", request_id, "idxDel2", edits);
        let compiled = compile_ok(&request, &snapshot, &timing);
        assert_eq!(compiled.removed_timeline_ranges, expected_removed, "{request_id}");
        let parent = SpeechFrameRange::new(20, 80);
        assert_eq!(
            compiled.timeline_projection.project_ranges(parent),
            vec![SpeechFrameRange::new(20, 60)],
            "{request_id}"
        );
        assert_eq!(
            compiled.timeline_projection.project_range(parent),
            Some(SpeechFrameRange::new(20, 60)),
            "{request_id}"
        );
        let planned = plan_ok(
            &project,
            compiled.to_project_edit().expect("remove edit"),
        );
        let cap = find_caption(&planned, cap_id);
        let ov = find_overlay(&planned, ov_id);
        assert_eq!(
            (cap.start_frame, cap.end_frame),
            (20, 60),
            "{request_id}: caption"
        );
        assert_eq!(
            (ov.start_frame, ov.end_frame),
            (20, 60),
            "{request_id}: overlay"
        );
        assert_eq!(
            ov.source,
            OverlaySource::Asset { id: asset_id, in_frame: 20 },
            "{request_id}"
        );
    }
}

#[test]
fn deletion_plus_insertion_keeps_consistent_split_pieces_in_t29_and_project() {
    // T29 pure projection with a collapsed deletion followed by a 12-frame
    // insertion at the deletion seam: the parent gap and result gap do not
    // merge; largest-piece tie selection matches Project's last-piece choice.
    let t29 = SpeechTimelineProjection {
        parent_total_frames: 100,
        result_total_frames: 92,
        parent_removed_ranges: vec![SpeechFrameRange::new(40, 60)],
        span_maps: vec![
            SpeechSpanMap {
                parent_range: SpeechFrameRange::new(0, 40),
                result_range: SpeechFrameRange::new(0, 40),
            },
            SpeechSpanMap {
                parent_range: SpeechFrameRange::new(60, 100),
                result_range: SpeechFrameRange::new(52, 92),
            },
        ],
        inserted_segments: Vec::new(),
        clips: Vec::new(),
    };
    let parent = SpeechFrameRange::new(30, 70);
    assert_eq!(
        t29.project_ranges(parent),
        vec![
            SpeechFrameRange::new(30, 40),
            SpeechFrameRange::new(52, 62),
        ]
    );
    assert_eq!(
        t29.project_range(parent),
        Some(SpeechFrameRange::new(52, 62))
    );

    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let ov_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![clip(c1, asset_id, 0, 0, 100)],
        100,
        Mix::default(),
        vec![overlay(ov_id, asset_id, 30, 70, 30)],
        vec![caption(cap_id, 30, 70, "delete plus insert")],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let planned = plan_ok(
        &project,
        edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "remove_range", "start_frame": 40, "end_frame": 60},
                {"op": "insert_source", "asset_id": "a1", "in_frame": 200,
                 "out_frame": 212, "timeline_frame": 40}
            ]
        })),
    );
    assert_eq!(
        planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![(0, 0, 40), (40, 200, 212), (52, 60, 100)]
    );
    assert_eq!(planned.frames, 92);
    let cap = find_caption(&planned, cap_id);
    let ov = find_overlay(&planned, ov_id);
    assert_eq!((cap.start_frame, cap.end_frame), (52, 62));
    assert_eq!((ov.start_frame, ov.end_frame), (52, 62));
    // The right-hand surviving piece trimmed 30 old frames from the overlay front.
    assert_eq!(ov.source, OverlaySource::Asset { id: asset_id, in_frame: 60 });
}

// ---------------------------------------------------------------------------
// P3: cover asset mapping must not silently fall back to Project short aliases
// ---------------------------------------------------------------------------

#[test]
fn cover_asset_mapping_requires_resolution_and_never_falls_back_to_alias() {
    let main_asset = Uuid::new_v4();
    let shot_asset = Uuid::new_v4();
    let other_asset = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![clip(c1, main_asset, 0, 0, 100)],
        100,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(main_asset, 300), asset(shot_asset, 100), asset(other_asset, 100)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let snapshot: SpeechSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxCover",
        "project_id": "p1",
        "revision_id": "v1",
        "clips": [{"id": "c1", "sentences": [{"id": "s1", "words": [{"id": "w1"}]}]}],
        "joins": [],
        "shots": [{"id": "shot1"}]
    }))
    .expect("snapshot");
    let mut timing: SpeechTimingSnapshot = serde_json::from_value(json!({
        "snapshot_id": "idxCover",
        "project_id": "p1",
        "revision_id": "v1",
        "current_revision_id": "v1",
        "rate": {"num": 25, "den": 1},
        "clips": [{
            "id": "c1", "source_id": "assetA",
            "source_in_frame": 0, "source_out_frame": 100,
            "speed": 1.0, "timeline_start_frame": 0, "timeline_end_frame": 100,
            "sentences": [{"id": "s1", "words": [word_json("w1", 10, 30, 10, 30)]}]
        }],
        "joins": [],
        "shots": [{
            "id": "shot1", "asset_id": "a1", "source_in_frame": 0,
            "source_out_frame": 80, "speed": 1.0, "track": 1
        }]
    }))
    .expect("timing");
    let request = speech_request(
        "v1",
        "cover-map",
        "idxCover",
        json!([{"op": "cover_speech", "clip": "c1", "sentence": "s1", "shot": "shot1"}]),
    );
    let compiled = compile_ok(&request, &snapshot, &timing);
    assert_eq!(compiled.covers[0].asset_id, "a1");

    // Legacy to_project_edit intentionally keeps the raw cover ID / Project alias.
    let legacy = compiled.to_project_edit().expect("legacy cover edit");
    assert_eq!(
        overlay_fields(&legacy),
        vec![("a1".to_owned(), 10, 30, 0.0)]
    );
    let legacy_planned = plan_ok(&project, legacy);
    assert_eq!(
        legacy_planned.overlays[0].source,
        OverlaySource::Asset { id: main_asset, in_frame: 0 },
        "legacy API behavior is preserved (Project resolves short alias a1)"
    );

    // New mapped path: missing mapping is a structured error, no alias fallback.
    let empty = HashMap::new();
    let error = compiled
        .to_project_edit_with_assets(&empty)
        .err()
        .expect("missing cover mapping must reject");
    assert_eq!(error.code, SpeechEditErrorCode::UnsupportedCompile);
    assert_eq!(error.path, "covers[0].asset_id");
    assert_eq!(error.context["reason"], "unresolved_source_asset");
    assert_eq!(error.context["source_id"], "a1");
    assert_eq!(error.context["shot"], "shot1");
    assert_eq!(error.context["cover"], 0);

    // Explicit map resolves the logical ID to the shot asset.
    let mapped = HashMap::from([("a1".to_owned(), shot_asset)]);
    let edit = compiled.to_project_edit_with_assets(&mapped).expect("mapped cover");
    assert_eq!(
        overlay_fields(&edit),
        vec![(shot_asset.to_string(), 10, 30, 0.0)]
    );
    let planned = plan_ok(&project, edit);
    assert_eq!(
        planned.overlays[0].source,
        OverlaySource::Asset { id: shot_asset, in_frame: 0 }
    );

    // A source ID that is already a valid UUID string resolves without a map.
    timing.shots[0].asset_id = shot_asset.to_string();
    let compiled_uuid = compile_ok(&request, &snapshot, &timing);
    let edit_uuid = compiled_uuid
        .to_project_edit_with_assets(&empty)
        .expect("UUID string cover ID resolves directly");
    assert_eq!(
        overlay_fields(&edit_uuid),
        vec![(shot_asset.to_string(), 10, 30, 0.0)]
    );
    let planned_uuid = plan_ok(&project, edit_uuid);
    assert_eq!(
        planned_uuid.overlays[0].source,
        OverlaySource::Asset { id: shot_asset, in_frame: 0 }
    );

    // Explicit map entries take precedence even when the key is a UUID string.
    let conflicting = HashMap::from([(shot_asset.to_string(), other_asset)]);
    let edit_conflict = compiled_uuid
        .to_project_edit_with_assets(&conflicting)
        .expect("explicit map wins consistently");
    assert_eq!(
        overlay_fields(&edit_conflict),
        vec![(other_asset.to_string(), 10, 30, 0.0)]
    );
    let planned_conflict = plan_ok(&project, edit_conflict);
    assert_eq!(
        planned_conflict.overlays[0].source,
        OverlaySource::Asset { id: other_asset, in_frame: 0 }
    );

    // Cover + restore: restore mapping present but cover mapping missing still
    // reports the cover error path and does not silently bind any cover alias.
    let (project_r, restore_asset, _shot_asset, plan_r, _) = restore_plan_fixture();
    let restore_only_map = HashMap::from([("assetA".to_owned(), restore_asset)]);
    let error = plan_r
        .to_project_edit_with_assets(&restore_only_map)
        .err()
        .expect("missing cover mapping with restore must reject");
    assert_eq!(error.code, SpeechEditErrorCode::UnsupportedCompile);
    assert_eq!(error.path, "covers[0].asset_id");
    assert_eq!(error.context["reason"], "unresolved_source_asset");
    assert_eq!(error.context["source_id"], "assetShot");
    let _ = project_r;
}

// ---------------------------------------------------------------------------
// P4: legacy Append+Move without InsertSource keeps old projection semantics
// ---------------------------------------------------------------------------

#[test]
fn append_move_without_insert_source_keeps_legacy_projection_but_insert_source_bridges() {
    let asset_id = Uuid::new_v4();
    let sound_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let cap_id = Uuid::new_v4();
    let ov_id = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c1, asset_id, 0, 0, 20),
            clip(c2, asset_id, 20, 20, 40),
        ],
        40,
        Mix {
            source_gain_db: 0.0,
            duck_music: false,
            cues: vec![
                cue(sound_id, "music", 1000, 0, 100, -12.0),
                cue(sound_id, "effect", 1000, 1, 100, -6.0),
            ],
        },
        vec![overlay(ov_id, asset_id, 10, 30, 5)],
        vec![caption(cap_id, 10, 30, "across legacy moved clip")],
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        vec![sound(sound_id)],
        vec![rev],
        Some(current),
    );

    // No InsertSource: Append + Move keeps old caption/overlay largest-piece
    // selection and old music (absolute) / effect (source-mapped) behavior.
    let legacy_planned = plan_ok(
        &project,
        edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "append", "asset_id": "a1", "in_frame": 100, "out_frame": 108},
                {"op": "move", "clip_id": "c3", "after_clip_id": c1.to_string()}
            ]
        })),
    );
    assert_eq!(
        legacy_planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![(0, 0, 20), (20, 100, 108), (28, 20, 40)]
    );
    let cap = find_caption(&legacy_planned, cap_id);
    assert_eq!((cap.start_frame, cap.end_frame), (28, 38));
    let ov = find_overlay(&legacy_planned, ov_id);
    assert_eq!((ov.start_frame, ov.end_frame), (28, 38));
    assert_eq!(
        ov.source,
        OverlaySource::Asset { id: asset_id, in_frame: 15 },
        "legacy front trim behavior preserved without InsertSource"
    );
    assert_eq!(
        legacy_planned
            .mix
            .cues
            .iter()
            .map(|c| (role_name(c), c.at_ms))
            .collect::<Vec<_>>(),
        vec![("music".to_owned(), 1000), ("effect".to_owned(), 1320)]
    );

    // Actual InsertSource enables parent-contiguous bridging and music span
    // projection: captions/overlays extend across the inserted clip, anchors move.
    let inserted_planned = plan_ok(
        &project,
        edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "insert_source", "asset_id": "a1", "in_frame": 100,
                 "out_frame": 112, "timeline_frame": 20}
            ]
        })),
    );
    assert_eq!(
        inserted_planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![(0, 0, 20), (20, 100, 112), (32, 20, 40)]
    );
    let cap = find_caption(&inserted_planned, cap_id);
    assert_eq!((cap.start_frame, cap.end_frame), (10, 42));
    let ov = find_overlay(&inserted_planned, ov_id);
    assert_eq!((ov.start_frame, ov.end_frame), (10, 42));
    assert_eq!(
        ov.source,
        OverlaySource::Asset { id: asset_id, in_frame: 5 },
        "crossing insertion does not trim the overlay source front"
    );
    assert_eq!(
        inserted_planned
            .mix
            .cues
            .iter()
            .map(|c| (role_name(c), c.at_ms))
            .collect::<Vec<_>>(),
        vec![
            ("music".to_owned(), 1480),
            ("effect".to_owned(), 1480)
        ]
    );
}

// ---------------------------------------------------------------------------
// P5: InsertSource timeline_frame is sequential working-timeline coordinates
// ---------------------------------------------------------------------------

#[test]
fn insert_source_timeline_frame_uses_sequential_result_coordinates() {
    let asset_id = Uuid::new_v4();
    let c1 = Uuid::new_v4();
    let c2 = Uuid::new_v4();
    let rev = revision(
        1,
        None,
        rate25(),
        vec![
            clip(c1, asset_id, 0, 0, 30),
            clip(c2, asset_id, 30, 40, 70),
        ],
        60,
        Mix::default(),
        Vec::new(),
        Vec::new(),
    );
    let current = rev.id;
    let project = project_with(
        rate25(),
        vec![asset(asset_id, 300)],
        Vec::new(),
        vec![rev],
        Some(current),
    );
    let planned = plan_ok(
        &project,
        edit_from_json(json!({
            "expected_revision": "v1",
            "operations": [
                {"op": "insert_source", "asset_id": asset_id.to_string(),
                 "in_frame": 100, "out_frame": 112, "timeline_frame": 30},
                {"op": "insert_source", "asset_id": "a1",
                 "in_frame": 200, "out_frame": 205, "timeline_frame": 30},
                {"op": "insert_source", "asset_id": "a1",
                 "in_frame": 210, "out_frame": 215, "timeline_frame": 0}
            ]
        })),
    );
    assert_eq!(
        planned.clips.iter().map(|c| (c.start_frame, c.in_frame, c.out_frame)).collect::<Vec<_>>(),
        vec![
            (0, 210, 215),
            (5, 0, 30),
            (35, 200, 205),
            (40, 100, 112),
            (52, 40, 70),
        ]
    );
    assert_eq!(planned.clips[1].id, c1);
    assert_eq!(planned.clips[4].id, c2);
    assert_eq!(planned.frames, 82);
}
