//! Reuse a verified immutable output for a repeated edit, including across branches.
//! Compare the actual render parameters and check source and artifact metadata.
use std::{collections::BTreeSet, fs, path::{Path, PathBuf}, time::SystemTime};

use crate::{audio, project::{OverlaySource, Project, Revision}, store::Workspace};

const TAG: &str = "render-inputs.json";

fn same_output(a: &Revision, b: &Revision) -> bool {
    a.rate == b.rate && (a.frames, a.width, a.height) == (b.frames, b.width, b.height)
        && a.mix == b.mix && a.clips == b.clips && a.overlays == b.overlays
        && a.captions.len() == b.captions.len()
        && a.captions.iter().zip(&b.captions).all(|(x, y)| {
            (x.start_frame, x.end_frame, &x.text, x.style, x.position, x.color, x.size, &x.highlight)
                == (y.start_frame, y.end_frame, &y.text, y.style, y.position, y.color, y.size, &y.highlight)
        })
}

fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let m = path.symlink_metadata().ok()?;
    (m.is_file() && m.len() > 0).then_some((m.len(), m.modified().ok()?))
}

fn inputs(ws: &Workspace, p: &Project, rev: &Revision) -> Option<Vec<(PathBuf, u64, SystemTime)>> {
    let mut paths = BTreeSet::new();
    for c in &rev.clips {
        paths.insert(ws.source_path(p.asset(c.asset_id).ok()?));
    }
    for o in &rev.overlays {
        paths.insert(match o.source {
            OverlaySource::Asset { id, .. } => ws.source_path(p.asset(id).ok()?),
            OverlaySource::Image { id } => ws.dir.join("artwork").join(format!("{id}.jpg")),
        });
    }
    paths.extend(rev.mix.cues.iter().map(|c| ws.sound_path(c.sound_id)));
    paths.insert(std::env::current_exe().ok()?);
    paths.into_iter().map(|path| {
        let (size, modified) = stamp(&path)?;
        Some((path, size, modified))
    }).collect()
}

fn files(p: &Project, rev: &Revision) -> &'static [&'static str] {
    if rev.mix != audio::Mix::default() && audio::has_timeline_audio(p, rev) {
        &["preview.mp4", "poster.jpg", "original.m4a"]
    } else {
        &["preview.mp4", "poster.jpg"]
    }
}

fn tag(dir: &Path, names: &[&str], sources: &[(PathBuf, u64, SystemTime)]) -> Option<Vec<u8>> {
    let outputs: Option<Vec<_>> = names.iter().map(|name| stamp(&dir.join(name))).collect();
    let fonts = ["CUTLINE_FONT_SANS", "CUTLINE_FONT_MEDIUM"].map(|key| std::env::var(key).ok());
    serde_json::to_vec(&(sources, outputs?, fonts)).ok()
}

pub(super) async fn stage(
    engines: &crate::media::Engines, ws: &Workspace, p: &Project, rev: &Revision,
) -> anyhow::Result<tempfile::TempDir> {
    let sources = inputs(ws, p, rev);
    let names = files(p, rev);
    if let Some(sources) = &sources {
        for past in p.revisions.iter().rev().filter(|r| same_output(r, rev)) {
            let dir = ws.revision_dir(past.id);
            let Some(expected) = tag(&dir, names, sources) else { continue };
            if fs::read(dir.join(TAG)).ok().as_ref() != Some(&expected) { continue; }
            let staged = tempfile::Builder::new().prefix(".reuse-").tempdir_in(ws.dir.join("revisions"))?;
            if names.iter().all(|name| fs::hard_link(dir.join(name), staged.path().join(name)).is_ok()) {
                fs::write(staged.path().join(TAG), expected)?;
                return Ok(staged);
            }
            // Filesystems without hard links can still render normally.
            break;
        }
    }
    let staged = super::stage_ffmpeg(engines, ws, p, rev).await?;
    if let Some(sources) = sources
        && inputs(ws, p, rev).as_ref() == Some(&sources)
        && let Some(bytes) = tag(staged.path(), names, &sources)
    {
        let _ = fs::write(staged.path().join(TAG), bytes);
    }
    Ok(staged)
}
