//! Disposable previews only. Versions, original media and transcripts are never evicted.
use std::{fs, path::Path, time::Duration};

use serde::Serialize;
use uuid::Uuid;

use crate::{media::{Engines, path_arg}, process, time::Rate};

#[derive(Default, Serialize)]
pub(crate) struct Usage {
    files: usize,
    bytes: u64,
}

fn cache_name(name: &str) -> bool {
    [("proxy-", ".mp4"), ("timeline-", ".json")].iter().any(|(prefix, suffix)| {
        name.strip_prefix(prefix).and_then(|s| s.strip_suffix(suffix))
            .is_some_and(|id| Uuid::parse_str(id).is_ok())
    })
}

pub(crate) fn cache(dir: &Path, clear: bool) -> anyhow::Result<Usage> {
    let mut usage = Usage::default();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if !cache_name(&entry.file_name().to_string_lossy()) || !entry.file_type()?.is_file() {
            continue;
        }
        if clear {
            fs::remove_file(entry.path())?;
        } else {
            usage.files += 1;
            usage.bytes += entry.metadata()?.len();
        }
    }
    Ok(usage)
}

pub(crate) async fn prepare(
    engines: &Engines, src: &Path, dst: &Path, rate: Rate, frames: i64,
) -> anyhow::Result<()> {
    let input = fs::metadata(src)?;
    if let Ok(existing) = dst.symlink_metadata()
        && existing.is_file() && existing.len() > 0 && existing.modified()? >= input.modified()?
    {
        return Ok(());
    }
    let tmp = tempfile::Builder::new().prefix(".proxy-").suffix(".mp4").tempfile_in(dst.parent().unwrap())?;
    let filter = format!(
        "fps={}/{}:start_time=0:round=up,trim=end_frame={frames},scale='min(iw,960)':'min(ih,960)':force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1",
        rate.num, rate.den
    );
    let duration = format!("{:.9}", frames as f64 / rate.native_fps());
    process::run(&engines.ffmpeg, [
        "-v", "error", "-y", "-nostdin", "-protocol_whitelist", "file", "-format_whitelist", "mov",
        "-threads", "2", "-i", path_arg(src)?, "-map", "0:v:0", "-map", "0:a:0?", "-sn", "-dn",
        "-vf", &filter, "-t", &duration, "-c:v", "libx264", "-preset", "veryfast", "-crf", "25",
        "-g", "30", "-threads:v", "2", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "96k", "-ac", "2",
        "-movflags", "+faststart", path_arg(tmp.path())?,
    ], Duration::from_secs(1800)).await?;
    let info = crate::media::probe(engines, tmp.path()).await?;
    anyhow::ensure!(info.rate == rate && rate.whole_frames(info.ticks)? == frames, "预览帧与原片不一致");
    anyhow::ensure!(fs::metadata(src)?.modified()? == input.modified()?, "生成预览期间素材已变化");
    tmp.persist(dst)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eviction_is_limited_to_rebuildable_files() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let keep = ["project.json", "preview.mp4", "proxy-not-an-id.mp4", "transcript.json"];
        for name in keep { fs::write(dir.path().join(name), b"keep").unwrap(); }
        for name in [format!("proxy-{id}.mp4"), format!("timeline-{id}.json")] {
            fs::write(dir.path().join(name), b"test").unwrap();
        }
        let usage = cache(dir.path(), false).unwrap();
        assert_eq!((usage.files, usage.bytes), (2, 8));
        cache(dir.path(), true).unwrap();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), keep.len());
        for name in keep { assert!(dir.path().join(name).is_file()); }
    }
}
