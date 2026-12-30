import { memo, useEffect, useRef, useState, type ReactNode } from "react";
import * as Menu from "@radix-ui/react-dropdown-menu";
import Markdown, { type Components } from "react-markdown";
import { assetPath, clipEnd, coverPath, moviePath, posterPath, projectPath, request, stamp, type Design, type LibraryTab, type Mix, type Project, type Revision, type Selection, type Turn, type TurnUsage } from "./api";
import { Icon, IconButton } from "./Icon";
import { referenceKey } from "./draftReferences";
import { collectTurnSelections, parseShotLink, resolveShotLink } from "./shotLinks";
import "./shotLinks.css";

interface Props {
  project: Project;
  onPlay: (revision: Revision, frame?: number) => void;
  onSelection: (selection: Selection) => void;
  onPreviewRange: (selection: Selection) => void;
  onAssets: (tab: LibraryTab, draft?: Design | Mix) => void;
}

const starters = [
  { icon: "chat", label: "聊聊剪辑思路", text: "看一下素材，给我几个不同的剪辑思路，先别动时间线。" },
  { icon: "preview", label: "找个好开头", text: "哪些镜头适合放在开头？让我先看看这几段。" },
  { icon: "cut", label: "试剪一版", text: "先帮我粗剪一版，保留现场声。" },
] as const;

export function Starters({ onSuggest }: { onSuggest: (text: string) => void }) {
  const chosen = useRef(false);
  return <Menu.Root modal={false}>
    <Menu.Trigger className="starter-trigger"><Icon name="idea" size={16} />指令示例</Menu.Trigger>
    <Menu.Portal>
      <Menu.Content className="menu starters" sideOffset={6} align="end" collisionPadding={12}
        onCloseAutoFocus={event => {
          if (chosen.current) event.preventDefault();
          chosen.current = false;
        }}>
        {starters.map(({ icon, label, text }) =>
          <Menu.Item key={icon} className="menu-item" onSelect={() => { chosen.current = true; onSuggest(text); }}>
            <Icon name={icon} size={17} />
            <span>{label}<small>{text}</small></span>
          </Menu.Item>)}
      </Menu.Content>
    </Menu.Portal>
  </Menu.Root>;
}

export function StartPanel({ project, attached, onAssets, onPreviewRange, onCompose }: Pick<Props, "project" | "onAssets" | "onPreviewRange"> & {
  attached: Selection[];
  onCompose: (range: Selection) => void;
}) {
  const { assets, sounds, artwork } = project;
  const count = assets.length + sounds.length + artwork.length;
  return <div className="start-panel">
    <div className="reading-column">
      {count > 0 && <section className="start-media" aria-label="已导入素材">
        <button type="button" className="ready-assets" onClick={() => onAssets(assets.length ? "video" : sounds.length ? "audio" : "cover")}>
          <strong>项目素材 <span>{count}</span></strong>查看全部<Icon name="right" size={13} />
        </button>
        {assets.slice(0, 3).map(asset => {
          const range = { asset_id: asset.id, start_frame: 0, end_frame: asset.frames };
          const included = attached.some(r => referenceKey(r) === referenceKey(range));
          return <div className="start-asset" key={asset.id}>
            <button type="button" title={`播放 ${asset.name}`} onClick={() => onPreviewRange(range)}>
              <span className="start-poster">
                <img src={`${assetPath(project.id, asset.id)}/poster`} alt="" />
                <Icon name="play" size={15} weight="fill" />
              </span>
              <span className="start-file"><strong>{asset.name}</strong>
                <small className="time">{project.rate && stamp(asset.frames, project.rate)}<span className="separator">·</span>{asset.width} × {asset.height}</small>
              </span>
            </button>
            <IconButton icon={included ? "done" : "plus"} label={`${included ? "已引用" : "引用整段"}：${asset.name}`}
              disabled={included} onClick={() => onCompose(range)} />
          </div>;
        })}
        {(sounds.length > 0 || artwork.length > 0) && <div className="start-library">
          {sounds.length > 0 && <button type="button" onClick={() => onAssets("audio")}>
            <Icon name="audio" size={16} />{sounds.length} 段音频
          </button>}
          {artwork.length > 0 && <button type="button" onClick={() => onAssets("cover")}>
            <Icon name="cover" size={16} />{artwork.length} 张图片
          </button>}
        </div>}
      </section>}
    </div>
  </div>;
}

export function Conversation({ project, onPlay, onSelection, onPreviewRange, onAssets }: Props) {
  const log = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  const [away, setAway] = useState(false);
  const last = project.turns.at(-1);
  function jumpToLast() {
    if (log.current) log.current.scrollTop = log.current.scrollHeight;
  }
  useEffect(() => {
    if (pinned.current) jumpToLast();
  }, [project.turns.length, project.covers.length, project.sounds.length, last?.reply, last?.steps.length, last?.revision, last?.status, last?.approval?.id]);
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
    <div className="reading-column" aria-label="消息">
      {project.turns.map((turn) => <Message key={turn.id} project={project} turn={turn} onPlay={onPlay}
        onSelection={onSelection} onPreviewRange={onPreviewRange} onAssets={onAssets} />)}
    </div>
  </div>
    {away && <div className="jump">{last?.approval
      ? <button type="button" className="jump-approval" onClick={jumpToLast}>有操作等待确认<Icon name="latest" size={15} /></button>
      : <IconButton icon="latest" label="回到最新消息" onClick={jumpToLast} />}</div>}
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
  return Object.hasOwn(tools, name) ? tools[name] : name;
}
const markdownElements = ["p", "strong", "em", "ul", "ol", "li", "code", "pre", "blockquote", "hr", "br", "h1", "h2", "h3", "a"];

function Message({ project, turn, onPlay, onSelection, onPreviewRange, onAssets }: {
  project: Project;
  turn: Turn;
  onPlay: Props["onPlay"];
  onAssets: Props["onAssets"];
  onSelection: (selection: Selection) => void;
  onPreviewRange: (selection: Selection) => void;
}) {
  const references = collectTurnSelections(turn.selection, turn.additional_selections);
  const revision = project.revisions.find((entry) => entry.id === turn.revision);
  const result = revision && <VersionResult project={project} revision={revision} onPlay={onPlay} />;
  if (turn.model === null) {
    return <article className="manual-turn">
      <div className="manual-title"><Icon name={turn.user === "调整混音" ? "audio" : "cut"} size={17} /><strong>{turn.user}</strong>
        <TurnReferences project={project} selections={references} onSelection={onSelection} showIcon={false} />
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
  const usage = usageSummary(turn.usage);
  const usageBadge = usage && <span className="token-badge time" title={usage}>{usage}</span>;
  return <article className="turn">
    <div className="user-message" aria-label="你">
      <TurnReferences project={project} selections={references} onSelection={onSelection} />
      {turn.cover && <button type="button" className="reference" onClick={() => onAssets("cover", turn.cover)}>
        <Icon name="cover" size={16} />封面 · {turn.cover.ratio}
      </button>}
      {turn.mix_draft && <button type="button" className="reference" disabled={project.current !== turn.mix_draft.revision_id}
        onClick={() => onAssets("audio", turn.mix_draft?.mix)}>
        <Icon name="audio" size={16} />混音草稿 · {turn.mix_draft.mix.cues.length} 段声音
      </button>}
      <p>{turn.user}</p>
    </div>
    <div className="assistant" role="group" aria-label="Cutline">
      {(turn.steps.length > 0 || usage) && <div className="assistant-head">
        {turn.steps.length > 0 ? <details className="tool-group">
          <summary><Icon name="right" size={13} />{turn.steps.length} 项操作{usageBadge}</summary>
          <ul>{turn.steps.map((step) => <li key={step.id}>
            <span className={`step-dot ${step.status}`} />
            <strong>{toolLabel(step.tool)}</strong><span>{step.summary || "执行中…"}</span>
            {step.detail && <pre className="step-detail">{step.detail}</pre>}
          </li>)}</ul>
        </details> : usageBadge}
      </div>}
      {turn.reply && <div className="reply">
        <Markdown skipHtml unwrapDisallowed allowedElements={markdownElements}
          urlTransform={(url) => parseShotLink(url) ? url : ""}
          components={shotLinkComponents(project, onPreviewRange)}>{turn.reply}</Markdown>
      </div>}
      {turn.notice && <p className="turn-notice">{turn.notice}</p>}
      {turn.status === "running" && !turn.approval && <p className="thinking" role="status"><span className="status-dot working" />{progress}…</p>}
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
      {turn.status === "running" && turn.approval && <ApprovalCard key={turn.approval.id}
        projectId={project.id} turnId={turn.id} approval={turn.approval} />}
    </div>
  </article>;
}

function ApprovalCard({ projectId, turnId, approval }: {
  projectId: string; turnId: string; approval: NonNullable<Turn["approval"]>;
}) {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  async function answer(allow: boolean) {
    if (pending) return;
    setPending(true);
    setError("");
    try {
      await request(`${projectPath(projectId)}/turns/${turnId}/approval`, { id: approval.id, allow });
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : "确认失败，请重试");
      setPending(false);
    }
  }

  return <section className="tool-approval" aria-label="本机操作确认">
    <strong role="status">需要确认：{toolLabel(approval.tool)} · {approval.tool}</strong>
    <p>此操作使用你的系统权限，可能影响项目外的文件。请先检查内容，5 分钟内未确认将自动拒绝。</p>
    <pre tabIndex={0} dir="ltr">{approval.input}</pre>
    <p>运行目录：{approval.cwd}</p>
    {error && <p role="alert">{error}</p>}
    <div>
      <button type="button" disabled={pending} onClick={() => void answer(false)}>拒绝</button>
      <button type="button" disabled={pending} onClick={() => void answer(true)}>仅允许这次</button>
    </div>
  </section>;
}

function plainText(children: ReactNode): string | null {
  if (typeof children === "string" || typeof children === "number") return String(children);
  if (children === null || children === undefined || typeof children === "boolean") return "";
  if (Array.isArray(children)) {
    let text = "";
    for (const child of children) {
      const part = plainText(child);
      if (part === null) return null;
      text += part;
    }
    return text;
  }
  return null;
}

function shotLinkComponents(project: Project, onPreviewRange: Props["onPreviewRange"]): Components {
  return {
    a({ href, children }) {
      const link = resolveShotLink(project, href);
      const text = plainText(children);
      if (!link || text === null) return <span className="reply-link-text">{children}</span>;
      const label = text.trim() || link.label;
      const suffix = text.trim() && text.trim() !== link.label ? `：${text.trim()}` : "";
      const title = `回看 ${link.title}${suffix}`;
      return <button type="button" className="shot-link" title={title} aria-label={title}
        onClick={() => onPreviewRange(link.selection)}>
        <Icon name="play" size={12} weight="fill" />
        <span className="shot-link-label">{label}</span>
        <span className="shot-link-time">{link.timecode.replaceAll(".000", "")}</span>
      </button>;
    },
  };
}

function TurnReferences({ project, selections, onSelection, showIcon = true }: {
  project: Project;
  selections: Selection[];
  onSelection: (selection: Selection) => void;
  showIcon?: boolean;
}) {
  if (!selections.length) return null;
  const numbered = selections.length > 1;
  return <div className="turn-references" role="group" aria-label="引用的选区">
    {selections.map((selection, index) => {
      const { title, content } = selectionLabel(project, selection);
      const order = index + 1;
      return <button key={index} type="button" className="reference turn-reference"
        title={numbered ? `${order}. ${title}` : title}
        aria-label={`${numbered ? `引用 ${order}：` : ""}${title}，点击返回该选区`}
        onClick={() => onSelection(selection)}>
        {numbered && <span className="reference-number" aria-hidden="true">{order}</span>}
        {showIcon && <Icon name="range" size={16} />}
        {content}
      </button>;
    })}
  </div>;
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
  // Keep the time visible even if the filename or caption needs to be truncated.
  function label(name: string, time?: string) {
    return {
      title: time ? `${name} · ${time}` : name,
      content: <><span className="reference-label">{name}</span>
        {time && <span className="reference-time time">{time}</span>}</>,
    };
  }
  if ("asset_id" in selection) {
    const name = project.assets.find((item) => item.id === selection.asset_id)?.name ?? "原始素材";
    if (!project.rate) return label(name);
    return label(name, `${stamp(selection.start_frame, project.rate, true)}–${stamp(selection.end_frame, project.rate, true)}`);
  }
  const revision = project.revisions.find((entry) => entry.id === selection.revision_id);
  if (!revision) return label("时间线选区");
  const start = stamp(selection.start_frame, revision.rate, true);
  if ("caption_id" in selection) {
    const text = revision.captions?.find(c => c.id === selection.caption_id)?.text ?? "";
    return label(`第 ${revision.number} 版 · 字幕「${text}」`, start);
  }
  if ("overlay_id" in selection) {
    const index = revision.overlays?.findIndex(o => o.id === selection.overlay_id) ?? -1;
    return label(`第 ${revision.number} 版 · 叠画 ${index + 1}`, start);
  }
  const index = revision.clips.findIndex((clip) => clip.id === selection.clip_id);
  return label(`第 ${revision.number} 版${index >= 0 ? ` · 片段 ${index + 1}` : ""}`, `${start}–${stamp(selection.end_frame, revision.rate, true)}`);
}
