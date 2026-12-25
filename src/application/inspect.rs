//! Read-only `inspect_project` application operation.
//!
//! The operation receives an explicit [`ProjectContext`] (project snapshot +
//! workspace) instead of reaching for the active Pi turn, session token, or
//! global state. Output formatting is byte-for-byte compatible with the old
//! Pi `inspect_project` tool behavior.

use std::fmt::Write as _;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    audio,
    project::{OverlaySource, Project, Revision},
    store::Workspace,
    time::Rate,
};

use super::ApplicationError;

/// Explicit read-only project context supplied by the caller.
#[derive(Clone, Copy)]
pub struct ProjectContext<'a> {
    pub workspace: &'a Workspace,
    pub project: &'a Project,
}

impl<'a> ProjectContext<'a> {
    pub fn new(workspace: &'a Workspace, project: &'a Project) -> Self {
        Self { workspace, project }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectProjectRequest {
    #[serde(default)]
    pub compact: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InspectProjectContent {
    CompactText(String),
    Json(Value),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InspectProjectResult {
    pub summary: String,
    pub content: InspectProjectContent,
}

pub fn parse_inspect_project_request(arguments: &Value) -> Result<InspectProjectRequest, ApplicationError> {
    serde_json::from_value(arguments.clone())
        .map_err(|_| ApplicationError::new("invalid_arguments", "inspect_project 参数无效"))
}

pub fn inspect_project_value(
    context: ProjectContext<'_>,
    arguments: &Value,
) -> Result<InspectProjectResult, ApplicationError> {
    let request = parse_inspect_project_request(arguments)?;
    Ok(inspect_project(context, &request))
}

/// Execute the read-only inspect operation against the explicitly supplied project snapshot.
///
/// This operation is synchronous and has no cancellation points, no partial writes,
/// and no dependency on an active Pi turn or transport token. Callers may invoke it
/// directly from CLI/MCP/tests without a running session; cancellation is not needed
/// because the snapshot and workspace path checks complete in one synchronous pass.
pub fn inspect_project(context: ProjectContext<'_>, request: &InspectProjectRequest) -> InspectProjectResult {
    let project = context.project;
    let workspace = context.workspace;
    let summary = format!(
        "{} 个素材 · {} 个片段",
        project.assets.len(),
        project.current().map_or(0, |revision| revision.clips.len())
    );
    let content = if request.compact && request.detail.as_deref() != Some("json") {
        InspectProjectContent::CompactText(compact_project_digest(workspace, project))
    } else {
        InspectProjectContent::Json(project_view(workspace, project))
    };
    InspectProjectResult { summary, content }
}

/// Build an ultra-compact plain-text project digest using short IDs (`a1`, `c1`, `ov1`, `cap1`, `s1`, `img1`, `v1`).
pub fn compact_project_digest(workspace: &Workspace, project: &Project) -> String {
    let mut out = String::new();
    let fps_str = project
        .rate
        .map(|r| format!("{:.2} fps ({}/{})", r.native_fps(), r.num, r.den))
        .unwrap_or_else(|| "unset".into());
    let _ = writeln!(
        out,
        "Project \"{}\" | rate: {fps_str} | work_dir: {}",
        project.name,
        workspace.work_dir().display()
    );
    if let Some(ws_dir) = &project.workspace_dir {
        let _ = writeln!(out, "Workspace folder: {}", ws_dir.display());
        if !project.workspace_files.is_empty() {
            let preview: Vec<&str> = project.workspace_files.iter().take(24).map(String::as_str).collect();
            let more = if project.workspace_files.len() > 24 {
                format!(" (+{} more)", project.workspace_files.len() - 24)
            } else {
                String::new()
            };
            let _ = writeln!(out, "Workspace docs: {}{more}", preview.join(", "));
        }
    }

    if project.assets.is_empty() {
        let _ = writeln!(out, "Assets: (none)");
    } else {
        let _ = writeln!(out, "Assets ({}):", project.assets.len());
        let rate = project.rate.unwrap_or(Rate { num: 30, den: 1 });
        for (i, a) in project.assets.iter().enumerate() {
            let secs = a.frames as f64 / rate.native_fps();
            let has_tr = workspace.asset_transcript_path(a.id).is_file();
            let _ = writeln!(
                out,
                "  a{}: \"{}\" ({}f / {:.2}s, {}x{}, audio={}, transcript={})",
                i + 1, a.name, a.frames, secs, a.width, a.height, a.has_audio,
                if has_tr { "cached" } else { "no" }
            );
        }
    }

    if !project.artwork.is_empty() {
        let items: Vec<String> = project
            .artwork
            .iter()
            .enumerate()
            .map(|(i, art)| format!("img{}=\"{}\"({}x{})", i + 1, art.name, art.width, art.height))
            .collect();
        let _ = writeln!(out, "Artwork: {}", items.join(", "));
    }

    if !project.sounds.is_empty() {
        let items: Vec<String> = project
            .sounds
            .iter()
            .enumerate()
            .map(|(i, s)| format!("s{}=\"{}\"({}ms,peak@{}ms)", i + 1, s.name, s.analysis.duration_ms, s.analysis.strongest_ms))
            .collect();
        let _ = writeln!(out, "Sounds: {}", items.join(", "));
    }

    if let Some(rev) = project.current() {
        out.push_str(&format_revision_digest(project, rev));
    } else {
        let _ = writeln!(out, "Timeline: empty (expected_revision: null)");
    }
    out.trim_end().to_owned()
}

pub fn format_revision_digest(project: &Project, rev: &Revision) -> String {
    let mut out = String::new();
    let secs = rev.frames as f64 / rev.rate.native_fps();
    let _ = writeln!(
        out,
        "Current Timeline: v{} ({}f / {:.2}s, {}x{}, {} visual tracks, {} captions, {} audio cues)",
        rev.number, rev.frames, secs, rev.width, rev.height, rev.track_count(), rev.captions.len(), rev.mix.cues.len()
    );
    for (i, c) in rev.clips.iter().enumerate().take(24) {
        let mut extras = Vec::new();
        if (c.scale - 1.0).abs() >= 1e-3 { extras.push(format!("scale={:.2}", c.scale)); }
        if c.focus_x != 50 || c.focus_y != 50 { extras.push(format!("focus={},{}", c.focus_x, c.focus_y)); }
        if (c.speed - 1.0).abs() >= 1e-3 { extras.push(format!("speed={:.2}x", c.speed)); }
        if c.gain_db.abs() >= 1e-3 { extras.push(format!("gain={:.1}dB", c.gain_db)); }
        if let Some(tr) = c.transition_in { extras.push(format!("in={:?}:{}f", tr.kind, tr.duration_frames)); }
        let suffix = if extras.is_empty() { String::new() } else { format!(" ({})", extras.join(", ")) };
        let _ = writeln!(
            out,
            "  c{} [track 1]: {}[{}..{}] -> tl {}..{}{}",
            i + 1, project.asset_alias(c.asset_id), c.in_frame, c.out_frame, c.start_frame, c.end_frame(), suffix
        );
    }
    if rev.clips.len() > 24 {
        let _ = writeln!(out, "  ... (+{} more spine clips)", rev.clips.len() - 24);
    }
    for (i, ov) in rev.overlays.iter().enumerate().take(16) {
        let src = match &ov.source {
            OverlaySource::Asset { id, in_frame } => format!("{}[{in_frame}..]", project.asset_alias(*id)),
            OverlaySource::Image { id } => project.artwork_alias(*id),
        };
        let audio_tag = if ov.gain_db > -95.9 { format!(", audio={:.1}dB", ov.gain_db) } else { String::new() };
        let speed_tag = if (ov.speed - 1.0).abs() >= 1e-3 { format!(", speed={:.2}x", ov.speed) } else { String::new() };
        let _ = writeln!(
            out,
            "  ov{} [track {}]: {} -> tl {}..{} ({:?}{speed_tag}{audio_tag})",
            i + 1, ov.track + 1, src, ov.start_frame, ov.end_frame, ov.mode
        );
    }
    if !rev.captions.is_empty() {
        for (i, cap) in rev.captions.iter().enumerate().take(12) {
            let _ = writeln!(out, "  cap{}: tl {}..{} \"{}\"", i + 1, cap.start_frame, cap.end_frame, cap.text);
        }
        if rev.captions.len() > 12 {
            let _ = writeln!(out, "  ... (+{} more captions, cap1..cap{})", rev.captions.len() - 12, rev.captions.len());
        }
    }
    if !rev.mix.cues.is_empty() || rev.mix.source_gain_db.abs() >= 1e-3 || rev.mix.duck_music {
        let _ = writeln!(
            out,
            "  mix: source_gain={:.1}dB, duck_music={}, cues={}",
            rev.mix.source_gain_db, rev.mix.duck_music, rev.mix.cues.len()
        );
    }
    out
}

pub fn project_view(workspace: &Workspace, project: &Project) -> Value {
    let assets = project.assets.iter().enumerate().map(|(i, asset)| json!({
        "alias": format!("a{}", i + 1),
        "asset_id": asset.id, "name": asset.name, "frames": asset.frames,
        "width": asset.width, "height": asset.height, "has_audio": asset.has_audio,
        "has_transcript": workspace.asset_transcript_path(asset.id).is_file(),
        "scene_cut_frames": asset.cuts, "suggested_sample_frames": asset.samples,
        "path": workspace.source_path(asset),
    })).collect::<Vec<_>>();
    let sounds = project.sounds.iter().enumerate().map(|(i, s)| json!({
        "alias": format!("s{}", i + 1),
        "sound_id": s.id, "name": s.name, "duration_ms": s.analysis.duration_ms, "lufs": s.analysis.lufs,
        "true_peak_db": s.analysis.true_peak_db, "strongest_ms": s.analysis.strongest_ms,
        "credit": s.credit, "synthesized": s.synth.is_some(),
        "path": workspace.sound_path(s.id),
    })).collect::<Vec<_>>();
    let background_images = project.artwork.iter().enumerate().map(|(i, art)| json!({
        "alias": format!("img{}", i + 1),
        "id": art.id, "name": art.name, "model": art.model, "width": art.width, "height": art.height,
        "path": workspace.dir.join("artwork").join(format!("{}.jpg", art.id)),
    })).collect::<Vec<_>>();
    let current_revision_paths = project.current().map(|rev| {
        let dir = workspace.revision_dir(rev.id);
        json!({
            "video_path": dir.join("preview.mp4"),
            "original_audio_path": audio::original(&dir, project, rev),
        })
    });
    json!({
        "frame_rate": project.rate,
        "workspace_dir": workspace.dir,
        "user_workspace_dir": project.workspace_dir,
        "workspace_files": project.workspace_files,
        "work_dir": workspace.work_dir(),
        "assets": assets,
        "current_revision": project.current(),
        "current_revision_paths": current_revision_paths,
        "sounds": sounds,
        "project_name": project.name,
        "latest_cover": project.covers.last(),
        "background_images": background_images,
    })
}
