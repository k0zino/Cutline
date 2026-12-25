//! Shared transcription-to-timeline mapping for the agent and the transcript panel.
use std::collections::HashMap;
use anyhow::Context;
use serde::Deserialize;
use uuid::Uuid;
use crate::{
    project::{self, Caption, CaptionColor, CaptionPosition, CaptionStyle, MAX_CAPTIONS, Project, Revision},
    store::Workspace,
    transcribe::{self, Transcript},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    #[default]
    Merge,
    Replace,
    Rebuild,
}

fn default_max_caption_chars() -> usize { 18 }

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AutoCaptionsRequest {
    #[serde(default)]
    pub mode: Mode,
    #[serde(default = "default_max_caption_chars")]
    max_chars: usize,
    #[serde(default)]
    style: CaptionStyle,
    #[serde(default)]
    position: CaptionPosition,
    #[serde(default)]
    color: CaptionColor,
    pub size: Option<u8>,
    #[serde(default)]
    highlight_keywords: Vec<String>,
}

pub(crate) async fn from_cache(workspace: &Workspace, project: &Project, asset_id: Uuid, mode: Mode)
    -> anyhow::Result<Vec<Caption>> {
    let rev = project.current().context("请先生成时间线")?;
    let mut transcripts = HashMap::new();
    for clip in &rev.clips {
        if (mode != Mode::Rebuild && clip.asset_id != asset_id) || transcripts.contains_key(&clip.asset_id) {
            continue;
        }
        let asset = project.asset(clip.asset_id)?;
        if !asset.has_audio { continue; }
        let transcript = transcribe::load_cached(&workspace.asset_transcript_path(clip.asset_id)).await
            .with_context(|| format!("请先转写「{}」，当前版本未改变", asset.name))?;
        transcripts.insert(clip.asset_id, transcript);
    }
    let generated = generate(rev, &transcripts, &AutoCaptionsRequest {
        mode, max_chars: 60, style: CaptionStyle::Subtitle, color: CaptionColor::White,
        position: CaptionPosition::Bottom, size: None, highlight_keywords: vec![],
    })?;
    anyhow::ensure!(generated != rev.captions, "现有字幕已覆盖这些台词，未重复添加");
    Ok(generated)
}

pub(crate) fn generate(
    revision: &Revision,
    transcripts: &HashMap<Uuid, Transcript>,
    spec: &AutoCaptionsRequest,
) -> anyhow::Result<Vec<Caption>> {
    let max_chars = spec.max_chars.clamp(6, 60);
    let size = spec.size.unwrap_or(100).clamp(60, 160);
    let mut kept: Vec<_> = revision.captions.iter().filter(|cap| match spec.mode {
        Mode::Merge => true,
        Mode::Replace => !cap.transcript_asset.is_some_and(|id| transcripts.contains_key(&id)),
        Mode::Rebuild => cap.style != spec.style,
    }).cloned().collect();
    // A manual correction takes precedence over newly generated dialogue.
    let mut occupied: Vec<_> = kept.iter().filter(|c| c.style == spec.style && c.position == spec.position)
        .map(|c| (c.start_frame, c.end_frame)).collect();
    occupied.sort_unstable();
    let mut cursor = 0;
    let mut captions: Vec<Caption> = Vec::new();
    let mut found = false;

    for clip in &revision.clips {
        let Some(tr) = transcripts.get(&clip.asset_id) else { continue };
        let speed = f64::from(clip.speed);
        for seg in &tr.segments {
            let ov_start = clip.in_frame.max(seg.start_frame);
            let ov_end = clip.out_frame.min(seg.end_frame);
            if ov_end <= ov_start {
                continue;
            }
            let cards = split_segment_cards(seg, ov_start, ov_end, max_chars);
            for (src_s, src_e, card_text) in cards {
                let text = card_text.trim().to_owned();
                if text.is_empty() {
                    continue;
                }
                let tl_start = (clip.start_frame + ((src_s - clip.in_frame) as f64 / speed).round() as i64)
                    .clamp(clip.start_frame, clip.end_frame() - 1);
                let tl_end = (clip.start_frame + ((src_e - clip.in_frame) as f64 / speed).round() as i64)
                    .clamp(tl_start + 1, clip.end_frame().min(revision.frames));
                if tl_end <= tl_start {
                    continue;
                }
                found = true;
                while cursor < occupied.len() && occupied[cursor].1 <= tl_start {
                    cursor += 1;
                }
                if occupied.get(cursor).is_some_and(|(start, _)| *start < tl_end) {
                    continue;
                }
                if let Some(prev) = captions.last_mut()
                    && prev.position == spec.position
                    && tl_start < prev.end_frame
                {
                    if tl_start > prev.start_frame {
                        prev.end_frame = tl_start;
                    } else {
                        continue;
                    }
                }
                let highlight = spec
                    .highlight_keywords
                    .iter()
                    .find(|kw| !kw.trim().is_empty() && text.to_lowercase().contains(&kw.trim().to_lowercase()))
                    .cloned();
                captions.push(Caption {
                    transcript_asset: Some(clip.asset_id),
                    id: Uuid::new_v4(),
                    start_frame: tl_start,
                    end_frame: tl_end,
                    text,
                    style: spec.style,
                    position: spec.position,
                    color: spec.color,
                    size,
                    highlight,
                });
                anyhow::ensure!(kept.len() + captions.len() <= MAX_CAPTIONS,
                    "字幕超过单版上限 {MAX_CAPTIONS} 条，请缩短选区或增加每条字数。当前版本未改变");
            }
        }
    }
    anyhow::ensure!(found, "当前成片中没有可用的台词，请先检查素材与转写结果");
    if captions.is_empty() && kept.len() == revision.captions.len() {
        return Ok(kept);
    }
    kept.extend(captions);
    kept.sort_by_key(|c| (c.start_frame, c.end_frame));
    project::validate_captions(&kept, revision.frames)?;
    Ok(kept)
}

fn split_segment_cards(
    seg: &transcribe::TranscriptSegment,
    ov_start: i64,
    ov_end: i64,
    max_chars: usize,
) -> Vec<(i64, i64, String)> {
    let clean = seg.text.trim();
    if clean.chars().count() <= max_chars {
        return vec![(ov_start, ov_end, clean.to_owned())];
    }
    let is_break = |s: &str| {
        s.ends_with(['，', '。', '！', '？', '；', '、', ',', '.', '!', '?', ';'])
    };

    if !seg.words.is_empty() {
        let mut cards = Vec::new();
        let mut buf = String::new();
        let mut card_s: Option<i64> = None;
        let mut card_e = ov_start;
        for w in seg.words.iter().filter(|w| w.end_frame > ov_start && w.start_frame < ov_end) {
            let token = w.word.trim();
            if token.is_empty() {
                continue;
            }
            let sep = if !buf.is_empty()
                && buf.chars().last().is_some_and(|c| c.is_ascii_alphanumeric())
                && token.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            {
                " "
            } else {
                ""
            };
            let projected_len = buf.chars().count() + sep.len() + token.chars().count();
            if !buf.is_empty() && projected_len > max_chars {
                if let Some(s0) = card_s {
                    cards.push((s0.max(ov_start), card_e.clamp(s0.max(ov_start) + 1, ov_end), buf.trim().to_owned()));
                }
                buf.clear();
                card_s = None;
            }
            if card_s.is_none() {
                card_s = Some(w.start_frame.max(ov_start));
            }
            if !buf.is_empty() {
                buf.push_str(sep);
            }
            buf.push_str(token);
            card_e = w.end_frame.min(ov_end);
            if is_break(&buf) && buf.chars().count() >= max_chars / 2 {
                if let Some(s0) = card_s {
                    cards.push((s0.max(ov_start), card_e.clamp(s0.max(ov_start) + 1, ov_end), buf.trim().to_owned()));
                }
                buf.clear();
                card_s = None;
            }
        }
        if !buf.trim().is_empty()
            && let Some(s0) = card_s
        {
            cards.push((s0.max(ov_start), card_e.clamp(s0.max(ov_start) + 1, ov_end), buf.trim().to_owned()));
        }
        if !cards.is_empty() {
            return cards;
        }
    }

    // Fallback: proportional character splitting at punctuation / max_chars boundaries.
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    for ch in clean.chars() {
        cur.push(ch);
        let len = cur.chars().count();
        if (matches!(ch, '，' | '。' | '！' | '？' | '；' | ',' | '.' | '!' | '?' | ';') && len >= 6) || len >= max_chars {
            let trimmed = cur.trim_matches(['，', ',', ' ']).trim().to_owned();
            if !trimmed.is_empty() {
                chunks.push(trimmed);
            }
            cur.clear();
        }
    }
    if !cur.trim().is_empty() {
        chunks.push(cur.trim().to_owned());
    }
    let total_chars: usize = chunks.iter().map(|c| c.chars().count().max(1)).sum();
    let span = (ov_end - ov_start).max(1);
    let mut acc_chars = 0usize;
    let count = chunks.len();
    let mut out = Vec::with_capacity(count);
    for (idx, part) in chunks.into_iter().enumerate() {
        let s = ov_start + ((acc_chars as i64 * span) / total_chars.max(1) as i64);
        acc_chars += part.chars().count().max(1);
        let e = if idx + 1 == count {
            ov_end
        } else {
            (ov_start + ((acc_chars as i64 * span) / total_chars.max(1) as i64)).max(s + 1).min(ov_end)
        };
        if e > s {
            out.push((s, e, part));
        }
    }
    out
}

