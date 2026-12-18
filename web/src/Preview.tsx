import { useEffect, useRef, useState, type ReactNode } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import * as Tabs from "@radix-ui/react-tabs";
import { assetPath, moviePath, posterPath, stamp, type Asset, type Design, type EditAction, type LibraryTab, type Mix, type Project, type Rate, type Revision, type Selection, type UpdateProject } from "./api";
import { CoverActions, CoverEditor } from "./CoverEditor";
import { SoundLibrary } from "./SoundLibrary";
import { TranscriptPanel } from "./TranscriptPanel";
import { Icon, IconButton } from "./Icon";
import { Timeline, previewKey } from "./Timeline";

export type Target = { kind: "version" | "asset"; id: string };
export type Cue = { id: string; frame: number; play: boolean };
export type PreviewTab = "monitor" | "transcript" | "assets" | "versions";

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
  version?: Revision;
  source?: Asset;
  cue: Cue | null;
  playheads: Map<string, number>;
  onCueHandled: () => void;
  onProjects?: () => void;
  selection: Selection | null;
  disabled: boolean;
  actions: ReactNode;
  onTarget: (target: Target, frame?: number, play?: boolean) => void;
  onSelect: (selection: Selection | null) => void;
  onEdit: (action: EditAction, selection: Selection) => void;
  onManualEdit: (payload: Record<string, unknown>) => void;
  onCompose: () => void;
  onImport: () => void;
  onActivate: (id: string) => void;
  tab: PreviewTab;
  onTab: (next: PreviewTab | null) => void;
}

export function Preview(props: Props) {
  const { project, version, source, disabled, actions, onTarget, onImport, tab, onTab, library } = props;
  const [muted, setMuted] = useState(false);
  const media = version ?? source;
  const studio = { ...library, project, disabled, playheads: props.playheads };

  return <aside className="preview" aria-label="预览侧栏">
    <Tabs.Root className="preview-tabs" value={tab} onValueChange={(value) => onTab(value as PreviewTab)}>
      <div className="dock-header">
        {props.onProjects && <IconButton icon="left" label="切换项目侧栏" size={21} onClick={props.onProjects} />}
        <Tabs.List className="dock-tabs" aria-label="剪辑面板">
          <Tabs.Trigger value="monitor"><Icon name="preview" />预览</Tabs.Trigger>
          <Tabs.Trigger value="transcript"><Icon name="transcript" />台词</Tabs.Trigger>
          <Tabs.Trigger value="assets"><Icon name="media" />素材</Tabs.Trigger>
          <Tabs.Trigger value="versions"><Icon name="versions" />版本</Tabs.Trigger>
        </Tabs.List>
        <div className="dock-actions">
          {tab === "assets" && library.tab === "cover" ? <CoverActions {...studio} /> : actions}
          <IconButton icon="close" className="close-preview" label="关闭预览侧栏" onClick={() => onTab(null)} />
        </div>
      </div>
      <Tabs.Content className="dock-body" value="monitor">
        {media && project.rate ? <Monitor {...props} key={media.id} media={media} rate={version?.rate ?? project.rate}
          muted={muted} onMute={() => setMuted(!muted)} /> : (
          <div className="monitor-empty">
            <Icon name="video" size={22} />尚无可播放的画面
            <button type="button" onClick={onImport} disabled={disabled}>导入素材</button>
          </div>
        )}
      </Tabs.Content>
      <Tabs.Content className="dock-body transcript" value="transcript">
        <TranscriptPanel project={project} source={source} version={version} disabled={disabled}
          onTarget={onTarget} onSelect={props.onSelect} onCompose={props.onCompose}
          onEdit={props.onEdit} onManualEdit={props.onManualEdit} onTab={(next) => onTab(next)} />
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
            <img src={posterPath(project.id, item.id)} alt="" loading="lazy" />
            <span className="history-copy">
              <strong>第 {item.number} 版{item.id === project.current && <span className="current-label">当前</span>}</strong>
              <small>{turn?.user}</small>
            </span>
            <span className="time">{stamp(item.frames, item.rate, true)}</span>
            <Icon name="right" size={16} />
          </button>;
        })}
      </Tabs.Content>
    </Tabs.Root>
  </aside>;
}

function Monitor({ project, version, source, media, rate, cue, playheads, onCueHandled, selection, disabled, muted,
  onMute, onTarget, onSelect, onEdit, onManualEdit, onCompose, onActivate }: Props & {
    media: Asset | Revision; rate: Rate; muted: boolean; onMute: () => void;
  }) {
  const player = useRef<HTMLVideoElement>(null);
  const shell = useRef<HTMLDivElement>(null);
  const playUntil = useRef<number | null>(null);
  const [frame, setFrame] = useState(() => playheads.get(media.id) ?? 0);
  const [unreadable, setUnreadable] = useState(false);
  const [playing, setPlaying] = useState(false);
  const { id, frames: total } = media;
  const path = version ? moviePath(project.id, id) : `${assetPath(project.id, id)}/source`;
  const poster = version ? posterPath(project.id, id) : `${assetPath(project.id, id)}/poster`;
  const fps = rate.num / rate.den;
  useEffect(() => { playheads.set(id, frame); }, [id, frame, playheads]);

  function seek(frameNumber: number, play = false, end: number | null = null) {
    const video = player.current;
    if (!video || unreadable) return;
    playUntil.current = end;
    if (!play) video.pause();
    const target = Math.max(0, Math.min(total - 1, frameNumber));
    setFrame(target);
    // Seek just inside the frame, avoiding the preceding sample at rounded boundaries.
    video.currentTime = (target + .01) / fps;
    if (play) void video.play().catch(() => {});
  }

  function applyCue() {
    if (cue?.id !== id || (player.current?.readyState ?? 0) < 1) return;
    seek(cue.frame, cue.play);
    onCueHandled();
  }
  useEffect(applyCue, [cue]);

  function togglePlayback() {
    const video = player.current;
    if (!video || unreadable) return;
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
    const sync = () => {
      const current = Math.floor(video.currentTime * fps + .001);
      if (playUntil.current !== null && current >= playUntil.current) {
        seek(playUntil.current - 1);
        return;
      }
      setFrame(Math.min(total - 1, current));
      raf = requestAnimationFrame(sync);
    };
    raf = requestAnimationFrame(sync);
    return () => cancelAnimationFrame(raf);
  }, [playing, fps, total]);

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
  const comparison = version && (history ? project.current : version.parent);
  return <>
    <div className="monitor-bar">
      <SourceMenu project={project} version={version} source={source} onTarget={onTarget} />
      <span className="media-spec">{media.width} × {media.height}<span className="separator">·</span>{fps.toFixed(rate.den === 1 ? 0 : 2)} fps</span>
      {comparison && <button type="button" className="plain compare"
        onClick={() => onTarget({ kind: "version", id: comparison }, frame)}><Icon name="versions" size={16} />{history ? "回到当前版" : "对比上一版"}</button>}
      {history && <button type="button" className="continue" disabled={disabled}
        onClick={() => onActivate(version.id)}>以此版继续</button>}
      {source && project.current && <button className="plain compare" type="button"
        onClick={() => onTarget({ kind: "version", id: project.current! })}>回到当前版</button>}
    </div>
    <div className="player-shell" ref={shell}>
      <div className="monitor">
        <video ref={player} aria-label={version ? `第 ${version.number} 版播放器` : "素材播放器"}
          src={path} poster={poster} muted={muted} playsInline preload="metadata"
          style={{ aspectRatio: `${media.width} / ${media.height}` }}
          onError={() => setUnreadable(true)} onClick={togglePlayback}
          onPlay={() => setPlaying(true)} onPause={() => setPlaying(false)}
          onEnded={() => { setPlaying(false); setFrame(total - 1); playUntil.current = null; }}
          onLoadedMetadata={() => {
            if (cue?.id === id) applyCue();
            else seek(frame);
          }} />
        {unreadable && <p className="preview-error">浏览器无法播放这个文件。剪辑版本使用 H.264 MP4。</p>}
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
    <Timeline media={media} assets={project.assets} sounds={project.sounds} projectId={project.id} rate={rate} playhead={frame}
      selection={selectedId === id ? selection : null} disabled={disabled} history={history}
      onSeek={seek} onSelect={onSelect} onEdit={onEdit} onManualEdit={onManualEdit} onCompose={onCompose}
      onPlay={(range) => seek(range.start_frame, true, range.end_frame)} />
  </>;
}

function SourceMenu({ project, version, source, onTarget }: {
  project: Project; version?: Revision; source?: Asset; onTarget: Props["onTarget"];
}) {
  return <Menu.Root modal={false}>
    <Menu.Trigger className="button source-menu" aria-label="预览来源">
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
