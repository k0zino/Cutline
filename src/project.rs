use anyhow::Context;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{audio::{Mix, Sound}, cover::{Artwork, Cover, Design}, time::Rate};

pub const MAX_ASSETS: usize = 12;
const MAX_CLIPS: usize = 32;
const MAX_SECONDS: i64 = 180;

#[derive(Clone, Serialize, Deserialize)]
pub struct Asset {
    pub id: Uuid,
    pub name: String,
    pub extension: String,
    pub width: u32,
    pub height: u32,
    pub frames: i64,
    pub has_audio: bool,
    pub cuts: Vec<i64>,
    pub samples: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Clip {
    pub id: Uuid,
    pub asset_id: Uuid,
    pub in_frame: i64,
    pub out_frame: i64,
    pub start_frame: i64,
}

impl Clip {
    pub fn duration(&self) -> i64 {
        self.out_frame - self.in_frame
    }

    pub fn end_frame(&self) -> i64 {
        self.start_frame + self.duration()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Revision {
    pub id: Uuid,
    pub number: usize,
    pub parent: Option<Uuid>,
    pub actor: String,
    pub turn_id: Uuid,
    pub clips: Vec<Clip>,
    pub rate: Rate,
    pub width: u32,
    pub height: u32,
    pub frames: i64,
    pub focus_frame: i64,
    #[serde(default)]
    pub mix: Mix,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Selection {
    Timeline { revision_id: Uuid, start_frame: i64, end_frame: i64, clip_id: Option<Uuid> },
    Source { asset_id: Uuid, start_frame: i64, end_frame: i64 },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Done,
    Failed,
    Stopped,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolStep {
    pub id: Uuid,
    pub tool: String,
    pub status: Status,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixDraft {
    pub revision_id: Uuid,
    pub mix: Mix,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: Uuid,
    pub user: String,
    pub selection: Option<Selection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<Design>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix_draft: Option<MixDraft>,
    // Manual edits share the cancellable turn lifecycle without impersonating a model.
    pub model: Option<String>,
    pub reply: String,
    pub status: Status,
    pub steps: Vec<ToolStep>,
    pub revision: Option<Uuid>,
    pub notice: Option<String>,
}

impl Turn {
    pub fn new(user: String, selection: Option<Selection>, model: Option<String>) -> Self {
        Self {
            id: Uuid::new_v4(), user, selection, cover: None, mix_draft: None, model, reply: String::new(),
            status: Status::Running, steps: Vec::new(), revision: None, notice: None,
        }
    }

    pub fn finish(&mut self, status: Status, notice: Option<String>) {
        self.status = status;
        self.notice = notice;
        for step in self.steps.iter_mut().filter(|step| step.status == Status::Running) {
            step.status = status;
            step.summary = "未完成".into();
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub created_at: u64,
    pub rate: Option<Rate>,
    pub assets: Vec<Asset>,
    pub revisions: Vec<Revision>,
    pub current: Option<Uuid>,
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub artwork: Vec<Artwork>,
    #[serde(default)]
    pub covers: Vec<Cover>,
    #[serde(default)]
    pub sounds: Vec<Sound>,
}

impl Project {
    pub fn asset(&self, id: Uuid) -> anyhow::Result<&Asset> {
        self.assets.iter().find(|asset| asset.id == id).context("找不到该素材")
    }

    pub fn revision(&self, id: Uuid) -> anyhow::Result<&Revision> {
        self.revisions.iter().find(|revision| revision.id == id).context("找不到该剪辑版本")
    }

    pub fn sound(&self, id: Uuid) -> anyhow::Result<&Sound> {
        self.sounds.iter().find(|sound| sound.id == id).context("找不到该声音素材")
    }

    pub fn current(&self) -> Option<&Revision> {
        self.current.and_then(|id| self.revision(id).ok())
    }

    pub fn turn_mut(&mut self, id: Uuid) -> anyhow::Result<&mut Turn> {
        self.turns.last_mut().filter(|turn| turn.id == id).context("对话已切换")
    }

    pub fn validate_selection(&self, selection: Selection) -> anyhow::Result<()> {
        match selection {
            Selection::Source { asset_id, start_frame, end_frame } => {
                validate_range(start_frame, end_frame, self.asset(asset_id)?.frames)?;
            }
            Selection::Timeline { revision_id, start_frame, end_frame, clip_id } => {
                let revision = self.revision(revision_id)?;
                validate_range(start_frame, end_frame, revision.frames)?;
                if let Some(id) = clip_id {
                    let clip = revision.clips.iter().find(|clip| clip.id == id).context("选区里的片段已不存在")?;
                    anyhow::ensure!(
                        clip.start_frame <= start_frame && end_frame <= clip.end_frame(),
                        "选区不在所选片段内"
                    );
                }
            }
        }
        Ok(())
    }
}

fn validate_range(start: i64, end: i64, total: i64) -> anyhow::Result<()> {
    anyhow::ensure!(0 <= start && start < end && end <= total, "请选择有效的画面范围");
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub expected_revision: Option<Uuid>,
    #[serde(default)]
    pub operations: Vec<Operation>,
    pub mix: Option<Mix>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Append { asset_id: Uuid, in_frame: i64, out_frame: i64 },
    TrimStart { clip_id: Uuid, frames: i64 },
    TrimEnd { clip_id: Uuid, frames: i64 },
    Move { clip_id: Uuid, after_clip_id: Option<Uuid> },
    Remove { clip_id: Uuid },
    RemoveRange { start_frame: i64, end_frame: i64 },
    KeepRange { start_frame: i64, end_frame: i64 },
}

pub fn plan(project: &Project, turn: &Turn, edit: Edit) -> anyhow::Result<Revision> {
    anyhow::ensure!(edit.expected_revision == project.current, "版本已变化，请读取当前时间线后重试");
    if turn.revision.is_none() && let Some(Selection::Timeline { revision_id, .. }) = turn.selection {
        anyhow::ensure!(
            Some(revision_id) == project.current,
            "这条消息引用了历史版本。请先将该版本设为当前版本，再发出修改要求"
        );
    }
    anyhow::ensure!(edit.operations.len() <= MAX_CLIPS, "每批最多 32 项视频操作");
    let rate = project.rate.context("请先导入视频素材")?;
    let original = project.current().map_or(&[][..], |revision| revision.clips.as_slice());
    let mut clips = original.to_vec();
    let mut split = None;
    for (position, operation) in edit.operations.into_iter().enumerate() {
        match operation {
            Operation::Append { asset_id, in_frame, out_frame } => {
                let source = project.asset(asset_id)?;
                anyhow::ensure!(0 <= in_frame && in_frame < out_frame && out_frame <= source.frames, "素材入点或出点超出范围");
                clips.push(Clip { id: Uuid::new_v4(), asset_id, in_frame, out_frame, start_frame: 0 });
            }
            Operation::TrimStart { clip_id, frames } => {
                let index = clip_index(&clips, clip_id)?;
                let clip = &mut clips[index];
                anyhow::ensure!((1..clip.duration()).contains(&frames), "裁剪后需要保留至少一帧");
                clip.in_frame += frames;
            }
            Operation::TrimEnd { clip_id, frames } => {
                let index = clip_index(&clips, clip_id)?;
                let clip = &mut clips[index];
                anyhow::ensure!((1..clip.duration()).contains(&frames), "裁剪后需要保留至少一帧");
                clip.out_frame -= frames;
            }
            Operation::Move { clip_id, after_clip_id } => {
                anyhow::ensure!(Some(clip_id) != after_clip_id, "不能把一个片段移到自己后面");
                let index = clip_index(&clips, clip_id)?;
                let clip = clips.remove(index);
                let destination = match after_clip_id {
                    Some(after) => clip_index(&clips, after)? + 1,
                    None => 0,
                };
                clips.insert(destination, clip);
            }
            Operation::Remove { clip_id } => {
                let index = clip_index(&clips, clip_id)?;
                clips.remove(index);
            }
            Operation::RemoveRange { start_frame, end_frame } | Operation::KeepRange { start_frame, end_frame } => {
                // Timeline coordinates are only unambiguous before the first mutation.
                anyhow::ensure!(position == 0, "范围剪辑必须是本批次的第一项操作");
                let keep = matches!(operation, Operation::KeepRange { .. });
                (clips, split) = cut_range(original, start_frame, end_frame, keep)?;
            }
        }
    }
    anyhow::ensure!((1..=MAX_CLIPS).contains(&clips.len()), "时间线需要保留 1–32 个片段");
    let mut frames = 0;
    for clip in &mut clips {
        clip.start_frame = frames;
        frames += clip.duration();
    }
    anyhow::ensure!(frames <= rate.max_frames(MAX_SECONDS), "试看最长 3 分钟");
    let previous_mix = project.current().map(|r| r.mix.clone()).unwrap_or_default();
    let mut mix = match edit.mix {
        Some(mix) => mix,
        None => previous_mix.follow_cut(original, &clips, split, rate, frames),
    };
    mix.normalize();
    mix.validate(project, rate, frames)?;
    anyhow::ensure!(clips != original || mix != previous_mix, "这批操作没有改变时间线");

    let (width, height) = match project.current() {
        Some(revision) => (revision.width, revision.height),
        None => {
            let first = project.asset(clips[0].asset_id)?;
            canvas(first.width, first.height)
        }
    };
    let focus_frame = if clips == original { mix.first_change(&previous_mix, rate) } else { first_change(original, &clips, frames) };
    Ok(Revision {
        id: Uuid::new_v4(), parent: project.current, number: project.revisions.len() + 1,
        actor: if turn.model.is_some() { "agent" } else { "user" }.into(),
        turn_id: turn.id, clips, rate, width, height, frames, focus_frame, mix,
    })
}

type Cut = (Vec<Clip>, Option<(Uuid, Uuid)>);

fn cut_range(clips: &[Clip], start: i64, end: i64, keep: bool) -> anyhow::Result<Cut> {
    let total = clips.last().context("时间线还没有片段")?.end_frame();
    validate_range(start, end, total)?;
    let mut result = Vec::new();
    let mut split = None;
    for clip in clips {
        let mut slice = |left: i64, right: i64| {
            let from = left.max(clip.start_frame);
            let to = right.min(clip.end_frame());
            if from >= to {
                return;
            }
            // Preserve the original instance on the first surviving piece only.
            let mut id = clip.id;
            if result.last().is_some_and(|prev: &Clip| prev.id == clip.id) {
                id = Uuid::new_v4();
                split = Some((clip.id, id));
            }
            result.push(Clip {
                id,
                in_frame: clip.in_frame + (from - clip.start_frame),
                out_frame: clip.in_frame + (to - clip.start_frame),
                ..*clip
            });
        };
        if keep {
            slice(start, end);
        } else {
            slice(0, start);
            slice(end, total);
        }
    }
    Ok((result, split))
}

fn clip_index(clips: &[Clip], id: Uuid) -> anyhow::Result<usize> {
    clips.iter().position(|clip| clip.id == id).context("当前时间线上找不到该片段")
}

fn canvas(width: u32, height: u32) -> (u32, u32) {
    let (max_w, max_h) = if width < height { (1080, 1920) } else { (1920, 1080) };
    let w = width.min(max_w).min(width * max_h / height).max(2);
    let h = height.min(max_h).min(height * max_w / width).max(2);
    (w - w % 2, h - h % 2)
}

fn first_change(before: &[Clip], after: &[Clip], frames: i64) -> i64 {
    for (old, new) in before.iter().zip(after) {
        if old == new {
            continue;
        }
        if old.id == new.id && old.in_frame == new.in_frame && old.start_frame == new.start_frame {
            return old.end_frame().min(new.end_frame());
        }
        return new.start_frame;
    }
    after.get(before.len()).map_or(frames, |clip| clip.start_frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_range_preserves_exact_source_frames_and_unique_instances() {
        let asset_id = Uuid::new_v4();
        let clip = |start_frame, in_frame, out_frame| Clip {
            id: Uuid::new_v4(), asset_id, start_frame, in_frame, out_frame,
        };
        let original = [clip(0, 10, 14), clip(4, 25, 26), clip(5, 10, 14)];
        let frames = [10, 11, 12, 13, 25, 10, 11, 12, 13];
        for start in 0..9 {
            for end in start + 1..=9 {
                for keep in [false, true] {
                    let (cut, _) = cut_range(&original, start, end, keep).unwrap();
                    let actual = cut.iter().flat_map(|clip| clip.in_frame..clip.out_frame).collect::<Vec<_>>();
                    let expected = frames.iter().enumerate().filter_map(|(index, &frame)| {
                        ((start..end).contains(&(index as i64)) == keep).then_some(frame)
                    }).collect::<Vec<_>>();
                    assert_eq!(actual, expected, "{start}..{end}, keep={keep}");
                    let ids = cut.iter().map(|clip| clip.id).collect::<std::collections::HashSet<_>>();
                    assert_eq!(ids.len(), cut.len());
                }
            }
        }
        assert!(cut_range(&original, -1, 1, false).is_err());
        assert!(cut_range(&original, 0, 10, true).is_err());
        assert!(cut_range(&original, 4, 4, false).is_err());
    }
}
