import { adaptPreviewStatus, type PreviewStatus } from "./previewState";
import { parseApiFailure, type ApiFailure } from "./reviewState";
export type { PreviewError, PreviewState, PreviewStatus } from "./previewState";
export type { ApiFailure } from "./reviewState";

export interface Rate {
  num: number;
  den: number;
}

export interface Asset {
  id: string;
  name: string;
  width: number;
  height: number;
  frames: number;
  has_audio: boolean;
  cuts: number[];
}

export type TransitionKind = "fade" | "dissolve" | "wipe_left" | "wipe_right" | "slide_up";

export interface Transition {
  kind: TransitionKind;
  duration_frames: number;
}

export interface Clip {
  id: string;
  asset_id: string;
  in_frame: number;
  out_frame: number;
  start_frame: number;
  scale?: number;
  focus_x?: number;
  focus_y?: number;
  speed?: number;
  gain_db?: number;
  transition_in?: Transition | null;
}

export type OverlaySource =
  | { kind: "asset"; id: string; in_frame?: number }
  | { kind: "image"; id: string };

export type OverlayMode = "full" | "pip" | "split_left" | "split_right" | "split_top" | "split_bottom";

export interface Overlay {
  id?: string;
  track?: number;
  source: OverlaySource;
  start_frame: number;
  end_frame: number;
  mode?: OverlayMode;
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

export type CaptionStyle = "subtitle" | "title" | "callout";
export type CaptionPosition = "top" | "center" | "bottom";
export type CaptionColor = "white" | "yellow" | "cream" | "black";

export interface Caption {
  id?: string;
  start_frame: number;
  end_frame: number;
  text: string;
  style?: CaptionStyle;
  position?: CaptionPosition;
  color?: CaptionColor;
  size?: number;
  highlight?: string | null;
}

export type Canvas = "native" | "16:9" | "9:16" | "1:1" | "3:4" | "4:3";

export interface TranscriptWord {
  word: string;
  start_ms: number;
  end_ms: number;
  start_frame: number;
  end_frame: number;
}

export interface TranscriptSegment {
  id: number;
  start_ms: number;
  end_ms: number;
  start_frame: number;
  end_frame: number;
  text: string;
  words?: TranscriptWord[];
}

export interface Transcript {
  engine: string;
  language?: string | null;
  duration_ms: number;
  segments: TranscriptSegment[];
}

export interface Revision {
  id: string;
  number: number;
  parent: string | null;
  turn_id: string;
  frames: number;
  focus_frame: number;
  width: number;
  height: number;
  rate: Rate;
  clips: Clip[];
  mix: Mix;
  overlays?: Overlay[];
  captions?: Caption[];
}

export interface Mix {
  source_gain_db: number;
  duck_music: boolean;
  cues: SoundCue[];
}

export interface SoundCue {
  sound_id: string;
  role: "music" | "effect" | "ambience";
  at_ms: number;
  in_ms: number;
  sync_ms: number;
  duration_ms: number;
  gain_db: number;
  fade_in_ms: number;
  fade_out_ms: number;
}

export interface Credit {
  id: string;
  creator: string;
  page: string;
  license: string;
  version: string;
  license_url: string;
  source: string;
}

export interface Sound {
  id: string;
  name: string;
  turn_id: string | null;
  credit: Credit | null;
  synth: object | null;
  analysis: {
    duration_ms: number;
    lufs: number | null;
    true_peak_db: number | null;
    strongest_ms: number;
    rms_db: number[];
  };
}

export type Background = { kind: "source" | "timeline"; id: string; frame: number } | { kind: "image"; id: string };
export interface Design {
  background: Background;
  ratio: "16:9" | "9:16" | "3:4" | "1:1";
  title: string;
  subtitle: string;
  font: "sans" | "serif";
  color: "white" | "cream" | "black";
  position: number;
  size: number;
  zoom: number;
  focus_x: number;
  focus_y: number;
}

export interface Cover {
  id: string;
  number: number;
  turn_id: string | null;
  design: Design;
}

export type LibraryTab = "video" | "audio" | "cover";
export type UpdateProject = (path: string, data: object, signal?: AbortSignal) => Promise<Project | null>;

export type Selection = {
  start_frame: number;
  end_frame: number;
} & ({ asset_id: string } | ({ revision_id: string } & (
  | { clip_id: string | null } | { caption_id: string } | { overlay_id: string }
)));

export type EditAction = "remove_caption" | "remove_overlay" | "append" | "remove_range" | "keep_range";

export interface TimelinePreview {
  frames: number[];
  thumbnails: string[];
  peaks: number[];
}

type RunStatus = "running" | "done" | "failed" | "stopped";

export interface TurnUsage {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  total_tokens: number;
  cost_usd?: number | null;
}

export interface Turn {
  id: string;
  user: string;
  model: string | null;
  reply: string;
  selection: Selection | null;
  cover?: Design;
  mix_draft?: { revision_id: string; mix: Mix };
  status: RunStatus;
  steps: { id: string; tool: string; status: RunStatus; summary: string; detail?: string }[];
  revision: string | null;
  notice: string | null;
  usage?: TurnUsage | null;
}

interface ProjectIdentity {
  id: string;
  name: string;
  created_at: number;
}

export interface Entry extends ProjectIdentity {
  cover_id: string | null;
  cover_asset: string | null;
  asset_count: number;
  version_count: number;
  workspace_dir?: string | null;
}

export function projectEntry(project: Project): Entry {
  return {
    id: project.id, name: project.name, created_at: project.created_at,
    cover_id: project.covers.at(-1)?.id ?? null,
    cover_asset: project.assets[0]?.id ?? null,
    asset_count: project.assets.length + project.artwork.length + project.sounds.length,
    version_count: project.revisions.length,
    workspace_dir: project.workspace_dir ?? null,
  };
}

export function folderBasename(raw?: string | null): string {
  if (!raw) return "";
  const trimmed = raw.replace(/[\\/]+$/, "");
  const idx = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  return idx >= 0 ? trimmed.slice(idx + 1) || trimmed : trimmed;
}

export interface DirListing {
  current: string;
  parent: string | null;
  roots: { label: string; path: string }[];
  dirs: { name: string; path: string; media_count: number }[];
  counts: { videos: number; sounds: number; images: number; docs: number };
}

export interface WorkspaceSyncResponse {
  project: Project;
  summary: {
    workspace_dir: string;
    added_videos: number;
    added_sounds: number;
    added_images: number;
    total_docs: number;
    skipped_errors: string[];
  } | null;
}

export interface Project extends ProjectIdentity {
  rate: Rate | null;
  assets: Asset[];
  revisions: Revision[];
  current: string | null;
  previews?: Record<string, PreviewStatus>;
  turns: Turn[];
  covers: Cover[];
  artwork: { id: string; name: string; model: string | null; width: number; height: number }[];
  sounds: Sound[];
  workspace_dir?: string | null;
  workspace_files?: string[];
  workspace_issues?: string[];
}

export interface Health {
  max_captions: number;
  runtime?: "pi" | "responses";
  model: string;
  pi_provider?: string;
  thinking_level?: string;
  model_ready: boolean;
  model_origin: string;
  image_model: string;
  engines: { filmcraft: boolean; ffmpeg: boolean; ffprobe: boolean };
}

export interface PiModel {
  id: string;
  name: string;
  provider: string;
  reasoning: boolean;
  input: string[];
  thinking_levels: string[];
}

export interface ModelCatalog {
  runtime: "pi" | "responses";
  provider: string | null;
  model: string;
  thinking_level: string | null;
  thinking_levels: string[];
  models: PiModel[];
}

export async function requestResponse(path: string, body?: object, signal?: AbortSignal): Promise<Response> {
  const headers: Record<string, string> = {};
  const init: RequestInit = { headers, signal };
  if (body !== undefined) {
    init.method = "POST";
    headers["X-Cutline-Client"] = "local";
    if (body instanceof FormData) {
      init.body = body;
    } else {
      headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(body);
    }
  }
  const response = await fetch(path, init);
  if (!response.ok) {
    const details = await response.json().catch(() => null);
    throw new Error(details?.error || `请求失败（${response.status}）`);
  }
  return response;
}

export async function request<T>(path: string, body?: object, signal?: AbortSignal): Promise<T> {
  const text = await (await requestResponse(path, body, signal)).text();
  return text ? JSON.parse(text) as T : undefined as T;
}

export type CaptionSaveResult =
  | { ok: true; project: Project }
  | { ok: false; failure: ApiFailure };

export class ApiRequestError extends Error {
  failure: ApiFailure;
  constructor(failure: ApiFailure) {
    super(failure.message);
    this.name = "ApiRequestError";
    this.failure = failure;
  }
}

export function apiFailureFrom(reason: unknown): ApiFailure {
  if (reason instanceof ApiRequestError) return reason.failure;
  return parseApiFailure(0, reason instanceof Error ? reason.message : "");
}

/**
 * Structured JSON request used by C07 review/protection/manual-caption calls.
 * Keeps legacy `request()` untouched while preserving C03/C05 error envelopes
 * and fixed local-client headers on writes.
 */
export async function requestJson<T>(path: string, body?: object, signal?: AbortSignal): Promise<T> {
  const headers: Record<string, string> = {};
  const init: RequestInit = { headers, signal };
  if (body !== undefined) {
    init.method = "POST";
    headers["X-Cutline-Client"] = "local";
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  let response: Response;
  try {
    response = await fetch(path, init);
  } catch (reason) {
    if (signal?.aborted) throw reason;
    throw new ApiRequestError(parseApiFailure(0, reason instanceof Error ? reason.message : ""));
  }
  const text = await response.text().catch(() => "");
  if (!response.ok) throw new ApiRequestError(parseApiFailure(response.status, text));
  if (!text) return undefined as T;
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new ApiRequestError({
      code: "invalid_response",
      message: "服务器返回了无法识别的数据，请重试",
      retryable: true,
      status: response.status,
    });
  }
}

export const projectPath = (id: string) => `/api/projects/${id}`;
export const moviePath = (project: string, version: string) => `${projectPath(project)}/versions/${version}/video`;
export const previewStatusPath = (project: string, version: string) => `${projectPath(project)}/versions/${version}/preview`;
export const fcpxmlPath = (project: string, version: string) => `${projectPath(project)}/versions/${version}/fcpxml`;
export const srtPath = (project: string, version: string) => `${projectPath(project)}/versions/${version}/srt`;
export const posterPath = (project: string, version: string) => `${projectPath(project)}/versions/${version}/poster`;
export const assetPath = (project: string, asset: string) => `${projectPath(project)}/assets/${asset}`;
export const transcriptPath = (project: string, asset: string) => `${assetPath(project, asset)}/transcript`;
export const coverPath = (project: string, cover: string) => `${projectPath(project)}/covers/${cover}`;

export async function fetchPreviewStatus(project: string, version: string, signal?: AbortSignal): Promise<PreviewStatus> {
  const raw = await request<unknown>(previewStatusPath(project, version), undefined, signal);
  return adaptPreviewStatus(raw);
}

export function clipDuration(clip: Clip) {
  const src = clip.out_frame - clip.in_frame;
  const speed = clip.speed ?? 1;
  return Math.abs(speed - 1) < 1e-4 ? src : Math.max(1, Math.round(src / speed));
}

export function clipEnd(clip: Clip) {
  return clip.start_frame + clipDuration(clip);
}

// Match the same occurrence of a source frame across trims, splits, moves and speed changes.
// For a deleted frame use the closest surviving frame, or the nearest timeline time if the asset is gone.
export function comparisonFrame(from: Revision, to: Revision, frame: number) {
  const origin = from.clips.find(c => c.start_frame <= frame && frame < clipEnd(c));
  const fallback = Math.min(to.frames - 1, Math.max(0, frame));
  if (!origin) return fallback;
  const src = Math.min(origin.out_frame - 1, origin.in_frame + (frame - origin.start_frame) * (origin.speed ?? 1));
  let best = fallback;
  let distance = Infinity;
  let same = false;
  for (const clip of to.clips) {
    if (clip.asset_id !== origin.asset_id) continue;
    const at = Math.max(clip.in_frame, Math.min(clip.out_frame - 1, src));
    const delta = Math.abs(at - src);
    const mapped = Math.min(clipEnd(clip) - 1, clip.start_frame + Math.round((at - clip.in_frame) / (clip.speed ?? 1)));
    const exact = clip.id === origin.id;
    if (delta < distance || (delta === distance && (exact !== same ? exact : Math.abs(mapped - frame) < Math.abs(best - frame)))) {
      best = mapped;
      same = exact;
      distance = delta;
    }
  }
  return best;
}

export function stamp(frames: number, rate: Rate, precise = false) {
  const ms = Math.floor(frames * rate.den * 1000 / rate.num);
  const seconds = String(Math.floor(ms / 1000) % 60).padStart(2, "0");
  const minutes = String(Math.floor(ms / 60_000)).padStart(2, "0");
  return `${minutes}:${seconds}${precise ? `.${String(ms % 1000).padStart(3, "0")}` : ""}`;
}
