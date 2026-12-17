//! V1/A1 assembly and native readback adapted from CutBot's
//! `src/adapters/filmcraft_assembly.rs` and `src/adapters/filmcraft.rs`.
use std::{collections::BTreeSet, path::Path, time::Duration};

use anyhow::Context;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    media::{self, Engines, path_arg}, process,
    project::{Clip, Project, Revision},
    store::Workspace, time::Rate,
};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

pub async fn stage(
    engines: &Engines,
    workspace: &Workspace,
    project: &Project,
    revision: &Revision,
) -> anyhow::Result<tempfile::TempDir> {
    if let Some(parent) = project.current().filter(|parent| parent.clips == revision.clips) {
        return crate::audio::remix(engines, workspace, project, parent, revision).await;
    }
    let staged = tempfile::Builder::new().prefix(".render-").tempdir_in(workspace.dir.join("revisions"))?;
    let native = staged.path().join("timeline.fcproj");
    let script = staged.path().join("assembly.jsonl");
    let native_arg = path_arg(&native)?;
    let executable = &engines.filmcraft;
    let run = |args: Vec<String>| process::json(executable, args, COMMAND_TIMEOUT);

    run(strings(&["--save-as", native_arg, "exec", "file.newProject", &json!({"name": project.name}).to_string()])).await?;
    let settings = json!({
        "name": "Main", "width": revision.width, "height": revision.height,
        "fps": revision.rate.native_fps(), "video": 1, "audio": 1
    });
    let created = run(strings(&["--project", native_arg, "--save", "exec", "file.newSequence", &settings.to_string()])).await?;
    let sequence_id = native_id(&created["sequence"])?;

    let used: BTreeSet<_> = revision.clips.iter().map(|clip| clip.asset_id).collect();
    let assets = project.assets.iter().filter(|asset| used.contains(&asset.id)).collect::<Vec<_>>();
    let paths = assets.iter().map(|asset| workspace.source_path(asset)).collect::<Vec<_>>();
    let mut command = strings(&["--project", native_arg, "--save", "import"]);
    for path in &paths {
        command.push(path_arg(path)?.to_owned());
    }
    let imported = run(command).await?;
    let ids = imported["items"].as_array().filter(|ids| ids.len() == assets.len()).context("引擎没有导入全部素材")?;
    anyhow::ensure!(imported["errors"].as_array().is_some_and(Vec::is_empty), "引擎拒绝了部分素材");
    let tree = run(strings(&["--project", native_arg, "inspect", "project"])).await?;
    let items = tree["root"]["children"].as_array().context("无法读取引擎素材列表")?;
    let mut sources = std::collections::BTreeMap::<Uuid, (u64, i64, bool)>::new();
    for ((asset, path), id) in assets.iter().zip(&paths).zip(ids) {
        let item = native_id(id)?;
        let name = path.file_name().and_then(|name| name.to_str()).context("无效素材文件名")?;
        let node = items.iter().find(|node| node["item"] == item && node["name"] == name && node["type"] == "Movie")
            .context("素材导入结果与请求不一致")?;
        let duration = node["duration"].as_i64().context("素材没有原生时长")?;
        sources.insert(asset.id, (item, duration, asset.has_audio));
    }
    anyhow::ensure!(
        sources.values().map(|(item, _, _)| item).collect::<BTreeSet<_>>().len() == sources.len(),
        "原生素材 ID 重复"
    );

    let mut placements = Vec::new();
    let mut steps = Vec::new();
    for clip in &revision.clips {
        let &(item, available, has_audio) = sources.get(&clip.asset_id).context("缺少片段关联的素材")?;
        let start = revision.rate.ticks(clip.start_frame)?;
        let source_in = revision.rate.ticks(clip.in_frame)?;
        let duration = revision.rate.ticks(clip.duration())?;
        anyhow::ensure!(source_in + duration <= available, "片段出点超出了引擎可用的素材范围");
        placements.push(Placement { item, start, source_in, duration, has_audio });
        steps.push(("timeline.place", json!({
            "item": item, "track": "V1", "audioTrack": "A1", "time": start,
            "sourceIn": source_in, "duration": duration, "audio": has_audio, "matchSequence": false, "insert": false
        })));
    }
    let placed = execute(executable, native_arg, &script, &steps).await?;
    let mut linked = Vec::new();
    for (expected, receipt) in placements.iter().zip(placed) {
        let ids = receipt["clips"].as_array().filter(|ids| ids.len() == 1 + usize::from(expected.has_audio))
            .context("引擎没有返回正确的音画片段")?;
        let video = native_id(&ids[0])?;
        let audio = ids.get(1).map(native_id).transpose()?;
        linked.push((video, audio));
    }
    let unique = linked.iter().flat_map(|(video, audio)| std::iter::once(video).chain(audio.as_ref()))
        .collect::<BTreeSet<_>>();
    anyhow::ensure!(unique.len() == revision.clips.len() + linked.iter().filter(|(_, audio)| audio.is_some()).count(), "原生片段 ID 重复");

    let fit = execute(executable, native_arg, &script, &[(
        "clip.fitToFrame", json!({"clips": linked.iter().map(|(video, _)| video).collect::<Vec<_>>()})
    )]).await?;
    let resized = fit[0]["clips"].as_array().context("引擎没有返回适配画幅的结果")?;
    let saved = run(strings(&["--project", native_arg, "inspect", "sequence"])).await?;
    verify_sequence(&saved, revision, sequence_id)?;
    let video = track_items(&saved["video"])?;
    let audio = track_items(&saved["audio"])?;
    anyhow::ensure!(
        video.len() == linked.len() && audio.len() == linked.iter().filter(|(_, id)| id.is_some()).count(),
        "保存后的轨道与请求的片段数量不一致"
    );
    let mut sound = audio.iter();
    for (index, ((video_id, audio_id), expected)) in linked.iter().zip(&placements).enumerate() {
        let picture = &video[index];
        expected.verify(picture, *video_id, &revision.clips[index])?;
        let fitted = resized.iter().find(|clip| clip["clip"] == *video_id).and_then(|clip| clip["scale"].as_f64());
        let motion = picture["effects"].as_array().into_iter().flatten().find(|effect| effect["effect"] == "motion");
        let scale = motion.and_then(|effect| effect["params"]["scale"]["value"].as_str())
            .and_then(|value| value.strip_prefix("Float(")?.strip_suffix(')')?.parse::<f64>().ok());
        anyhow::ensure!(fitted.zip(scale).is_some_and(|(wanted, got)| wanted > 0.0 && (wanted - got).abs() < 0.01), "画幅适配未保存");
        if let Some(id) = audio_id {
            let sound = sound.next().context("保存后的项目缺少原声片段")?;
            expected.verify(sound, *id, &revision.clips[index])?;
            anyhow::ensure!(
                picture["link"].is_u64() && picture["link"] == sound["link"] && sound["gainDb"].as_f64() == Some(0.0),
                "保存后的片段原声没有正确联动"
            );
        } else {
            anyhow::ensure!(picture["link"].is_null(), "无原声片段不应有音频联动");
        }
    }

    let movie = staged.path().join("preview.mp4");
    process::json(executable, [
        "--project", native_arg, "export", path_arg(&movie)?, "--format", "h264",
        "--range", "entire", "--scale", "1", "--quality", "75",
    ], Duration::from_secs(480)).await?;
    crate::audio::finish_movie(engines, workspace, project, revision, staged.path()).await?;
    media::verify_export(engines, &movie, revision, !audio.is_empty() || !revision.mix.cues.is_empty()).await?;
    let cover = media::extract(engines, &movie, staged.path(), &[0], revision.rate).await?.remove(0);
    tokio::fs::write(staged.path().join("poster.jpg"), cover).await?;
    tokio::fs::remove_file(script).await?;
    Ok(staged)
}

struct Placement {
    item: u64,
    start: i64,
    source_in: i64,
    duration: i64,
    has_audio: bool,
}

impl Placement {
    fn verify(&self, saved: &Value, id: u64, clip: &Clip) -> anyhow::Result<()> {
        anyhow::ensure!(
            saved["clip"] == id && saved["item"] == self.item && saved["start"] == self.start
                && saved["end"] == self.start + self.duration && saved["sourceIn"] == self.source_in
                && saved["sourceOut"] == self.source_in + self.duration && saved["enabled"] == true
                && saved["reverse"] == false && saved["speed"].as_f64() == Some(1.0),
            "片段 {} 的原生时间与请求不一致", clip.id
        );
        Ok(())
    }
}

fn verify_sequence(sequence: &Value, revision: &Revision, sequence_id: u64) -> anyhow::Result<()> {
    let settings = &sequence["settings"];
    let rate = serde_json::from_value::<Rate>(settings["frame_rate"].clone()).ok();
    anyhow::ensure!(
        sequence["id"] == sequence_id && sequence["durationFrames"] == revision.frames
            && sequence["duration"] == revision.rate.ticks(revision.frames)?
            && settings["width"] == revision.width && settings["height"] == revision.height
            && rate == Some(revision.rate),
        "原生工程的时长、尺寸或帧率与请求不一致"
    );
    Ok(())
}

fn track_items(tracks: &Value) -> anyhow::Result<&[Value]> {
    let tracks = tracks.as_array().filter(|tracks| tracks.len() == 1).context("引擎返回了意外的轨道")?;
    let track = &tracks[0];
    anyhow::ensure!(track["enabled"] == true && track["muted"] == false && track["locked"] == false, "原生轨道未处于活动状态");
    track["items"].as_array().map(Vec::as_slice).context("引擎没有返回轨道片段")
}

async fn execute(
    executable: &Path,
    project: &str,
    script: &Path,
    steps: &[(&str, Value)],
) -> anyhow::Result<Vec<Value>> {
    let mut bytes = Vec::new();
    for (name, params) in steps {
        serde_json::to_writer(&mut bytes, &json!({"id": name, "params": params}))?;
        bytes.push(b'\n');
    }
    tokio::fs::write(script, bytes).await?;
    let output = process::run(executable, [
        "--project", project, "--save", "run", path_arg(script)?,
    ], COMMAND_TIMEOUT).await?;
    let output = std::str::from_utf8(&output.stdout)?;
    let lines: Vec<_> = output.lines().filter(|line| !line.trim().is_empty()).collect();
    anyhow::ensure!(lines.len() == steps.len(), "引擎没有返回全部编辑回执");
    lines.into_iter().zip(steps).enumerate().map(|(index, (line, (name, _)))| {
        let receipt: Value = serde_json::from_str(line)?;
        anyhow::ensure!(
            receipt["ok"] == true && receipt["id"] == *name && receipt["line"] == index + 1,
            "引擎没有完成编辑步骤 {}", index + 1
        );
        receipt.get("result").cloned().context("编辑回执没有结果")
    }).collect()
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

fn native_id(value: &Value) -> anyhow::Result<u64> {
    value.as_u64().filter(|id| *id > 0).context("引擎返回了无效 ID")
}
