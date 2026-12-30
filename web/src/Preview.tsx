import { useCallback, useEffect, useMemo, useReducer, useRef, useState, type ReactNode } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import * as Tabs from "@radix-ui/react-tabs";
import { assetPath, comparisonFrame, fetchPreviewStatus, moviePath, posterPath, stamp, type Asset, type Caption, type CaptionSaveResult, type Design, type EditAction, type LibraryTab, type Mix, type Project, type Rate, type Revision, type Selection, type UpdateProject } from "./api";
import { CoverActions, CoverEditor } from "./CoverEditor";
import { SoundLibrary } from "./SoundLibrary";
import { TranscriptPanel } from "./TranscriptPanel";
import { Icon, IconButton } from "./Icon";
import { Timeline, previewKey } from "./Timeline";
import { createPreviewStore, describePreviewEntry, playbackFailure, previewMediaPath, previewPollInterval, previewReducer, type PreviewUiState } from "./previewState";
import { summarizeRevisionChanges } from "./revisionSummary";
import { ReviewPanel } from "./ReviewPanel";
import { captionDraftsStorageKey, parseCaptionDrafts, serializeCaptionDrafts, type CaptionDraft } from "./reviewState";

export type Target = { kind: "version" | "asset"; id: string };
export type Cue = { id: string; frame: number; play: boolean; endFrame?: number };
export type PreviewTab = "monitor" | "transcript" | "assets" | "versions" | "review";

interface RevisionPreview {
  view: PreviewUiState;
  loading: boolean;
  reloadToken: number;
  onReload: () => void;
  onVideoError: (token: number, message: string) => void;
}

interface Props {
  library: {
    tab: LibraryTab;
    onTab: (tab: LibraryTab) => void;
    design: Design | null;
    onDesign: (design: Design) => void;
    mix: Mix | null;
    onMix: (mix: Mix | null) => void;
    update: UpdateProject;
    model: string | null;
    onSettings: () => void;
  };
  project: Project;
  maxCaptions: number;
  version?: Revision;
  source?: Asset;
  cue: Cue | null;
  playheads: Map<string, number>;
  onCueHandled: () => void;
  projectButton?: ReactNode;
  selection: Selection | null;
  disabled: boolean;
  actions: ReactNode;
  onTarget: (target: Target, frame?: number, play?: boolean, endFrame?: number) => void;
  onSelect: (selection: Selection | null) => void;
  onEdit: (action: EditAction, selection: Selection) => void;
  onManualEdit: (payload: Record<string, unknown>) => void;
  onCompose: (range: Selection) => void;
  onImport: () => void;
  onWorkspace: () => void;
  onActivate: (id: string) => void;
  onUndo: () => void;
  onSaveCaption: (revisionId: string, captions: Caption[]) => Promise<CaptionSaveResult>;
  onProjectRefresh: (preferredRevisionId?: string) => Promise<boolean>;
  externalNotice?: string | null;
  onRefreshExternal?: () => void;
  tab: PreviewTab;
  onTab: (next: PreviewTab | null) => void;
}

export function Preview(props: Props) {
  const { project, version, source, disabled, actions, onTarget, onImport, tab, onTab, library } = props;
  const [muted, setMuted] = useState(false);
  const [previewStore, dispatchPreview] = useReducer(previewReducer, undefined, createPreviewStore);
  const requestSeq = useRef(0);
  const [previewReload, setPreviewReload] = useState(0);
  const [captionDrafts, setCaptionDrafts] = useState<Record<string, CaptionDraft>>(() => {
    try {
      return parseCaptionDrafts(window.localStorage.getItem(captionDraftsStorageKey(project.id)), project.id);
    } catch {
      return {};
    }
  });
  const setCaptionDraft = useCallback((key: string, draft: CaptionDraft | null) => {
    setCaptionDrafts((current) => {
      if (draft === null) {
        if (!(key in current)) return current;
        const next = { ...current };
        delete next[key];
        return next;
      }
      return { ...current, [key]: draft };
    });
  }, []);
  useEffect(() => {
    try {
      const storageKey = captionDraftsStorageKey(project.id);
      if (Object.keys(captionDrafts).length) {
        window.localStorage.setItem(storageKey, serializeCaptionDrafts(captionDrafts));
      } else {
        window.localStorage.removeItem(storageKey);
      }
    } catch {
      // Storage may be unavailable; the in-memory session draft still works.
    }
  }, [project.id, captionDrafts]);
  const revisionKey = version?.id ?? null;
  const media = version ?? source;
  const studio = { ...library, project, disabled, playheads: props.playheads };

  useEffect(() => {
    dispatchPreview({ type: "select", key: revisionKey });
  }, [revisionKey]);

  // Key the request by immutable revision id, abort on switch/unmount, and let
  // the reducer reject late responses from an older request sequence.
  useEffect(() => {
    if (!revisionKey) return;
    const requestId = ++requestSeq.current;
    dispatchPreview({ type: "request", key: revisionKey, requestId });
    const controller = new AbortController();
    let active = true;
    void fetchPreviewStatus(project.id, revisionKey, controller.signal).then((status) => {
      if (active) dispatchPreview({ type: "resolve", key: revisionKey, requestId, status });
    }).catch((reason) => {
      if (!active || controller.signal.aborted) return;
      dispatchPreview({
        type: "reject",
        key: revisionKey,
        requestId,
        message: reason instanceof Error ? reason.message : "无法读取预览状态",
      });
    });
    return () => {
      active = false;
      controller.abort();
    };
  }, [project.id, revisionKey, previewReload]);

  const activePreview = revisionKey ? previewStore.entries[revisionKey] : undefined;

  // Poll only while the current revision is Pending/Generating and no request
  // is in flight or failing; Playable/Failed/Saved stop automatically.
  useEffect(() => {
    if (!revisionKey || !activePreview) return;
    const interval = previewPollInterval(activePreview.status, activePreview);
    if (interval === null) return;
    const timer = window.setTimeout(() => setPreviewReload((value) => value + 1), interval);
    return () => window.clearTimeout(timer);
  }, [revisionKey, activePreview]);

  const reloadRevisionPreview = useCallback(() => setPreviewReload((value) => value + 1), []);
  const previewUi = revisionKey ? describePreviewEntry(activePreview) : undefined;
  const revisionPreview: RevisionPreview | undefined = version && previewUi ? {
    view: previewUi,
    loading: activePreview?.loading ?? false,
    reloadToken: activePreview?.reloadToken ?? 0,
    onReload: reloadRevisionPreview,
    onVideoError: (token, message) => dispatchPreview({ type: "video_error", key: version.id, token, message }),
  } : undefined;

  const panels = <>
    <Tabs.Content className="dock-body transcript" value="transcript">
      <TranscriptPanel maxCaptions={props.maxCaptions} project={project} source={source} version={version} disabled={disabled}
        selection={props.selection} onTarget={onTarget} onSelect={props.onSelect} onCompose={props.onCompose}
        onEdit={props.onEdit} onManualEdit={props.onManualEdit} />
    </Tabs.Content>
    <Tabs.Content className="dock-body assets" value="assets">
      <div className="library-header">
        <div className="switch-group" aria-label="素材类型" role="group">
          {(["video", "audio", "cover"] as const).map((type, i) => <button key={type} type="button"
            aria-pressed={library.tab === type} onClick={() => library.onTab(type)}>{["视频", "声音", "封面"][i]}</button>)}
        </div>
        <button type="button" onClick={onImport} disabled={disabled}><Icon name="plus" size={17} />添加素材</button>
      </div>
      {library.tab === "audio" ? <SoundLibrary {...studio} /> : library.tab === "cover" ? <CoverEditor {...studio} />
      : project.assets.length ? (
        <ul className="asset-list" aria-label="原始素材">
          {project.assets.map((asset) => <li key={asset.id}>
            <button className="asset-item" aria-pressed={source?.id === asset.id} type="button" onClick={() => {
              if (source?.id !== asset.id) onTarget({ kind: "asset", id: asset.id });
              onTab("monitor");
            }}>
              <span className="asset-cover"><img src={`${assetPath(project.id, asset.id)}/poster`} alt="" loading="lazy" />
                <span className="asset-time time">{project.rate && stamp(asset.frames, project.rate, true)}</span>
              </span>
              <span className="asset-copy"><strong>{asset.name}</strong>
                <small>{asset.width} × {asset.height}
                  {asset.has_audio && <><span className="separator">·</span>原声</>}
                </small></span>
            </button>
          </li>)}
        </ul>
      ) : <div className="assets-empty"><Icon name="file" size={20} />
        <span>还没有素材</span>
        <button className="plain" type="button" disabled={disabled} onClick={onImport}>导入视频</button>
      </div>}
    </Tabs.Content>
    <Tabs.Content className="dock-body versions" value="versions">
      <div className="library-header"><h2>版本历史 <span>{project.revisions.length}</span></h2></div>
      {!project.revisions.length && <p className="assets-empty">剪辑完成后，成片会保存在这里。</p>}
      {[...project.revisions].reverse().map((item) => {
        const turn = project.turns.find((turn) => turn.id === item.turn_id);
        return <button className="history-item" key={item.id} type="button" onClick={() => {
          if (version?.id !== item.id) onTarget({ kind: "version", id: item.id });
          onTab("monitor");
        }}>
          <img src={posterPath(project.id, item.id)} alt="" loading="lazy"
            onError={(event) => { event.currentTarget.style.visibility = "hidden"; }} />
          <span className="history-copy">
            <strong>第 {item.number} 版{item.id === project.current && <span className="current-label">当前</span>}</strong>
            <small>{turn?.user}</small>
          </span>
          <span className="time">{stamp(item.frames, item.rate, true)}</span>
          <Icon name="right" size={16} />
        </button>;
      })}
    </Tabs.Content>
    <Tabs.Content className="dock-body review-dock" value="review">
      <ReviewPanel project={project} version={version} disabled={disabled}
        previewUi={revisionPreview?.view} previewLoading={activePreview?.loading ?? false}
        onReloadPreview={reloadRevisionPreview}
        captionDrafts={captionDrafts} onCaptionDraft={setCaptionDraft}
        onTarget={props.onTarget} onActivate={props.onActivate} onUndo={props.onUndo}
        onSaveCaption={props.onSaveCaption} onProjectRefresh={props.onProjectRefresh}
        externalNotice={props.externalNotice} onRefreshExternal={props.onRefreshExternal} />
    </Tabs.Content>
  </>;

  const tabs = <Tabs.List className="dock-tabs" aria-label="剪辑面板">
    <Tabs.Trigger value="monitor">时间线</Tabs.Trigger>
    <Tabs.Trigger value="transcript">台词</Tabs.Trigger>
    <Tabs.Trigger value="assets">素材</Tabs.Trigger>
    <Tabs.Trigger value="versions">版本</Tabs.Trigger>
    <Tabs.Trigger value="review">审片</Tabs.Trigger>
  </Tabs.List>;
  const tools = <div className="dock-actions">
    {tab === "assets" && library.tab === "cover" ? <CoverActions {...studio} /> : actions}
    <IconButton icon="close" className="close-preview" label="关闭预览侧栏" onClick={() => onTab(null)} />
  </div>;
  return <aside className="preview" aria-label="预览侧栏" onPlayCapture={event => {
    // Auditioning a seam or a sound should never mix with the monitor.
    for (const media of event.currentTarget.querySelectorAll<HTMLMediaElement>("audio, video")) {
      if (media !== event.target && !media.paused) media.pause();
    }
  }}>
    <Tabs.Root className="preview-tabs" value={tab} onValueChange={(value) => onTab(value as PreviewTab)}>
      {media && project.rate ?
        <Monitor {...props} key={media.id} media={media} rate={version?.rate ?? project.rate} tabs={tabs} actions={tools}
          muted={muted} onMute={() => setMuted(!muted)} preview={revisionPreview} />
        : <>
          <div className="dock-header">{props.projectButton}{tabs}{tools}</div>
          <Tabs.Content className="dock-body empty-preview" value="monitor">
            <EmptyMonitor disabled={disabled} onImport={onImport} onWorkspace={props.onWorkspace} />
          </Tabs.Content>
        </>}
      {panels}
    </Tabs.Root>
  </aside>;
}

function EmptyMonitor({ disabled, onImport, onWorkspace }: Pick<Props, "disabled" | "onImport" | "onWorkspace">) {
  return <div className="monitor-empty">
    <Icon name="media" size={32} />
    <h2>拖放素材到这里</h2>
    <p>支持视频、音频和图片</p>
    <div className="start-actions">
      <button type="button" className="primary-action" onClick={onImport} disabled={disabled}>
        <Icon name="upload" size={17} />导入素材
      </button>
      <button type="button" title="绑定本地素材工作区目录" onClick={onWorkspace} disabled={disabled}>
        <Icon name="folder" size={17} />选择工作区
      </button>
    </div>
  </div>;
}

function Monitor({ project, version, source, media, rate, cue, playheads, onCueHandled, selection, disabled, muted, projectButton, actions, tabs,
  onMute, onTarget, onSelect, onEdit, onManualEdit, onCompose, onActivate, preview }: Props & {
    media: Asset | Revision; rate: Rate; muted: boolean; onMute: () => void; preview?: RevisionPreview; tabs: ReactNode;
  }) {
  const [timelineTools, setTimelineTools] = useState<HTMLDivElement | null>(null);
  const player = useRef<HTMLVideoElement>(null);
  const shell = useRef<HTMLDivElement>(null);
  const playUntil = useRef<number | null>(null);
  const [frame, setFrame] = useState(() => playheads.get(media.id) ?? 0);
  const [playbackError, setPlaybackError] = useState("");
  const unreadable = !!playbackError;
  const [playing, setPlaying] = useState(false);
  const { id, frames: total } = media;
  const showPlayer = !preview || preview.view.showPlayer;
  const reloadToken = version && preview ? preview.reloadToken : 0;
  const path = previewMediaPath(version ? moviePath(project.id, id) : `${assetPath(project.id, id)}/source`, reloadToken);
  const poster = previewMediaPath(version ? posterPath(project.id, id) : `${assetPath(project.id, id)}/poster`, reloadToken);
  const fps = rate.num / rate.den;
  const summary = useMemo(() => version
    ? summarizeRevisionChanges(project.revisions, version, project.turns.find((turn) => turn.id === version.turn_id)?.user)
    : null, [project.revisions, version, project.turns]);
  useEffect(() => { playheads.set(id, frame); }, [id, frame, playheads]);
  useEffect(() => {
    setPlaybackError("");
    if (!showPlayer) setPlaying(false);
  }, [id, showPlayer, preview?.reloadToken]);

  const seek = useCallback((frameNumber: number, play = false, end: number | null = null) => {
    const video = player.current;
    const target = Math.max(0, Math.min(total - 1, frameNumber));
    if (!video || unreadable || !showPlayer) {
      setFrame(target);
      return;
    }
    playUntil.current = end;
    if (!play) video.pause();
    setFrame(target);
    // Seek just inside the frame, avoiding the preceding sample at rounded boundaries.
    video.currentTime = (target + .01) / fps;
    if (play) void video.play().catch(() => {});
  }, [fps, total, unreadable, showPlayer]);

  function applyCue() {
    if (cue?.id !== id || (player.current?.readyState ?? 0) < 1) return;
    seek(cue.frame, cue.play, cue.endFrame ?? null);
    onCueHandled();
  }
  useEffect(applyCue, [cue]);

  function togglePlayback() {
    const video = player.current;
    if (!video || unreadable || !showPlayer) return;
    playUntil.current = null;
    if (video.paused) void video.play().catch(() => {});
    else video.pause();
  }

  function toggleFullscreen() {
    if (document.fullscreenElement) void document.exitFullscreen().catch(() => {});
    else void shell.current?.requestFullscreen?.().catch(() => {});
  }

  useEffect(() => {
    const video = player.current;
    if (!playing || !video) return;
    let raf: number;
    let deadline: number | undefined;
    const sync = () => {
      if (video.paused || video.seeking) return;
      const current = Math.floor(video.currentTime * fps + .001);
      if (playUntil.current !== null && current >= playUntil.current) {
        seek(playUntil.current - 1);
        return;
      }
      setFrame(Math.min(total - 1, current));
    };
    const animate = () => {
      sync();
      raf = requestAnimationFrame(animate);
    };
    // WebKit can suspend animation frames while the video keeps playing.
    // Recheck the media clock at the out point, accounting for buffering and seeks.
    const followClock = () => {
      window.clearTimeout(deadline);
      sync();
      if (playUntil.current === null || video.paused || video.seeking) return;
      const remaining = playUntil.current / fps - video.currentTime;
      deadline = window.setTimeout(followClock, Math.max(10, remaining * 1000));
    };
    video.addEventListener("timeupdate", followClock);
    video.addEventListener("seeked", followClock);
    followClock();
    raf = requestAnimationFrame(animate);
    return () => {
      cancelAnimationFrame(raf);
      window.clearTimeout(deadline);
      video.removeEventListener("timeupdate", followClock);
      video.removeEventListener("seeked", followClock);
    };
  }, [playing, fps, total, seek]);

  useEffect(() => {
    function handleKey(event: KeyboardEvent) {
      if (!previewKey(event)) return;
      if (event.key === " ") {
        if (event.target instanceof Element && event.target.closest("button:focus-visible, a:focus-visible")) return;
        if (!event.repeat) togglePlayback();
      } else if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
        seek(frame + (event.key === "ArrowLeft" ? -1 : 1) * (event.shiftKey ? 10 : 1));
      } else return;
      event.preventDefault();
    }
    window.addEventListener("keydown", handleKey);
    return () => window.removeEventListener("keydown", handleKey);
  });

  const selectedId = selection && ("revision_id" in selection ? selection.revision_id : selection.asset_id);
  const history = !!version && project.current !== version.id;
  const comparison = version && project.revisions.find(r => r.id === (history ? project.current : version.parent));
  return <>
    <div className="dock-header">
      {projectButton}
      <div className="monitor-bar">
        <SourceMenu project={project} version={version} source={source} onTarget={onTarget} />
        <span className="media-spec">{media.width} × {media.height}<span className="separator">·</span>{fps.toFixed(rate.den === 1 ? 0 : 2)} fps</span>
        {summary && <details className="revision-summary"
          onBlur={event => {
            if (!event.currentTarget.contains(event.relatedTarget)) event.currentTarget.open = false;
          }}
          onKeyDown={event => {
            if (event.key === "Escape" && event.currentTarget.open) {
              event.preventDefault();
              event.currentTarget.open = false;
              event.currentTarget.querySelector("summary")?.focus();
            }
          }}>
          <summary aria-label="变更摘要" title="变更摘要"><Icon name="article" size={17} /><span>变更摘要</span></summary>
          <div className="revision-details" tabIndex={0}>
            <strong>{summary.heading}</strong>
            {summary.instruction && <p className="revision-instruction">本轮要求：{summary.instruction}</p>}
            {summary.items.length > 0 && <ul className="revision-summary-list">
              {summary.items.map((item, index) => <li key={index}>{item}</li>)}
            </ul>}
            {summary.note && <p className="revision-note">{summary.note}</p>}
          </div>
        </details>}
        {comparison && <button type="button" className="plain compare"
          title={history ? "回到当前版" : "对比上一版"} aria-label={history ? "回到当前版" : "对比上一版"}
          onClick={() => onTarget({ kind: "version", id: comparison.id }, comparisonFrame(version!, comparison, frame))}><Icon name="versions" size={17} /><span>{history ? "回到当前版" : "对比上一版"}</span></button>}
        {history && <button type="button" className="continue" disabled={disabled}
          onClick={() => onActivate(version.id)}>以此版继续</button>}
        {source && project.current && <button className="plain compare" type="button"
          onClick={() => onTarget({ kind: "version", id: project.current! })}>回到当前版</button>}
      </div>
      {actions}
    </div>
    <div className="preview-player">
      {preview && !preview.view.showPlayer ? (
        <PreviewStatePanel view={preview.view} version={version} loading={preview.loading} onReload={preview.onReload} />
      ) : <>
        {preview?.view.fetchError && <div className="preview-state-notice" role="status">
          <span>状态刷新失败：{preview.view.fetchError}</span>
          {preview.view.canRetry && <button type="button" className="plain" disabled={preview.loading} onClick={preview.onReload}>重试刷新</button>}
        </div>}
        <div className="player-shell" ref={shell}>
          <div className="monitor">
            <video key={`${project.id}:${id}:${preview?.reloadToken ?? 0}`} ref={player}
              aria-label={version ? `第 ${version.number} 版播放器` : "素材播放器"}
              src={path} poster={poster} muted={muted} playsInline preload="metadata"
              style={{ aspectRatio: `${media.width} / ${media.height}` }}
              onError={event => {
                const reason = playbackFailure(event.currentTarget.error?.code, navigator.userAgent);
                setPlaybackError(reason);
                setPlaying(false);
                preview?.onVideoError(preview.reloadToken, reason);
              }} onClick={togglePlayback}
              onPlay={() => setPlaying(true)} onPause={() => setPlaying(false)}
              onEnded={() => { setPlaying(false); setFrame(total - 1); playUntil.current = null; }}
              onLoadedMetadata={() => {
                if (cue?.id === id) applyCue();
                else seek(frame);
              }} />
            {unreadable && <p className="preview-error" role="alert">{playbackError}</p>}
          </div>
          <div className="transport" aria-label="播放控制">
            <input className="scrub" type="range" aria-label="定位播放帧" aria-valuetext={stamp(frame, rate, true)}
              min={0} max={total - 1} value={frame} disabled={unreadable || total < 2}
              style={{ backgroundSize: `${frame * 100 / Math.max(total - 1, 1)}% 100%` }}
              onChange={(event) => seek(event.target.valueAsNumber)} />
            <span className="transport-time time" title={`第 ${frame + 1} 帧 · 共 ${total} 帧`}>
              {stamp(frame, rate, true)}<span className="transport-total">{stamp(total, rate, true)}</span>
            </span>
            <div className="playback">
              <IconButton icon="back" label="上一帧" weight="fill" shortcut="←" disabled={unreadable || !frame} onClick={() => seek(frame - 1)} />
              <IconButton className="transport-play" icon={playing ? "pause" : "play"} label={playing ? "暂停" : "播放"}
                weight="fill" size={22} shortcut="Space" disabled={unreadable} onClick={togglePlayback} />
              <IconButton icon="forward" label="下一帧" weight="fill" shortcut="→" disabled={unreadable || frame >= total - 1} onClick={() => seek(frame + 1)} />
            </div>
            <div className="view-controls">
              <IconButton icon={muted ? "mute" : "volume"} label={muted ? "取消静音" : "静音"}
                size={20} disabled={unreadable} onClick={onMute} />
              <IconButton icon="fullscreen" label="全屏播放" size={20} disabled={unreadable} onClick={toggleFullscreen} />
            </div>
          </div>
        </div>
      </>}
    </div>
    <div className="dock-switcher">
      {tabs}
      <div className="timeline-tools" ref={setTimelineTools} />
    </div>
    <Tabs.Content className="dock-body timeline-body" value="monitor">
      <Timeline controls={timelineTools} media={media} assets={project.assets} sounds={project.sounds} projectId={project.id} rate={rate} playhead={frame}
        selection={selectedId === id ? selection : null} disabled={disabled} history={history}
        onSeek={seek} onSelect={onSelect} onEdit={onEdit} onManualEdit={onManualEdit} onCompose={onCompose}
        onPlay={(range) => seek(range.start_frame, true, range.end_frame)} />
    </Tabs.Content>
  </>;
}

function PreviewStatePanel({ view, version, loading, onReload }: {
  view: PreviewUiState; version?: Revision; loading: boolean; onReload: () => void;
}) {
  const action = view.canRetry || view.canRefresh
    ? view.actionLabel ?? (view.canRetry ? "重试" : "刷新状态")
    : null;
  const context = version ? `第 ${version.number} 版预览状态` : "预览状态";
  const role = view.tone === "error" ? "alert" : "status";
  return <div className={`preview-state-panel tone-${view.tone}`} role={role} aria-live="polite" aria-label={context}>
    <div className="preview-state-card">
      <div className="preview-state-heading">
        <span className={`preview-state-label tone-${view.tone}`}>{view.label}</span>
        <Icon name="preview" size={18} />
      </div>
      <h3>{view.title}</h3>
      {view.errorMessage && <p className="preview-state-message">{view.errorMessage}</p>}
      {view.errorCode && <p className="preview-state-code">错误代码：<code>{view.errorCode}</code></p>}
      {view.fetchError && <p className="preview-state-message">
        {view.kind === "load_error" ? "读取失败：" : "状态刷新失败："}{view.fetchError}
      </p>}
      <p className="preview-state-desc">{view.description}</p>
      {action && <div className="preview-state-actions">
        <button type="button" className={view.canRetry ? "primary" : ""} disabled={loading} onClick={onReload}
          aria-label={`${action}（${context}）`}>{loading ? "正在检查…" : action}</button>
      </div>}
    </div>
  </div>;
}

function SourceMenu({ project, version, source, onTarget }: {
  project: Project; version?: Revision; source?: Asset; onTarget: Props["onTarget"];
}) {
  return <Menu.Root modal={false}>
    <Menu.Trigger className="button source-menu" aria-label="预览来源">
      <Icon name={version ? "versions" : "video"} size={16} />
      <span>{version ? `第 ${version.number} 版${version.id === project.current ? " · 当前" : ""}` : source?.name}</span>
      <Icon name="down" size={13} />
    </Menu.Trigger>
    <Menu.Portal>
      <Menu.Content className="menu" align="start" sideOffset={5}>
        {project.revisions.length > 0 && <Menu.Group>
          <Menu.Label className="menu-label">剪辑版本</Menu.Label>
          {[...project.revisions].reverse().map((choice) => <Menu.Item className="menu-item" key={choice.id}
            onSelect={() => onTarget({ kind: "version", id: choice.id })}>
            <span>第 {choice.number} 版{choice.id === project.current ? " · 当前" : ""}</span>
            {choice.id === version?.id && <Icon name="done" size={14} />}
          </Menu.Item>)}
          <Menu.Separator className="menu-divider" />
        </Menu.Group>}
        <Menu.Group>
          <Menu.Label className="menu-label">原始素材</Menu.Label>
          {project.assets.map((asset) => <Menu.Item className="menu-item" key={asset.id}
            onSelect={() => onTarget({ kind: "asset", id: asset.id })}>
            <span>{asset.name}</span>{asset.id === source?.id && <Icon name="done" size={14} />}
          </Menu.Item>)}
        </Menu.Group>
      </Menu.Content>
    </Menu.Portal>
  </Menu.Root>;
}
