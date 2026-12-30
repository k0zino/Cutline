import type { Asset, Rate, Revision, Selection } from "./api";
import { stamp } from "./timing.ts";

export interface ShotProject {
  rate: Rate | null;
  assets: readonly Pick<Asset, "id" | "name" | "frames">[];
  revisions: readonly Pick<Revision, "id" | "number" | "frames" | "rate">[];
}

export type ShotLinkTarget =
  | { source: "asset"; index: number; startFrame: number; endFrame: number }
  | { source: "revision"; number: number; startFrame: number; endFrame: number };

export interface ResolvedShotLink {
  source: ShotLinkTarget["source"];
  identifier: string;
  label: string;
  timecode: string;
  title: string;
  selection: Selection;
}

// Canonical, strict marker form: #cutline:a1:12-36 or #cutline:v2:90-120.
// Identifiers start at 1, frames are non-negative integers; right end is exclusive.
const SHOT_LINK_PATTERN = /^#cutline:(?:a([1-9]\d*)|v([1-9]\d*)):(0|[1-9]\d*)-(0|[1-9]\d*)$/;

function parseInteger(raw: string): number | null {
  const value = Number(raw);
  return Number.isSafeInteger(value) ? value : null;
}

export function parseShotLink(href: unknown): ShotLinkTarget | null {
  if (typeof href !== "string") return null;
  const match = SHOT_LINK_PATTERN.exec(href);
  if (!match) return null;
  const startFrame = parseInteger(match[3]);
  const endFrame = parseInteger(match[4]);
  if (startFrame === null || endFrame === null || endFrame <= startFrame) return null;

  if (match[1] !== undefined) {
    const index = parseInteger(match[1]);
    if (index === null) return null;
    return { source: "asset", index, startFrame, endFrame };
  }
  const number = parseInteger(match[2]);
  if (number === null) return null;
  return { source: "revision", number, startFrame, endFrame };
}

export function shotTimecode(startFrame: number, endFrame: number, rate: Rate | null): string {
  if (!rate || !Number.isFinite(rate.num) || !Number.isFinite(rate.den) || rate.num <= 0 || rate.den <= 0) {
    return `第 ${startFrame}–${endFrame} 帧`;
  }
  return `${stamp(startFrame, rate, true)}–${stamp(endFrame, rate, true)}`;
}

export function resolveShotLink(project: ShotProject, href: unknown): ResolvedShotLink | null {
  const target = parseShotLink(href);
  if (!target) return null;

  const media = target.source === "asset" ? project.assets[target.index - 1]
    : project.revisions.find(item => item.number === target.number);
  if (!media || !Number.isSafeInteger(media.frames) || target.endFrame > media.frames) return null;
  const identifier = target.source === "asset" ? `a${target.index}` : `v${target.number}`;
  const label = "name" in media ? media.name || "原始素材" : `第 ${media.number} 版`;
  const timecode = shotTimecode(target.startFrame, target.endFrame, "rate" in media ? media.rate : project.rate);
  const range = { start_frame: target.startFrame, end_frame: target.endFrame };
  return {
    source: target.source, identifier, label, timecode,
    title: `${label} · ${identifier} · ${timecode}`,
    selection: target.source === "asset" ? { ...range, asset_id: media.id }
      : { ...range, revision_id: media.id, clip_id: null },
  };
}

export function collectTurnSelections<T>(
  primary: T | null | undefined,
  additional?: readonly (T | null | undefined)[] | null,
): T[] {
  return [primary, ...(additional ?? [])].filter((item): item is T => item != null);
}
