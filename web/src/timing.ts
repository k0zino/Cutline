import type { Clip, Rate } from "./api";

export function clipDuration(clip: Clip) {
  const src = clip.out_frame - clip.in_frame;
  const speed = clip.speed ?? 1;
  return Math.abs(speed - 1) < 1e-4 ? src : Math.max(1, Math.round(src / speed));
}

export function clipEnd(clip: Clip) {
  return clip.start_frame + clipDuration(clip);
}

export function stamp(frames: number, rate: Rate, precise = false) {
  const ms = Math.floor(frames * rate.den * 1000 / rate.num);
  const seconds = String(Math.floor(ms / 1000) % 60).padStart(2, "0");
  const minutes = String(Math.floor(ms / 60_000)).padStart(2, "0");
  return `${minutes}:${seconds}${precise ? `.${String(ms % 1000).padStart(3, "0")}` : ""}`;
}
