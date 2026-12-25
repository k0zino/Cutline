import { memo, useEffect, useMemo, useRef, useState, type PointerEvent } from "react";
import { clipEnd, projectPath, request, stamp, type Asset, type Canvas, type Clip, type EditAction, type Rate, type Revision, type Selection, type Sound, type TimelinePreview } from "./api";
import { Icon, IconButton } from "./Icon";

export function previewKey(event: KeyboardEvent) {
  if (event.defaultPrevented || event.ctrlKey || event.metaKey || event.altKey || event.isComposing) return false;
  if (document.querySelector("dialog[open], [role=menu]") || document.querySelector(".nav-scrim")?.getClientRects().length) return false;
  return !(event.target instanceof HTMLElement &&
    event.target.closest("textarea, input:not([type=range]), [contenteditable=true], [role=tablist], [role=separator]"));
}

interface Props {
  projectId: string;
  assets: Asset[];
  sounds?: Sound[];
  media: Revision | Asset;
  rate: Rate;
  playhead: number;
  selection: Selection | null;
  history: boolean;
  disabled: boolean;
  onSeek: (frame: number) => void;
  onPlay: (selection: Selection) => void;
  onSelect: (selection: Selection | null) => void;
  onEdit: (action: EditAction, selection: Selection) => void;
  onManualEdit?: (payload: Record<string, unknown>) => void;
  onCompose: () => void;
}

interface Segment {
  start: number;
  end: number;
  title: string;
  id: string | null;
  clip?: Clip;
}

type Span = [number, number];
type Edge = "in" | "out";
type Gesture = { x: number; pointer: number } & (
  | { kind: "select"; start: number }
  | { kind: Edge; original: Span; width: number }
);

// Out points are exclusive; the monitor shows the last frame inside the range.
function trim([start, end]: Span, edge: Edge, delta: number, total: number): Span {
  return edge === "in"
    ? [Math.max(0, Math.min(start + delta, end - 1)), end]
    : [start, Math.min(total, Math.max(end + delta, start + 1))];
}

function edgeFrame([start, end]: Span, edge: Edge) {
  return edge === "in" ? start : end - 1;
}

function segmentsOf(media: Revision | Asset, assets: Asset[]): Segment[] {
  if ("clips" in media) {
    return media.clips.map((clip) => ({
      start: clip.start_frame, end: clipEnd(clip), id: clip.id, clip,
      title: assets.find((asset) => asset.id === clip.asset_id)?.name ?? "片段",
    }));
  }
  return [0, ...media.cuts].map((start, index) => ({
    start, end: media.cuts[index] ?? media.frames, id: null, title: `镜头 ${index + 1}`,
  }));
}

function canvasOf(width: number, height: number): Canvas {
  if (width * 9 === height * 16) return "16:9";
  if (width * 16 === height * 9) return "9:16";
  if (width === height) return "1:1";
  if (width * 4 === height * 3) return "3:4";
  if (width * 3 === height * 4) return "4:3";
  return "native";
}

const transitionLabel: Record<string, string> = {
  fade: "黑场淡入", dissolve: "叠化", wipe_left: "左划", wipe_right: "右划", slide_up: "上推",
};
const overlayModeLabel: Record<string, string> = {
  full: "全屏", pip: "画中画", split_left: "左分屏", split_right: "右分屏", split_top: "上分屏", split_bottom: "下分屏",
};

function packLanes<T>(items: T[], span: (item: T) => [number, number], preferredTrack?: (item: T) => number): { track: number; items: T[] }[] {
  if (!items.length) return [];
  const indexed = items.map((item, idx) => ({ item, idx, bounds: span(item), desired: preferredTrack ? Math.max(1, preferredTrack(item)) : 1 }));
  indexed.sort((a, b) => (a.bounds[0] - b.bounds[0]) || (a.desired - b.desired) || (a.bounds[1] - b.bounds[1]) || (a.idx - b.idx));
  const ends = new Map<number, number>();
  const buckets = new Map<number, T[]>();
  for (const entry of indexed) {
    let lane = entry.desired;
    const [s, e] = entry.bounds;
    while ((ends.get(lane) ?? 0) > s) lane += 1;
    ends.set(lane, e);
    if (!buckets.has(lane)) buckets.set(lane, []);
    buckets.get(lane)!.push(entry.item);
  }
  return [...buckets.entries()].sort((a, b) => a[0] - b[0]).map(([track, list]) => ({ track, items: list }));
}

const emptyCaptions: never[] = [];

export function Timeline({ projectId, assets, sounds = [], media, rate, playhead, selection, history, disabled,
  onSeek, onPlay, onSelect, onEdit, onManualEdit, onCompose }: Props) {
  const total = media.frames;
  const source = !("clips" in media);
  const revision = source ? null : media;
  const segments = useMemo(() => segmentsOf(media, assets), [media, assets]);
  const kind = source ? "镜头" : "片段";
  const canSplit = !!revision && !history && revision.clips.some(c => c.start_frame < playhead && playhead < clipEnd(c));
  const overlays = revision?.overlays ?? [];
  const captions = revision?.captions ?? emptyCaptions;
  const cues = revision?.mix.cues ?? [];
  const totalMs = Math.max(1, Math.round(total * 1000 * rate.den / rate.num));
  const overlayTracks = useMemo(
    () => packLanes(overlays, (ov) => [ov.start_frame, ov.end_frame], (ov) => ov.track ?? 1).reverse(),
    [overlays],
  );
  const captionTracks = useMemo(
    () => packLanes(captions, (cap) => [cap.start_frame, cap.end_frame]),
    [captions],
  );
  const audioTracks = useMemo(
    () => packLanes(cues, (cue) => [cue.at_ms, cue.at_ms + cue.duration_ms]),
    [cues],
  );
  const hasPrimaryAudio = source
    ? media.has_audio
    : revision!.clips.some((c) => (c.gain_db ?? 0) > -95.9 && assets.find((a) => a.id === c.asset_id)?.has_audio);
  const visualTrackCount = 1 + overlayTracks.length;
  const audioTrackCount = (hasPrimaryAudio ? 1 : 0) + audioTracks.length;

  const previewPath = `${projectPath(projectId)}/timeline/${source ? "asset" : "version"}/${media.id}`;
  const [timelinePreview, setTimelinePreview] = useState<TimelinePreview | null>(null);
  useEffect(() => {
    let active = true;
    setTimelinePreview(null);
    const controller = new AbortController();
    void request<TimelinePreview>(previewPath, undefined, controller.signal).then((res) => {
      if (active) setTimelinePreview(res);
    }).catch(() => {
      if (active) setTimelinePreview({ frames: [], thumbnails: [], peaks: [] });
    });
    return () => { active = false; controller.abort(); };
  }, [previewPath]);
  const currentCanvas = canvasOf(media.width, media.height);
  const gesture = useRef<Gesture | null>(null);
  const [drag, setDrag] = useState<Span | null>(null);
  const [hover, setHover] = useState<number | null>(null);
  const [showList, setShowList] = useState<boolean | null>(null);
  const [room, setRoom] = useState(false);
  const timeline = useRef<HTMLElement>(null);
  const expanded = showList ?? room;
  const layer = selection && ("caption_id" in selection || "overlay_id" in selection) ? selection : null;
  const range: Span | null = drag ?? (selection && [selection.start_frame, selection.end_frame]);
  const whole = range && range[0] === 0 && range[1] === total;
  const pct = (frame: number) => `${frame * 100 / total}%`;

  const captionRows = useMemo(() => captionTracks.map(({ track, items }) => <div className="track-row" key={`cap-track-${track}`}>
        <span className="subtrack-label">{captionTracks.length > 1 ? `字幕 ${track}` : "字幕"}</span>
        <div className="subtrack-lane">
          {items.map((cap, idx) => <button key={cap.id ?? idx} type="button" className="subtrack-item caption"
            title={`${cap.text} · ${stamp(cap.start_frame, rate, true)} – ${stamp(cap.end_frame, rate, true)}`}
            style={{ left: pct(cap.start_frame), width: `max(4px, ${pct(cap.end_frame - cap.start_frame)})` }}
            aria-pressed={!!layer && "caption_id" in layer && layer.caption_id === cap.id}
            onClick={() => {
              if (!cap.id) return;
              onSelect({ revision_id: media.id, caption_id: cap.id, start_frame: cap.start_frame, end_frame: cap.end_frame });
              onSeek(cap.start_frame);
            }}>
            <span>{cap.text}</span>
          </button>)}
          <div className="subtrack-head" style={{ left: "var(--head)" }} />
        </div>
      </div>), [captionTracks, layer, media.id, rate, total, onSelect, onSeek]);

  function frameAt(event: { clientX: number; currentTarget: HTMLElement }) {
    const rect = event.currentTarget.getBoundingClientRect();
    return Math.max(0, Math.min(total - 1, Math.floor((event.clientX - rect.left) * total / rect.width)));
  }

  function dragTo(event: PointerEvent<HTMLElement>, state: Gesture) {
    if (state.kind === "select") {
      const frame = frameAt(event);
      const span: Span = [Math.min(state.start, frame), Math.max(state.start, frame) + 1];
      return { span, guide: frame, seek: frame };
    }
    // Anchor to the original edge, so grabbing the side of the handle never skips a frame.
    const delta = Math.round((event.clientX - state.x) * total / state.width);
    const span = trim(state.original, state.kind, delta, total);
    return { span, guide: state.kind === "in" ? span[0] : span[1], seek: edgeFrame(span, state.kind) };
  }

  function select(start: number, end: number, seek?: number) {
    const span = { start_frame: start, end_frame: end };
    const segment = segments.find((clip) => clip.start === start && end === clip.end);
    onSelect(source
      ? { ...span, asset_id: media.id }
      : { ...span, revision_id: media.id, clip_id: segment?.id ?? null });
    if (seek !== undefined) onSeek(seek);
  }

  function mark(inPoint: boolean) {
    if (inPoint) {
      select(playhead, selection && selection.end_frame > playhead ? selection.end_frame : total);
    } else {
      // O includes the displayed frame. All stored out points are exclusive.
      select(selection && selection.start_frame <= playhead ? selection.start_frame : 0, playhead + 1);
    }
  }

  // Keep the shot list within reach in tall panels, without displacing the viewer.
  useEffect(() => {
    const panel = timeline.current!.parentElement!;
    const observer = new ResizeObserver(([entry]) => {
      const { width, height } = entry.contentRect;
      setRoom(height - width * media.height / media.width > 500);
    });
    observer.observe(panel);
    return () => observer.disconnect();
  }, [media.height, media.width]);

  useEffect(() => {
    function handleKey(event: KeyboardEvent) {
      if (!previewKey(event) || document.fullscreenElement) return;
      if (gesture.current) {
        if (event.key === "Escape") cancelGesture();
        return;
      }
      switch (event.key.toLowerCase()) {
        case "i": mark(true); break;
        case "o": mark(false); break;
        case "escape": onSelect(null); break;
        default: return;
      }
      event.preventDefault();
    }
    window.addEventListener("keydown", handleKey);
    return () => window.removeEventListener("keydown", handleKey);
  });

  function cancelGesture() {
    gesture.current = null;
    setDrag(null);
    setHover(null);
  }

  const sourceGainDb = revision?.mix.source_gain_db ?? 0;
  const sourceMuted = sourceGainDb <= -95.9;

  return <section className="timeline" ref={timeline} aria-label={source ? "素材轨道" : "多轨时间线"}>
    <div className="timeline-header">
      <h2>{source ? "素材轨道" : "轨道"}</h2>
      <div className="track-pills" aria-label="轨道摘要">
        <span className="track-pill">{visualTrackCount} 画面轨</span>
        {captions.length > 0 && <span className="track-pill">{captions.length} 字幕</span>}
        {audioTrackCount > 0 && <span className="track-pill">{audioTrackCount} 音轨</span>}
        <span className="timeline-info">{segments.length} {kind} · {total} 帧</span>
      </div>
      {revision && !history && onManualEdit && <select className="canvas-select" aria-label="画幅比例"
        disabled={disabled} value={currentCanvas}
        onChange={(e) => onManualEdit({ action: "canvas", canvas: e.target.value })}>
        {currentCanvas === "native" && <option value="native">原始画幅</option>}
        <option value="16:9">16:9 横屏</option>
        <option value="9:16">9:16 竖屏</option>
        <option value="1:1">1:1 方形</option>
        <option value="3:4">3:4 竖版</option>
        <option value="4:3">4:3 传统</option>
      </select>}
      <button className="plain list-toggle" type="button" aria-expanded={expanded} aria-label={`${expanded ? "收起" : "展开"}${kind}`}
        onClick={() => {
          setShowList(!expanded);
          if (!expanded) requestAnimationFrame(() => timeline.current?.scrollIntoView({ block: "nearest" }));
        }}><Icon name="timeline" size={18} />{kind}列表<Icon name="down" size={12} /></button>
    </div>

    <div className="track-stack" aria-label="轨道视图" style={{ "--head": pct(playhead) } as React.CSSProperties}>
      <div className="track-row ruler-row" aria-hidden="true">
        <span className="subtrack-label time">f{playhead}</span>
        <div className="ruler time"
          onPointerDown={(event) => {
            if (event.button !== 0) return;
            event.currentTarget.setPointerCapture(event.pointerId);
            onSeek(frameAt(event));
          }}
          onPointerMove={(event) => {
            const frame = frameAt(event);
            if (event.pointerType === "mouse") setHover(frame);
            if (event.currentTarget.hasPointerCapture(event.pointerId)) onSeek(frame);
          }}
          onPointerLeave={() => setHover(null)}>
          <TimeScale total={total} rate={rate} />
        </div>
      </div>

      {captionRows}

      {overlayTracks.map(({ track, items }) => <div className="track-row" key={`ov-track-${track}`}>
        <span className="subtrack-label">画面 {track + 1}</span>
        <div className="subtrack-lane">
          {items.map((ov, idx) => {
            const baseLabel = overlayModeLabel[ov.mode ?? "full"] ?? "画面";
            const srcName = ov.source.kind === "asset"
              ? assets.find(a => a.id === ov.source.id)?.name
              : undefined;
            const hasAudio = (ov.gain_db ?? -96) > -95.9;
            const label = [baseLabel, srcName, hasAudio ? "含音" : ""].filter(Boolean).join(" · ");
            return <button key={ov.id ?? idx} type="button" className="subtrack-item overlay"
              title={`${label} · ${stamp(ov.start_frame, rate, true)} – ${stamp(ov.end_frame, rate, true)}`}
              style={{ left: pct(ov.start_frame), width: `max(4px, ${pct(ov.end_frame - ov.start_frame)})` }}
              aria-pressed={!!layer && "overlay_id" in layer && layer.overlay_id === ov.id}
              onClick={() => {
                if (!ov.id) return;
                onSelect({ revision_id: media.id, overlay_id: ov.id, start_frame: ov.start_frame, end_frame: ov.end_frame });
                onSeek(ov.start_frame);
              }}>
              <span>{label}</span>
            </button>;
          })}
          <div className="subtrack-head" style={{ left: pct(playhead) }} />
        </div>
      </div>)}

      <div className="track-row primary-row">
        <span className="subtrack-label primary-label">{source ? "画面" : "画面 1"}</span>
        <div className="track" role="group" aria-label={`${kind}轨，点击整段或拖动选区`}
          onPointerDown={(event) => {
            if (!event.isPrimary || event.button !== 0) return;
            const edge = event.target instanceof HTMLElement && event.target.dataset.edge;
            const point = { x: event.clientX, pointer: event.pointerId };
            event.currentTarget.setPointerCapture(event.pointerId);
            if (range && (edge === "in" || edge === "out")) {
              gesture.current = { ...point, kind: edge, original: range, width: event.currentTarget.getBoundingClientRect().width };
              setHover(null);
              onSeek(edgeFrame(range, edge));
            } else {
              const start = frameAt(event);
              gesture.current = { ...point, kind: "select", start };
              setDrag([start, start + 1]);
              onSeek(start);
            }
          }}
          onPointerMove={(event) => {
            const state = gesture.current;
            if (state?.pointer !== event.pointerId) {
              if (event.pointerType === "mouse") setHover(event.target === event.currentTarget ? frameAt(event) : null);
              return;
            }
            const { span, guide, seek } = dragTo(event, state);
            setDrag(span);
            setHover(guide);
            onSeek(seek);
          }}
          onPointerLeave={() => setHover(null)}
          onPointerCancel={cancelGesture}
          onLostPointerCapture={cancelGesture}
          onPointerUp={(event) => {
            const state = gesture.current;
            if (state?.pointer !== event.pointerId) return;
            cancelGesture();
            if (state.kind === "select" && Math.abs(state.x - event.clientX) < 4) {
              const frame = frameAt(event);
              const segment = segments.find((s) => s.start <= frame && frame < s.end);
              if (segment) select(segment.start, segment.end, frame);
            } else {
              const { span, seek } = dragTo(event, state);
              select(...span, state.kind === "select" ? span[0] : seek);
            }
          }}>
          <Filmstrip preview={timelinePreview} segments={segments} total={total} />
          {segments.map((segment, index) => <div className="track-clip" key={segment.start}
            style={{ left: pct(segment.start), width: pct(segment.end - segment.start) }}>
            <span className="time">{String(index + 1).padStart(2, "0")}{!source && segments.length <= 8 ? ` ${segment.title}` : ""}</span>
          </div>)}
          {range && (!layer || drag) && <div className="selection-mask">
            <div className="track-selection" style={{ left: pct(range[0]), width: pct(range[1] - range[0]) }} />
          </div>}
          {selection && !layer && range && <div className="range-edges" style={{ left: pct(range[0]), width: pct(range[1] - range[0]) }}>
            {(["in", "out"] as const).map((edge) =>
              <TrimHandle key={edge} edge={edge} range={range} total={total} rate={rate}
                onChange={(span) => { if (!gesture.current) select(...span, edgeFrame(span, edge)); }} />
            )}
          </div>}
          <div className="playhead" style={{ left: pct(playhead) }} />
          {hover !== null && <>
            <div className="guide" style={{ left: pct(hover) }} />
            <span className="guide-time time" style={{ left: `clamp(36px, ${pct(hover)}, 100% - 36px)` }}>
              {stamp(hover, rate, true)}
            </span>
          </>}
        </div>
      </div>

      {(hasPrimaryAudio || (timelinePreview?.peaks.length ?? 0) > 0) && <div className="track-row">
        <span className="subtrack-label" title={sourceMuted ? "原声已静音" : sourceGainDb ? `原声增益 ${sourceGainDb.toFixed(1)} dB` : "主轨原声"}>
          {sourceMuted ? "原声·静" : "原声"}
        </span>
        <div className={`subtrack-lane waveform-lane${sourceMuted ? " is-muted" : ""}`}
          onClick={(event) => onSeek(frameAt(event))}>
          <WaveformTrack peaks={timelinePreview?.peaks ?? []} />
          {segments.map((seg) => seg.start > 0 ? <i key={seg.start} className="wave-cut" style={{ left: pct(seg.start) }} /> : null)}
          {Math.abs(sourceGainDb) >= 0.1 && !sourceMuted && <span className="wave-gain time">{sourceGainDb > 0 ? `+${sourceGainDb.toFixed(1)}` : sourceGainDb.toFixed(1)}dB</span>}
          <div className="subtrack-head" style={{ left: pct(playhead) }} />
        </div>
      </div>}

      {audioTracks.map(({ track, items }) => {
        const onlyRole = items.every(c => c.role === items[0].role) ? items[0].role : null;
        const rowTitle = audioTracks.length === 1
          ? (onlyRole === "music" ? "配乐" : onlyRole === "effect" ? "音效" : "音轨")
          : `音轨 ${track}`;
        return <div className="track-row" key={`aud-track-${track}`}>
          <span className="subtrack-label">{rowTitle}</span>
          <div className="subtrack-lane">
            {items.map((cue, idx) => {
              const sound = sounds.find(s => s.id === cue.sound_id);
              const leftPct = `${Math.min(100, cue.at_ms * 100 / totalMs)}%`;
              const widthPct = `max(4px, ${Math.min(100, cue.duration_ms * 100 / totalMs)}%)`;
              const startFrame = Math.min(total - 1, Math.max(0, Math.round(cue.at_ms * rate.num / (1000 * rate.den))));
              return <button key={`${cue.sound_id}-${idx}`} type="button" className={`subtrack-item audio ${cue.role}`}
                title={`${sound?.name ?? "声音"} · ${(cue.at_ms / 1000).toFixed(2)}s`}
                style={{ left: leftPct, width: widthPct }}
                onClick={() => onSeek(startFrame)}>
                <span>{sound?.name ?? cue.role}</span>
                {cue.role === "effect" && cue.sync_ms > 0 && cue.duration_ms > 0 && (
                  <i className="sync-tick" style={{ left: `${Math.min(100, cue.sync_ms * 100 / cue.duration_ms)}%` }} />
                )}
              </button>;
            })}
            <div className="subtrack-head" style={{ left: pct(playhead) }} />
          </div>
        </div>;
      })}
    </div>
    <div className="marks">
      <button type="button" className="plain" onClick={() => mark(true)}>入点<kbd>I</kbd></button>
      <button type="button" className="plain" onClick={() => mark(false)}>出点<kbd>O</kbd></button>
      {range ? <>
        <span className="range-label time">{stamp(range[0], rate, true)} – {stamp(range[1], rate, true)}</span>
        <span className="range-count">{range[1] - range[0]} 帧</span>
        <IconButton label="清除选区" shortcut="Esc" icon="close" onClick={() => onSelect(null)} />
      </> : <span className="track-hint">点击{kind}或拖选范围</span>}
    </div>
    <div className="range-actions">
      {selection && <IconButton label="播放选区" icon="play" weight="fill" size={16} onClick={() => onPlay(selection)} />}
      {selection && <button type="button" onClick={onCompose}><Icon name="chat" size={17} />对话</button>}
      {layer && !history && <button type="button" disabled={disabled}
        onClick={() => onEdit("caption_id" in layer ? "remove_caption" : "remove_overlay", layer)}>
        <Icon name="trash" size={16} />{"caption_id" in layer ? "删除字幕" : "删除叠画"}
      </button>}
      {!layer && revision && !history && onManualEdit && <button type="button" disabled={disabled || !canSplit}
        title={canSplit ? "在播放头处分割片段" : "将播放头移至片段内部即可分割"}
        onClick={() => onManualEdit({ action: "split", frame: playhead })}>
        <Icon name="split" size={16} />分割
      </button>}
      {source && <button type="button" className="add-range" disabled={disabled}
        onClick={() => onEdit("append", selection ?? { asset_id: media.id, start_frame: 0, end_frame: total })}>
        <Icon name="plus" size={17} />{selection ? "添加选区到时间线" : "添加到时间线"}
      </button>}
      {!source && selection && !layer && !history && !whole && <>
        <button type="button" disabled={disabled} onClick={() => onEdit("keep_range", selection)}>
          <Icon name="keep" size={17} />仅保留选区
        </button>
        <button type="button" disabled={disabled} onClick={() => onEdit("remove_range", selection)}>
          <Icon name="cut" size={17} />删除选区
        </button>
      </>}
      {history && selection && <span>选择「以此版继续」后可剪辑</span>}
    </div>
    {expanded && <div className="clip-list">
      <div className={`clip-heading${revision && !history && onManualEdit ? " with-ops" : ""}`}>
        <span>{kind}</span><span>起止时间</span><span>长度</span>
        {revision && !history && onManualEdit && <span className="clip-ops-head">操作</span>}
      </div>
      {segments.map((segment, index) => {
        const clip = segment.clip;
        const badges: string[] = [];
        if (clip?.scale && Math.abs(clip.scale - 1) > 1e-3) badges.push(`${clip.scale.toFixed(2).replace(/\.?0+$/, "")}×`);
        if (clip?.speed && Math.abs(clip.speed - 1) > 1e-3) badges.push(`${clip.speed.toFixed(2).replace(/\.?0+$/, "")}x`);
        if (clip?.transition_in) badges.push(transitionLabel[clip.transition_in.kind] ?? clip.transition_in.kind);
        const editable = !!revision && !history && !!onManualEdit && !!clip;
        return <div className={`clip-row${editable ? " with-ops" : ""}`} key={segment.id ?? segment.start}
          role="button" tabIndex={0}
          aria-pressed={!layer && !!selection && segment.start === selection.start_frame && selection.end_frame === segment.end}
          onClick={() => select(segment.start, segment.end, segment.start)}
          onKeyDown={(e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); select(segment.start, segment.end, segment.start); } }}>
          <span className="clip-title">
            <span className="clip-num time">{String(index + 1).padStart(2, "0")}</span>
            <span className="clip-name">{segment.title}</span>
            {badges.map(b => <span key={b} className="clip-badge">{b}</span>)}
          </span>
          <span className="time">{stamp(segment.start, rate, true)} – {stamp(segment.end, rate, true)}</span>
          <span className="clip-duration">{segment.end - segment.start} 帧</span>
          {editable && <span className="clip-ops" onClick={(e) => e.stopPropagation()}>
            <IconButton label="上移片段" icon="up" size={14} disabled={disabled || index === 0}
              onClick={() => onManualEdit({
                action: "move",
                clip_id: clip.id,
                after_clip_id: index >= 2 ? revision.clips[index - 2].id : null,
              })} />
            <IconButton label="下移片段" icon="down" size={14} disabled={disabled || index === revision.clips.length - 1}
              onClick={() => onManualEdit({
                action: "move",
                clip_id: clip.id,
                after_clip_id: revision.clips[index + 1].id,
              })} />
            <IconButton label="删除片段" icon="trash" size={14} disabled={disabled || revision.clips.length <= 1}
              onClick={() => onManualEdit({ action: "remove", clip_id: clip.id })} />
          </span>}
        </div>;
      })}
    </div>}
  </section>;
}

function TrimHandle({ edge, range, total, rate, onChange }: {
  edge: Edge; range: Span; total: number; rate: Rate; onChange: (span: Span) => void;
}) {
  const value = edge === "in" ? range[0] : range[1];
  return <div className="trim-handle" data-edge={edge} tabIndex={0} role="slider"
    aria-label={edge === "in" ? "调整选区入点" : "调整选区出点"}
    aria-valuemin={edge === "in" ? 0 : range[0] + 1} aria-valuemax={edge === "in" ? range[1] - 1 : total}
    aria-valuenow={value} aria-valuetext={stamp(value, rate, true)}
    onKeyDown={(event) => {
      if (event.altKey || event.metaKey || event.ctrlKey) return;
      const step = event.shiftKey ? 10 : 1;
      let delta: number;
      switch (event.key) {
        case "ArrowLeft": case "ArrowDown": delta = -step; break;
        case "ArrowRight": case "ArrowUp": delta = step; break;
        case "Home": delta = -total; break;
        case "End": delta = total; break;
        default: return;
      }
      event.preventDefault();
      onChange(trim(range, edge, delta, total));
    }} />;
}

const TimeScale = memo(function TimeScale({ total, rate }: { total: number; rate: Rate }) {
  const duration = total * rate.den / rate.num;
  const interval = [.01, .02, .05, .1, .2, .5, 1, 2, 5, 10, 15, 30, 60].find((step) => duration / step <= 6) ?? 60;
  const spacing = interval * 100 / duration;
  return <div className="scale" style={{ backgroundSize: `${spacing}% 100%, ${spacing / 10}% 50%` }}>
    {Array.from({ length: Math.ceil(duration / interval) }, (_, index) => {
      const time = index * interval;
      if (index * spacing > 79) return null;
      const label = interval < 1 ? `${time.toFixed(interval < .1 ? 2 : 1)}s`
        : `${String(Math.floor(time / 60)).padStart(2, "0")}:${String(time % 60).padStart(2, "0")}`;
      return <span key={index} style={{ left: `${index * spacing}%` }}>{label}</span>;
    })}
    <span className="scale-end">{interval < 1 ? `${Number(duration.toFixed(3))}s` : stamp(total, rate, true).replace(/\.?0+$/, "")}</span>
  </div>;
});

export const Filmstrip = memo(function Filmstrip({ path, preview: externalPreview, segments, total }: {
  path?: string;
  preview?: TimelinePreview | null;
  segments: Segment[];
  total: number;
}) {
  const strip = useRef<HTMLDivElement>(null);
  const [fetched, setFetched] = useState<TimelinePreview | null>(null);
  const [width, setWidth] = useState(600);
  useEffect(() => {
    if (externalPreview !== undefined || !path) return;
    let active = true;
    const controller = new AbortController();
    void request<TimelinePreview>(path, undefined, controller.signal).then((result) => {
      if (active) setFetched(result);
    }).catch(() => {
      if (active) setFetched({ frames: [], thumbnails: [], peaks: [] });
    });
    return () => { active = false; controller.abort(); };
  }, [path, externalPreview]);
  useEffect(() => {
    const observer = new ResizeObserver(([entry]) => setWidth(Math.round(entry.contentRect.width)));
    observer.observe(strip.current!);
    return () => observer.disconnect();
  }, []);
  const preview = externalPreview !== undefined ? externalPreview : fetched;
  const { frames = [], thumbnails = [] } = preview ?? {};
  const count = Math.max(1, Math.round(width / 100));
  return <div ref={strip} className="strip">
    <div className="thumbs">
      {frames.length > 0 && segments.map(({ start, end }) => {
        const fraction = (end - start) / total;
        const images = thumbnails.filter((_, i) => frames[i] >= start && frames[i] < end);
        const size = Math.min(images.length, Math.max(1, Math.round(fraction * count)));
        return <div className="thumb-group" key={start} style={{ width: `${fraction * 100}%` }}>
          {Array.from({ length: size }, (_, index) => {
            const frame = Math.floor((index + .5) * images.length / size);
            return <img key={frame} draggable={false} alt="" src={`data:image/jpeg;base64,${images[frame]}`} />;
          })}
        </div>;
      })}
      {!frames.length && <span>{preview ? "缩略图不可用" : "正在读取画面…"}</span>}
    </div>
  </div>;
});

const WaveformTrack = memo(function WaveformTrack({ peaks }: { peaks: number[] }) {
  const box = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(500);
  useEffect(() => {
    const observer = new ResizeObserver(([entry]) => setWidth(Math.max(40, Math.round(entry.contentRect.width))));
    observer.observe(box.current!);
    return () => observer.disconnect();
  }, []);
  const bars = Math.min(peaks.length, Math.floor(width / 2));
  return <div ref={box} className="waveform-box">
    {bars > 0 && <svg className="waveform" style={{ width }} viewBox={`0 0 ${width} 100`} preserveAspectRatio="none">
      <path d={Array.from({ length: bars }, (_, i) => {
        const bin = peaks.slice(Math.floor(i * peaks.length / bars), Math.floor((i + 1) * peaks.length / bars));
        const height = Math.max(2, Math.round(Math.max(...bin) * 42 / 255));
        return `M${Math.floor(i * width / bars) + .5} ${50 - height}v${height * 2}`;
      }).join("")} />
    </svg>}
  </div>;
});
