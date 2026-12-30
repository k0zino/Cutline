import type { Project, Selection } from "./api";
import { clipEnd } from "./timing.ts";

export const MAX_REFERENCES = 8;

// Two layers at the same time may refer to different things (e.g. a caption and a shot).
export function referenceKey(range: Selection): string {
  const source = "asset_id" in range ? `asset:${range.asset_id}`
    : `${range.revision_id}:` + ("caption_id" in range ? `caption:${range.caption_id}`
      : "overlay_id" in range ? `overlay:${range.overlay_id}` : `clip:${range.clip_id ?? ""}`);
  return `${source}:${range.start_frame}:${range.end_frame}`;
}

// The active range follows I/O and drag adjustments until explicitly attached.
export function withSelection(attached: Selection[], range: Selection | null): Selection[] {
  if (!range || attached.some(item => referenceKey(item) === referenceKey(range))) return attached;
  return [...attached, range];
}

export function referencePayload(ranges: Selection[]) {
  if (ranges.length > MAX_REFERENCES) throw new Error(`每条消息最多引用 ${MAX_REFERENCES} 段`);
  return {
    selection: ranges[0] ?? null,
    additional_selections: ranges.length > 1 ? ranges.slice(1) : undefined,
  };
}

// Session storage can be stale after switching projects or restoring a backup.
function available(project: Project, range: Selection): boolean {
  if (!range || !Number.isSafeInteger(range.start_frame) || !Number.isSafeInteger(range.end_frame)
    || range.start_frame < 0 || range.start_frame >= range.end_frame) return false;
  if ("asset_id" in range) {
    return project.assets.some(asset => asset.id === range.asset_id && range.end_frame <= asset.frames);
  }
  const revision = project.revisions.find(item => item.id === range.revision_id);
  if (!revision || range.end_frame > revision.frames) return false;
  if ("caption_id" in range || "overlay_id" in range) {
    const layer = "caption_id" in range
      ? revision.captions?.find(item => item.id === range.caption_id)
      : revision.overlays?.find(item => item.id === range.overlay_id);
    return layer?.start_frame === range.start_frame && layer.end_frame === range.end_frame;
  }
  if (!("clip_id" in range)) return false;
  return range.clip_id === null || revision.clips.some(item => item.id === range.clip_id
    && item.start_frame <= range.start_frame && range.end_frame <= clipEnd(item));
}

export function restoreReferences(project: Project, raw: string | null): Selection[] {
  if (!raw) return [];
  try {
    const ranges: Selection[] = JSON.parse(raw);
    // Restore the entire group or none: a partial restore would change the numbering in the draft.
    if (Array.isArray(ranges) && ranges.length <= MAX_REFERENCES && ranges.every(range => available(project, range))
      && new Set(ranges.map(referenceKey)).size === ranges.length) return ranges;
  } catch {
    // Ignore a malformed cache. The text draft is stored separately.
  }
  return [];
}
