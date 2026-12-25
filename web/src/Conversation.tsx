import { memo, useEffect, useRef, useState } from "react";
import Markdown from "react-markdown";
import { assetPath, clipEnd, coverPath, folderBasename, moviePath, posterPath, stamp, type Design, type LibraryTab, type Mix, type Project, type Revision, type Selection, type Turn, type TurnUsage } from "./api";
import { Icon, IconButton, Mark } from "./Icon";

interface Props {
  project: Project | null;
  opening: boolean;
  canImport: boolean;
  onImport: () => void;
  onWorkspace: () => void;
  onPlay: (revision: Revision, frame?: number) => void;
  onSelection: (selection: Selection) => void;
  onAssets: (tab: LibraryTab, draft?: Design | Mix) => void;
}

export function Conversation({ project, opening, canImport, onImport, onWorkspace, onPlay, onSelection, onAssets }: Props) {
  const log = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  const [away, setAway] = useState(false);
  const last = project?.turns.at(-1);
  function jumpToLast() {
    if (log.current) log.current.scrollTop = log.current.scrollHeight;
  }
  useEffect(() => {
    if (pinned.current) jumpToLast();
  }, [project?.turns.length, project?.covers.length, project?.sounds.length, last?.reply, last?.steps.length, last?.revision, last?.status]);
  useEffect(() => {
    const observer = new ResizeObserver(() => { if (pinned.current) jumpToLast(); });
    if (log.current) observer.observe(log.current);
    return () => observer.disconnect();
  }, []);

  return <><div className="conversation" ref={log} onScroll={(event) => {
    const view = event.currentTarget;
    pinned.current = view.scrollHeight - view.clientHeight - view.scrollTop < 80;
    setAway(!pinned.current);
  }}>
    {project?.turns.length ? <div className="reading-column" aria-label="消息">
      {project.turns.map((turn) => <Message key={turn.id} project={project} turn={turn} onPlay={onPlay}
        onSelection={onSelection} onAssets={onAssets} />)}
    </div> : <div className="reading-column start">
      <Mark size={38} />
      <h2>{opening ? "正在打开…" : project?.assets.length || project?.sounds.length || project?.artwork.length ? "想怎么剪？" : "开始一段新剪辑"}</h2>
      {!opening && (project?.assets.length || project?.sounds.length || project?.artwork.length ? <div className="start-ready">
        {project.assets.length > 0 && <button className="ready-assets" type="button" onClick={() => onAssets("video")}>
          <span>{project.assets.slice(0, 3).map((asset) => <img key={asset.id} src={`${assetPath(project.id, asset.id)}/poster`} alt="" />)}</span>
          {project.assets.length} 段视频{project.sounds.length ? ` · ${project.sounds.length} 音频` : ""}{project.artwork.length ? ` · ${project.artwork.length} 图片` : ""}<Icon name="right" size={14} />
        </button>}
        <button className="import-link workspace-chip" type="button" disabled={!canImport} onClick={onWorkspace}
          title={project.workspace_dir ?? "绑定本地素材工作区目录"}>
          <Icon name="folder" size={15} />
          {project.workspace_dir
            ? `${folderBasename(project.workspace_dir)}${project.workspace_files?.length ? ` · ${project.workspace_files.length} 份文稿` : ""}`
            : "绑定工作区目录"}
        </button>
      </div> : <div className="start-actions">
        <p className="start-buttons">
          <button className="import-link primary-action" type="button" disabled={!canImport} onClick={onWorkspace}>
            <Icon name="folder" size={16} />设置工作区目录
          </button>
          <button className="import-link" type="button" disabled={!canImport} onClick={onImport}>
            <Icon name="upload" size={16} />导入素材
          </button>
        </p>
        <p className="start-hint">绑定文件夹即可自动读取里面的视频、音频、图片与脚本，也可直接把文件拖到这里</p>
      </div>)}
    </div>}
  </div>
    {away && <div className="jump"><IconButton icon="latest" label="回到最新消息" onClick={jumpToLast} /></div>}
  </>;
}

const tools: Record<string, string> = {
  inspect_project: "读取工程摘要", view_frames: "查看画面", look_at_frames: "查看关键帧", view_storyboard: "浏览故事板",
  transcribe_audio: "转写语音台词", apply_edit: "多轨剪辑与核验", export_timeline: "导出字幕/工程", unknown: "工具调用",
  preview_cover: "检查封面排版", create_cover: "制作封面", generate_background: "生成底图", search_audio: "搜索音乐和音效",
  collect_audio: "添加声音", synthesize_audio: "合成声音", analyze_audio: "分析声音", audition_mix: "试混与测量",
  import_media: "导入生成素材", bash: "执行命令", powershell: "执行命令", read: "读取文件", write: "写入文件", edit: "编辑文件",
  grep: "搜索内容", find: "查找文件", ls: "查看目录",
};

function formatTokens(n: number) {
  return n >= 10_000 ? `${(n / 1000).toFixed(1)}k` : n >= 1000 ? `${(n / 1000).toFixed(2)}k` : String(n);
}

function usageSummary(u?: TurnUsage | null) {
  if (!u || !u.total_tokens) return null;
  const parts = [`${formatTokens(u.total_tokens)} tok`];
  if (u.output_tokens) parts.push(`输出 ${formatTokens(u.output_tokens)}`);
  if (u.cache_read_tokens) parts.push(`缓存 ${formatTokens(u.cache_read_tokens)}`);
  if (u.cost_usd && u.cost_usd > 0) parts.push(`$${u.cost_usd < 0.01 ? u.cost_usd.toFixed(4) : u.cost_usd.toFixed(3)}`);
  return parts.join(" · ");
}
function toolLabel(name: string) {
  return tools[name] ?? name;
}
const markdownElements = ["p", "strong", "em", "ul", "ol", "li", "code", "pre", "blockquote", "hr", "br", "h1", "h2", "h3"];

function Message({ project, turn, onPlay, onSelection, onAssets }: {
  project: Project;
  turn: Turn;
  onPlay: Props["onPlay"];
  onAssets: Props["onAssets"];
  onSelection: (selection: Selection) => void;
}) {
  const reference = turn.selection;
  const revision = project.revisions.find((entry) => entry.id === turn.revision);
  const result = revision && <VersionResult project={project} revision={revision} onPlay={onPlay} />;
  if (turn.model === null) {
    return <article className="manual-turn">
      <div className="manual-title"><Icon name={turn.user === "调整混音" ? "audio" : "cut"} size={17} /><strong>{turn.user}</strong>
        {reference && <button type="button" onClick={() => onSelection(reference)}>
          {selectionLabel(project, reference)}
        </button>}
      </div>
      {result}
      {!revision && turn.status === "running" && <span className="thinking" role="status"><span className="status-dot working" />正在生成试看…</span>}
      {turn.notice && <p className="turn-notice">{turn.notice}</p>}
    </article>;
  }
  const step = turn.steps.at(-1);
  const sounds = project.sounds.filter(s => s.turn_id === turn.id);
  const progress = step?.status === "running"
    ? `${toolLabel(step.tool)}${step.summary ? ` · ${step.summary}` : ""}`
    : "等待模型回复";
  const author = <span className="speaker"><Mark size={20} />Cutline</span>;
  return <article className="turn">
    <div className="user-message" aria-label="你">
      {reference && <button type="button" className="reference" onClick={() => onSelection(reference)}>
        <Icon name="range" size={16} />{selectionLabel(project, reference)}
      </button>}
      {turn.cover && <button type="button" className="reference" onClick={() => onAssets("cover", turn.cover)}>
        <Icon name="cover" size={16} />封面 · {turn.cover.ratio}
      </button>}
      {turn.mix_draft && <button type="button" className="reference" disabled={project.current !== turn.mix_draft.revision_id}
        onClick={() => onAssets("audio", turn.mix_draft?.mix)}>
        <Icon name="audio" size={16} />混音草稿 · {turn.mix_draft.mix.cues.length} 段声音
      </button>}
      <p>{turn.user}</p>
    </div>
    <div className="assistant">
      <div className="assistant-head">
        {turn.steps.length > 0 ? <details className="tool-group">
          <summary>{author}{turn.steps.length} 项操作{usageSummary(turn.usage) && <span className="token-badge time">{usageSummary(turn.usage)}</span>}<Icon name="right" size={13} /></summary>
          <ul>{turn.steps.map((step) => <li key={step.id}>
            <span className={`step-dot ${step.status}`} />
            <strong>{toolLabel(step.tool)}</strong><span>{step.summary || "执行中…"}</span>
            {step.detail && <pre className="step-detail">{step.detail}</pre>}
          </li>)}</ul>
        </details> : <div className="speaker-row">{author}{usageSummary(turn.usage) && <span className="token-badge time">{usageSummary(turn.usage)}</span>}</div>}
      </div>
      {turn.reply && <div className="reply">
        <Markdown skipHtml unwrapDisallowed allowedElements={markdownElements}>{turn.reply}</Markdown>
      </div>}
      {turn.notice && <p className="turn-notice">{turn.notice}</p>}
      {turn.status === "running" && <p className="thinking" role="status"><span className="status-dot working" />{progress}…</p>}
      {result}
      {sounds.length > 0 && <button type="button" className="plain sound-attachment" onClick={() => onAssets("audio")}>
        <Icon name="audio" size={17} />{sounds.length} 条声音素材<Icon name="right" size={13} />
      </button>}
      {project.covers.filter(c => c.turn_id === turn.id).map(c =>
        <button className="render-row cover-attachment" key={c.id} type="button" onClick={() => onAssets("cover", c.design)}>
          <span className="render-cover"><img src={coverPath(project.id, c.id)} alt="" loading={c.number > project.covers.length - 3 ? "eager" : "lazy"} /></span>
          <span className="render-title"><strong>封面 {c.number}</strong><small>{c.design.ratio} · JPG</small></span>
          <Icon name="open" size={17} />
        </button>)}
    </div>
  </article>;
}

function VersionResult({ project, revision, onPlay }: {
  project: Project; revision: Revision; onPlay: Props["onPlay"];
}) {
  const parent = project.revisions.find((item) => item.id === revision.parent);
  const diff = parent ? revision.frames - parent.frames : 0;
  const [skim, setSkim] = useState<number | null>(null);
  const start = useRef(0);
  const video = useRef<HTMLVideoElement>(null);
  function showFrame() {
    if (skim !== null && video.current?.readyState) {
      video.current.currentTime = (skim + .01) * revision.rate.den / revision.rate.num;
    }
  }
  useEffect(showFrame, [skim]);

  return <button type="button" className="render-row" aria-label={`播放第 ${revision.number} 版`}
    title={skim !== null ? undefined : parent ? "从改动处回看" : "从头播放"}
    onClick={() => {
      onPlay(revision, skim ?? undefined);
      setSkim(null);
    }}>
    <span className="render-cover"
      onPointerEnter={(event) => { start.current = event.clientX; }}
      onPointerMove={(event) => {
        if (event.pointerType !== "mouse" || (skim === null && Math.abs(start.current - event.clientX) < 6)) return;
        const rect = event.currentTarget.getBoundingClientRect();
        if (rect.width < 180) return;
        const frame = Math.floor((event.clientX - rect.left) * revision.frames / rect.width);
        setSkim(Math.min(revision.frames - 1, Math.max(0, frame)));
      }}
      onPointerLeave={() => setSkim(null)}>
      <img src={posterPath(project.id, revision.id)} alt="" loading={revision.number > project.revisions.length - 6 ? "eager" : "lazy"} />
      {skim === null ? <span className="play-overlay"><Icon name="play" size={14} weight="fill" /></span> : <>
        <video ref={video} muted playsInline preload="metadata" aria-hidden="true"
          src={moviePath(project.id, revision.id)} onLoadedMetadata={showFrame} />
        <span className="skim-time time">{stamp(skim, revision.rate, true)}</span>
        <span className="skim-position" style={{ width: `${100 * skim / revision.frames}%` }} />
      </>}
    </span>
    <span className="render-title">
      <strong>第 {revision.number} 版{revision.id === project.current && <span className="current-label">当前</span>}</strong>
      <small><span className="time">{stamp(revision.frames, revision.rate, true)}</span><span className="separator">·</span>
        {diff ? `${diff < 0 ? "缩短" : "增加"} ${Math.abs(diff)} 帧` : revision.mix.cues.length
          ? `${revision.mix.cues.length} 段混音` : `${revision.clips.length} 个片段`}
        {(revision.overlays?.length ?? 0) > 0 && <><span className="separator">·</span>{1 + new Set((revision.overlays ?? []).map(o => o.track ?? 1)).size} 轨画面</>}
        {(revision.captions?.length ?? 0) > 0 && <><span className="separator">·</span>{revision.captions!.length} 字幕</>}</small>
      <MiniTrackBars revision={revision} />
    </span>
    <Icon name="open" size={17} />
  </button>;
}

const MiniTrackBars = memo(function MiniTrackBars({ revision }: { revision: Revision }) {
  const total = Math.max(1, revision.frames);
  const totalMs = Math.max(1, Math.round(total * 1000 * revision.rate.den / revision.rate.num));
  const overlays = revision.overlays ?? [];
  const captions = revision.captions ?? [];
  const cues = revision.mix.cues ?? [];
  return <span className="mini-tracks" aria-hidden="true">
    {captions.length > 0 && <span className="mini-lane">
      {captions.map((c, i) => <i key={i} className="mini-seg cap" style={{ left: `${c.start_frame * 100 / total}%`, width: `${Math.max(1.5, (c.end_frame - c.start_frame) * 100 / total)}%` }} />)}
    </span>}
    {overlays.length > 0 && <span className="mini-lane">
      {overlays.map((o, i) => <i key={i} className="mini-seg ov" style={{ left: `${o.start_frame * 100 / total}%`, width: `${Math.max(1.5, (o.end_frame - o.start_frame) * 100 / total)}%` }} />)}
    </span>}
    <span className="mini-lane">
      {revision.clips.map((c, i) => <i key={i} className="mini-seg spine" style={{ left: `${c.start_frame * 100 / total}%`, width: `${Math.max(1.5, (clipEnd(c) - c.start_frame) * 100 / total - (revision.clips.length > 1 ? 0.6 : 0))}%` }} />)}
    </span>
    {cues.length > 0 && <span className="mini-lane">
      {cues.map((c, i) => <i key={i} className="mini-seg aud" style={{ left: `${Math.min(99, c.at_ms * 100 / totalMs)}%`, width: `${Math.max(1.5, Math.min(100, c.duration_ms * 100 / totalMs))}%` }} />)}
    </span>}
  </span>;
});

export function selectionLabel(project: Project, selection: Selection) {
  if ("asset_id" in selection) {
    const name = project.assets.find((item) => item.id === selection.asset_id)?.name ?? "原始素材";
    if (!project.rate) return name;
    return `${name} · ${stamp(selection.start_frame, project.rate, true)}–${stamp(selection.end_frame, project.rate, true)}`;
  }
  const revision = project.revisions.find((entry) => entry.id === selection.revision_id);
  if (!revision) return "时间线选区";
  if ("caption_id" in selection) {
    const text = revision.captions?.find(c => c.id === selection.caption_id)?.text ?? "";
    return `第 ${revision.number} 版 · 字幕「${text.slice(0, 28)}${text.length > 28 ? "…" : ""}」 · ${stamp(selection.start_frame, revision.rate, true)}`;
  }
  if ("overlay_id" in selection) {
    const index = revision.overlays?.findIndex(o => o.id === selection.overlay_id) ?? -1;
    return `第 ${revision.number} 版 · 叠画 ${index + 1} · ${stamp(selection.start_frame, revision.rate, true)}`;
  }
  const index = revision.clips.findIndex((clip) => clip.id === selection.clip_id);
  return `第 ${revision.number} 版${index >= 0 ? ` · 片段 ${index + 1}` : ""} · ${stamp(selection.start_frame, revision.rate, true)}–${stamp(selection.end_frame, revision.rate, true)}`;
}
