// Deterministic, client-side revision change summary derived only from the
// data already present in Project.revisions. No fake diff data is invented.

export interface RevisionSummaryRate {
  num?: number;
  den?: number;
}

export interface RevisionSummaryTransition {
  kind?: string;
  duration_frames?: number;
}

export interface RevisionSummaryClip {
  id?: string;
  asset_id?: string;
  in_frame?: number;
  out_frame?: number;
  start_frame?: number;
  scale?: number;
  focus_x?: number;
  focus_y?: number;
  speed?: number;
  gain_db?: number;
  transition_in?: RevisionSummaryTransition | null;
}

export interface RevisionSummaryCaption {
  id?: string;
  start_frame?: number;
  end_frame?: number;
  transcript_asset?: string | null;
  text?: string;
  style?: string;
  position?: string;
  color?: string;
  size?: number;
  highlight?: string | null;
}

export interface RevisionSummaryOverlay {
  id?: string;
  track?: number;
  source?: unknown;
  start_frame?: number;
  end_frame?: number;
  mode?: string;
  x?: number;
  y?: number;
  width_pct?: number;
  opacity?: number;
  fade_frames?: number;
  scale?: number;
  focus_x?: number;
  focus_y?: number;
  speed?: number;
  gain_db?: number;
}

export interface RevisionSummaryCue {
  role?: string;
  sound_id?: string;
  at_ms?: number;
  in_ms?: number;
  sync_ms?: number;
  duration_ms?: number;
  gain_db?: number;
  fade_in_ms?: number;
  fade_out_ms?: number;
}

export interface RevisionSummaryInput {
  id: string;
  number: number;
  parent?: string | null;
  frames: number;
  width?: number;
  height?: number;
  rate?: RevisionSummaryRate | null;
  clips?: RevisionSummaryClip[] | null;
  mix?: {
    source_gain_db?: number;
    duck_music?: boolean;
    cues?: RevisionSummaryCue[] | null;
  } | null;
  overlays?: RevisionSummaryOverlay[] | null;
  captions?: RevisionSummaryCaption[] | null;
}

export type RevisionSummaryStatus = "empty" | "first" | "missing_parent" | "unchanged" | "changed";

export interface RevisionSummary {
  status: RevisionSummaryStatus;
  heading: string;
  note: string;
  items: string[];
  instruction?: string;
  parentNumber?: number;
}

const SUMMARY_INSTRUCTION_LIMIT = 160;

function cleanText(raw: unknown, limit: number): string | undefined {
  if (typeof raw !== "string") return undefined;
  const text = raw.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim();
  if (!text) return undefined;
  const points = Array.from(text);
  return points.length > limit ? `${points.slice(0, Math.max(0, limit - 1)).join("")}…` : text;
}

function framesOf(revision: RevisionSummaryInput): number {
  return Number.isFinite(revision.frames) ? Math.max(0, Math.round(revision.frames)) : 0;
}

function durationSeconds(revision: RevisionSummaryInput): number | null {
  const rate = revision.rate;
  if (!rate || !Number.isFinite(rate.num) || !Number.isFinite(rate.den)
    || !rate.num || !rate.den || rate.num <= 0 || rate.den <= 0) return null;
  return framesOf(revision) * rate.den / rate.num;
}

function formatDuration(seconds: number): string {
  if (seconds < 60) return `${seconds.toFixed(2)} 秒`;
  const minutes = Math.floor(seconds / 60);
  const rest = seconds - minutes * 60;
  return `${minutes} 分 ${rest.toFixed(1)} 秒`;
}

function rateValue(rate: RevisionSummaryRate | null | undefined): number | null {
  if (!rate || !Number.isFinite(rate.num) || !Number.isFinite(rate.den)
    || !rate.num || !rate.den || rate.num <= 0 || rate.den <= 0) return null;
  return rate.num / rate.den;
}

function rateLabel(rate: RevisionSummaryRate | null | undefined): string {
  const value = rateValue(rate);
  if (value === null) return "未知帧率";
  return Number.isInteger(value) ? `${value} fps` : `${Number(value.toFixed(2))} fps`;
}

function sameRate(a: RevisionSummaryInput, b: RevisionSummaryInput): boolean {
  const left = rateValue(a.rate);
  const right = rateValue(b.rate);
  if (left === null && right === null) return true;
  if (left === null || right === null) return false;
  return Math.abs(left - right) < 1e-6;
}

function formatNumber(value: number, digits = 1): string {
  const rounded = Number(value.toFixed(digits));
  return String(Object.is(rounded, -0) ? 0 : rounded);
}

function formatDb(value: number): string {
  return `${formatNumber(value, 1)} dB`;
}

function arraysEqual(a: unknown, b: unknown): boolean {
  return JSON.stringify(a ?? null) === JSON.stringify(b ?? null);
}

function countItem(label: string, before: number, after: number, unit: string): string | null {
  if (before === after) return null;
  const delta = after - before;
  return `${label}：${before} → ${after}（${delta > 0 ? "新增" : "减少"} ${Math.abs(delta)} ${unit}）`;
}

function objectItems<T>(items: unknown): T[] {
  if (!Array.isArray(items)) return [];
  return items.filter((item): item is T => !!item && typeof item === "object" && !Array.isArray(item));
}

function mixOf(revision: RevisionSummaryInput): NonNullable<RevisionSummaryInput["mix"]> | null {
  const mix = revision.mix;
  return mix && typeof mix === "object" && !Array.isArray(mix) ? mix : null;
}

function clipsOf(revision: RevisionSummaryInput): RevisionSummaryClip[] {
  return objectItems<RevisionSummaryClip>(revision.clips);
}

function captionsOf(revision: RevisionSummaryInput): RevisionSummaryCaption[] {
  return objectItems<RevisionSummaryCaption>(revision.captions);
}

function overlaysOf(revision: RevisionSummaryInput): RevisionSummaryOverlay[] {
  return objectItems<RevisionSummaryOverlay>(revision.overlays);
}

function cuesOf(revision: RevisionSummaryInput): RevisionSummaryCue[] {
  return objectItems<RevisionSummaryCue>(mixOf(revision)?.cues);
}

function indexedById<T extends { id?: string }>(items: T[]): Map<string, T> {
  const map = new Map<string, T>();
  for (const item of items) {
    if (typeof item.id === "string" && item.id) map.set(item.id, item);
  }
  return map;
}

function clipChanged(left: RevisionSummaryClip, right: RevisionSummaryClip): {
  speed: boolean;
  gain: boolean;
  framing: boolean;
} {
  const speed = Math.abs((left.speed ?? 1) - (right.speed ?? 1)) > 1e-4;
  const gain = Math.abs((left.gain_db ?? 0) - (right.gain_db ?? 0)) > 0.05;
  const framing = Math.abs((left.scale ?? 1) - (right.scale ?? 1)) > 1e-4
    || Math.abs((left.focus_x ?? 50) - (right.focus_x ?? 50)) > 1e-4
    || Math.abs((left.focus_y ?? 50) - (right.focus_y ?? 50)) > 1e-4
    || !arraysEqual(left.transition_in ?? null, right.transition_in ?? null);
  return { speed, gain, framing };
}

function captionChanged(left: RevisionSummaryCaption, right: RevisionSummaryCaption): {
  content: boolean;
  timing: boolean;
  source: boolean;
} {
  return {
    content: (left.text ?? "") !== (right.text ?? "")
      || (left.style ?? "subtitle") !== (right.style ?? "subtitle")
      || (left.position ?? "bottom") !== (right.position ?? "bottom")
      || (left.color ?? "white") !== (right.color ?? "white")
      || (left.size ?? 100) !== (right.size ?? 100)
      || (left.highlight ?? null) !== (right.highlight ?? null),
    timing: (left.start_frame ?? null) !== (right.start_frame ?? null)
      || (left.end_frame ?? null) !== (right.end_frame ?? null),
    source: (left.transcript_asset ?? null) !== (right.transcript_asset ?? null),
  };
}

function roleCounts(cues: RevisionSummaryCue[]): { music: number; effect: number; ambience: number } {
  const counts = { music: 0, effect: 0, ambience: 0 };
  for (const cue of cues) {
    if (cue.role === "music") counts.music += 1;
    else if (cue.role === "effect") counts.effect += 1;
    else if (cue.role === "ambience") counts.ambience += 1;
  }
  return counts;
}

function overlaySignature(overlay: RevisionSummaryOverlay): string {
  return JSON.stringify([
    overlay.track ?? 1,
    overlay.source ?? null,
    overlay.start_frame ?? null,
    overlay.end_frame ?? null,
    overlay.mode ?? "full",
    overlay.x ?? 72,
    overlay.y ?? 8,
    overlay.width_pct ?? 24,
    overlay.opacity ?? 100,
    overlay.fade_frames ?? 0,
    overlay.scale ?? 1,
    overlay.focus_x ?? 50,
    overlay.focus_y ?? 50,
    overlay.speed ?? 1,
    overlay.gain_db ?? -96,
  ]);
}

function cueSignature(cue: RevisionSummaryCue): string {
  return JSON.stringify([
    cue.role ?? "",
    cue.sound_id ?? "",
    cue.at_ms ?? 0,
    cue.in_ms ?? 0,
    cue.sync_ms ?? 0,
    cue.duration_ms ?? 0,
    cue.gain_db ?? 0,
    cue.fade_in_ms ?? 0,
    cue.fade_out_ms ?? 0,
  ]);
}

function baselineLine(revision: RevisionSummaryInput): string {
  const frames = framesOf(revision);
  const seconds = durationSeconds(revision);
  const duration = seconds === null ? "" : `（${formatDuration(seconds)}）`;
  const clips = clipsOf(revision).length;
  const captions = captionsOf(revision).length;
  const overlays = overlaysOf(revision).length;
  const cues = cuesOf(revision).length;
  return `当前版本：${frames} 帧${duration}、${clips} 个片段、${captions} 条字幕、${overlays} 个叠画、${cues} 段混音。`;
}

export function summarizeRevisionChanges(
  revisions: readonly RevisionSummaryInput[] | null | undefined,
  revision: RevisionSummaryInput | null | undefined,
  instruction?: string | null,
): RevisionSummary {
  const cleanInstruction = cleanText(instruction, SUMMARY_INSTRUCTION_LIMIT);
  const withInstruction = (summary: RevisionSummary): RevisionSummary =>
    cleanInstruction ? { ...summary, instruction: cleanInstruction } : summary;

  if (!revision) {
    return withInstruction({
      status: "empty",
      heading: "变更摘要",
      note: "尚无剪辑版本，暂无可比较的变更。",
      items: [],
    });
  }

  const list = Array.isArray(revisions)
    ? revisions.filter((item): item is RevisionSummaryInput =>
      !!item && typeof item === "object" && !Array.isArray(item))
    : [];
  const selfParent = !!revision.parent && revision.parent === revision.id;
  const explicitParent = revision.parent && !selfParent ? revision.parent : null;
  let parent: RevisionSummaryInput | undefined;
  if (explicitParent) {
    parent = list.find((item) => item.id === explicitParent
      && item.id !== revision.id && item.number !== revision.number);
  } else if (revision.number > 1) {
    parent = [...list]
      .filter((item) => item.id !== revision.id && item.number < revision.number)
      .sort((a, b) => b.number - a.number)[0];
  }

  if (!parent) {
    const isFirst = !explicitParent && !selfParent && revision.number <= 1;
    return withInstruction({
      status: isFirst ? "first" : "missing_parent",
      heading: `第 ${revision.number} 版`,
      note: isFirst
        ? "首个版本，暂无上一版可对比。"
        : "未找到上一版记录，无法生成差异对比；以下为当前版本概况。",
      items: [baselineLine(revision)],
    });
  }

  const items: string[] = [];
  const beforeFrames = framesOf(parent);
  const afterFrames = framesOf(revision);
  const beforeSeconds = durationSeconds(parent);
  const afterSeconds = durationSeconds(revision);
  const ratesMatch = sameRate(parent, revision);

  if (beforeFrames !== afterFrames) {
    const frameDelta = afterFrames - beforeFrames;
    if (beforeSeconds !== null && afterSeconds !== null) {
      const secondDelta = afterSeconds - beforeSeconds;
      const trend = Math.abs(secondDelta) < 0.005
        ? `帧数${frameDelta > 0 ? "增加" : "减少"} ${Math.abs(frameDelta)} 帧`
        : `${secondDelta < 0 ? "缩短" : "增加"} ${formatDuration(Math.abs(secondDelta))}`;
      items.push(`时长：${beforeFrames} → ${afterFrames} 帧（${formatDuration(beforeSeconds)} → ${formatDuration(afterSeconds)}，${trend}）`);
    } else {
      items.push(`时长：${beforeFrames} → ${afterFrames} 帧（${frameDelta > 0 ? "增加" : "减少"} ${Math.abs(frameDelta)} 帧）`);
    }
  } else if (!ratesMatch && beforeSeconds !== null && afterSeconds !== null
    && Math.abs(afterSeconds - beforeSeconds) > 0.005) {
    const delta = afterSeconds - beforeSeconds;
    items.push(`时长：${formatDuration(beforeSeconds)} → ${formatDuration(afterSeconds)}（${delta < 0 ? "缩短" : "增加"} ${formatDuration(Math.abs(delta))}）`);
  }

  const beforeContrast = `${parent.width ?? "?"}×${parent.height ?? "?"}`;
  const afterContrast = `${revision.width ?? "?"}×${revision.height ?? "?"}`;
  if ((parent.width !== undefined || parent.height !== undefined
      || revision.width !== undefined || revision.height !== undefined)
    && beforeContrast !== afterContrast) {
    items.push(`画幅：${beforeContrast} → ${afterContrast}`);
  }

  if (!ratesMatch) {
    items.push(`帧率：${rateLabel(parent.rate)} → ${rateLabel(revision.rate)}`);
  }

  const beforeClips = clipsOf(parent);
  const afterClips = clipsOf(revision);
  const clipCount = countItem("片段", beforeClips.length, afterClips.length, "个");
  if (clipCount) items.push(clipCount);

  const beforeClipMap = indexedById(beforeClips);
  const afterClipMap = indexedById(afterClips);
  let arrangementChanges = 0;
  let matchedClips = 0;
  let speedChanges = 0;
  let gainChanges = 0;
  let framingChanges = 0;
  for (const [id, clip] of afterClipMap) {
    const previous = beforeClipMap.get(id);
    if (!previous) continue;
    matchedClips += 1;
    if ((previous.asset_id ?? "") !== (clip.asset_id ?? "")
      || previous.in_frame !== clip.in_frame
      || previous.out_frame !== clip.out_frame
      || previous.start_frame !== clip.start_frame) {
      arrangementChanges += 1;
    }
    const changed = clipChanged(previous, clip);
    if (changed.speed) speedChanges += 1;
    if (changed.gain) gainChanges += 1;
    if (changed.framing) framingChanges += 1;
  }
  if (beforeClips.length === afterClips.length && beforeClips.length > 0) {
    if (beforeClipMap.size === 0 && afterClipMap.size === 0) {
      if (!arraysEqual(beforeClips, afterClips)) arrangementChanges += 1;
    } else if (matchedClips < afterClips.length) {
      arrangementChanges += afterClips.length - matchedClips;
    }
  }
  if (arrangementChanges > 0) items.push(`片段编排：${arrangementChanges} 处调整`);
  if (speedChanges > 0) items.push(`片段速度：${speedChanges} 处调整`);
  if (gainChanges > 0) items.push(`片段音量：${gainChanges} 处调整`);
  if (framingChanges > 0) items.push(`画面构图/转场：${framingChanges} 处调整`);

  const beforeCaptions = captionsOf(parent);
  const afterCaptions = captionsOf(revision);
  const captionCount = countItem("字幕", beforeCaptions.length, afterCaptions.length, "条");
  if (captionCount) items.push(captionCount);
  const beforeCaptionMap = indexedById(beforeCaptions);
  const afterCaptionMap = indexedById(afterCaptions);
  let captionContentEdits = 0;
  let captionTimingEdits = 0;
  let captionSourceEdits = 0;
  let matchedCaptions = 0;
  const countCaptionChange = (left: RevisionSummaryCaption, right: RevisionSummaryCaption) => {
    const changed = captionChanged(left, right);
    if (changed.content) captionContentEdits += 1;
    if (changed.timing) captionTimingEdits += 1;
    if (changed.source) captionSourceEdits += 1;
  };
  for (const [id, caption] of afterCaptionMap) {
    const previous = beforeCaptionMap.get(id);
    if (!previous) continue;
    matchedCaptions += 1;
    countCaptionChange(previous, caption);
  }
  if (beforeCaptions.length === afterCaptions.length && afterCaptions.length > 0) {
    if (beforeCaptionMap.size === 0 && afterCaptionMap.size === 0) {
      for (let index = 0; index < afterCaptions.length; index += 1) {
        countCaptionChange(beforeCaptions[index], afterCaptions[index]);
      }
    } else if (matchedCaptions < afterCaptions.length) {
      captionContentEdits += afterCaptions.length - matchedCaptions;
    }
  }
  if (captionContentEdits > 0) items.push(`字幕内容：${captionContentEdits} 条调整`);
  if (captionTimingEdits > 0) items.push(`字幕时间：${captionTimingEdits} 条调整`);
  if (captionSourceEdits > 0) items.push(`字幕来源：${captionSourceEdits} 条调整`);

  const beforeOverlays = overlaysOf(parent);
  const afterOverlays = overlaysOf(revision);
  const overlayCount = countItem("叠画", beforeOverlays.length, afterOverlays.length, "个");
  if (overlayCount) items.push(overlayCount);
  const beforeOverlayMap = indexedById(beforeOverlays);
  const afterOverlayMap = indexedById(afterOverlays);
  let overlayChanges = 0;
  let matchedOverlays = 0;
  for (const [id, overlay] of afterOverlayMap) {
    const previous = beforeOverlayMap.get(id);
    if (!previous) continue;
    matchedOverlays += 1;
    if (overlaySignature(previous) !== overlaySignature(overlay)) overlayChanges += 1;
  }
  if (beforeOverlays.length === afterOverlays.length && afterOverlays.length > 0) {
    if (beforeOverlayMap.size === 0 && afterOverlayMap.size === 0) {
      for (let index = 0; index < afterOverlays.length; index += 1) {
        if (overlaySignature(beforeOverlays[index]) !== overlaySignature(afterOverlays[index])) overlayChanges += 1;
      }
    } else if (matchedOverlays < afterOverlays.length) {
      overlayChanges += afterOverlays.length - matchedOverlays;
    }
  }
  if (overlayChanges > 0) items.push(`叠画参数：${overlayChanges} 处调整`);

  const beforeCues = cuesOf(parent);
  const afterCues = cuesOf(revision);
  const cueCount = countItem("混音片段", beforeCues.length, afterCues.length, "段");
  if (cueCount) {
    items.push(cueCount);
  } else if (beforeCues.length > 0) {
    const beforeRoles = roleCounts(beforeCues);
    const afterRoles = roleCounts(afterCues);
    if (!arraysEqual(beforeRoles, afterRoles)) {
      items.push(`混音构成：音乐 ${beforeRoles.music} → ${afterRoles.music}、音效 ${beforeRoles.effect} → ${afterRoles.effect}、环境声 ${beforeRoles.ambience} → ${afterRoles.ambience}`);
    }
    let cueEdits = 0;
    for (let index = 0; index < afterCues.length; index += 1) {
      if (cueSignature(beforeCues[index]) !== cueSignature(afterCues[index])) cueEdits += 1;
    }
    if (cueEdits > 0) items.push(`混音参数：${cueEdits} 段调整`);
  }

  const beforeMix = mixOf(parent);
  const afterMix = mixOf(revision);
  const beforeSourceGain = beforeMix?.source_gain_db ?? 0;
  const afterSourceGain = afterMix?.source_gain_db ?? 0;
  if (Math.abs(beforeSourceGain - afterSourceGain) > 0.05) {
    items.push(`原声音量：${formatDb(beforeSourceGain)} → ${formatDb(afterSourceGain)}`);
  }

  const beforeDuck = beforeMix?.duck_music ?? false;
  const afterDuck = afterMix?.duck_music ?? false;
  if (beforeDuck !== afterDuck) {
    items.push(`自动压低音乐：${beforeDuck ? "开启" : "关闭"} → ${afterDuck ? "开启" : "关闭"}`);
  }

  if (items.length === 0) {
    return withInstruction({
      status: "unchanged",
      heading: `第 ${revision.number} 版相对第 ${parent.number} 版`,
      note: "与上一版一致，未检测到帧数、片段、字幕、叠画或混音参数变化。",
      items: [],
      parentNumber: parent.number,
    });
  }

  return withInstruction({
    status: "changed",
    heading: `第 ${revision.number} 版相对第 ${parent.number} 版`,
    note: "",
    items,
    parentNumber: parent.number,
  });
}
