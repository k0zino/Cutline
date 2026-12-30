import { useEffect, useRef, useState } from "react";
import { projectPath, request, requestResponse, type Credit, type Mix, type Project, type Sound, type SoundCue, type UpdateProject } from "./api";
import { Icon, IconButton } from "./Icon";

interface Hit { name: string; duration_ms: number | null; credit: Credit }
const roles = { music: "配乐", effect: "音效", ambience: "环境声" };
const seconds = (ms: number) => Number((ms / 1000).toFixed(3));
const db = (n: number) => n <= -96 ? "静音" : `${n > 0 ? "+" : ""}${n} dB`;
const license = (credit: Credit) => credit.license === "by" ? "CC BY" : "CC0";

interface Props {
  project: Project;
  disabled: boolean;
  mix: Mix | null;
  onMix: (mix: Mix | null) => void;
  update: UpdateProject;
  playheads: Map<string, number>;
}

export function SoundLibrary({ project, disabled, mix: draft, onMix, update, playheads }: Props) {
  const video = project.revisions.find(v => v.id === project.current);
  const mix = draft ?? video?.mix;
  const total = video ? Math.round(video.frames * 1000 * video.rate.den / video.rate.num) : 0;
  const [expanded, setExpanded] = useState<number | null>(null);
  const [playing, setPlaying] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [progress, setProgress] = useState(0);
  const [query, setQuery] = useState("");
  const [searching, setSearching] = useState(false);
  const [results, setResults] = useState<Hit[] | null>(null);
  const [page, setPage] = useState(1);
  const [hasMore, setHasMore] = useState(false);
  const [notice, setNotice] = useState("");
  const [collecting, setCollecting] = useState("");
  const [includeBy, setIncludeBy] = useState(false);
  const player = useRef<HTMLAudioElement>(null);
  const searchRequest = useRef<AbortController | null>(null);
  const sounds = project.sounds;
  const hasOriginalAudio = !!video && (
    video.clips.some(c => (c.gain_db ?? 0) > -95.9 && project.assets.find(a => a.id === c.asset_id)?.has_audio)
    || (video.overlays ?? []).some(ov => (ov.gain_db ?? -96) > -95.9 && ov.source.kind === "asset" && project.assets.find(a => a.id === ov.source.id)?.has_audio)
  );
  const cueLimitReached = !!mix && mix.cues.length >= 64;
  const hasCredits = video?.mix.cues.some(cue => sounds.find(s => s.id === cue.sound_id)?.credit);
  const dirty = mix && JSON.stringify(mix) !== JSON.stringify(video?.mix);
  const changed = (patch: Partial<Mix>) => {
    if (playing === "trial") setPlaying(null);
    if (mix) {
      const next = { ...mix, ...patch };
      if (!next.cues.some(cue => cue.role === "music")) next.duck_music = false;
      onMix(next);
    }
  };
  useEffect(() => () => searchRequest.current?.abort(), []);

  useEffect(() => {
    const node = player.current;
    if (!node || !playing) return;
    const controller = new AbortController();
    let url: string | undefined;
    async function play(audio: HTMLAudioElement, id: string) {
      setNotice("");
      setLoading(true);
      setProgress(0);
      const path = projectPath(project.id);
      if (id === "trial" || id.startsWith("preview:")) {
        const response = id === "trial"
          ? await requestResponse(`${path}/versions/${video?.id}/audition`, mix, controller.signal)
          : await requestResponse(`${path}/sounds/preview`, { id: id.slice(8) }, controller.signal);
        const data = await response.blob();
        if (controller.signal.aborted) return;
        url = URL.createObjectURL(data);
        audio.src = url;
      } else if (!audio.src.endsWith(id)) {
        audio.src = `${path}/sounds/${id}`;
      }
      await audio.play();
      if (!controller.signal.aborted) setLoading(false);
    }
    void play(node, playing).catch(e => {
      if (controller.signal.aborted) return;
      setNotice(e instanceof Error && !(e instanceof DOMException) ? e.message : "无法播放这条声音");
      setPlaying(null);
    });
    return () => {
      controller.abort();
      node.pause();
      if (url) {
        node.removeAttribute("src");
        URL.revokeObjectURL(url);
      }
    };
  }, [playing, project.id, video?.id]);

  function toggle(id: string, name: string) {
    const active = playing === id;
    return <IconButton label={`${active ? loading ? "取消试听" : "暂停" : "试听"} ${name}`}
      icon={!active ? "play" : loading ? "stop" : "pause"} weight="fill" size={15}
      onClick={() => setPlaying(active ? null : id)} />;
  }
  const seek = loading ? <small role="status">正在准备试听…</small> : <input type="range" className="audio-seek"
    aria-label="试听进度" value={progress} min={0} max={1} step={.001} onChange={e => {
      const audio = player.current;
      if (audio && Number.isFinite(audio.duration)) {
        setProgress(e.target.valueAsNumber);
        audio.currentTime = e.target.valueAsNumber * audio.duration;
      }
    }} />;

  function add(sound: Sound) {
    if (!video || !mix || mix.cues.length >= 64) return;
    const effect = sound.analysis.duration_ms < 8500;
    const head = Math.round((playheads.get(video.id) ?? 0) * 1000 * video.rate.den / video.rate.num);
    const peak = effect ? Math.min(sound.analysis.strongest_ms, sound.analysis.duration_ms - 1) : 0;
    const at_ms = effect ? Math.max(0, head - peak) : 0;
    const in_ms = effect && head > 0 ? Math.max(0, peak - head) : 0;
    const duration_ms = Math.min(sound.analysis.duration_ms - in_ms, total - at_ms);
    const gain = sound.analysis.lufs ?? -16;
    const cue: SoundCue = {
      sound_id: sound.id, role: effect ? "effect" : "music", at_ms, in_ms, sync_ms: Math.min(peak - in_ms, duration_ms - 1), duration_ms,
      gain_db: Math.round(Math.min(6, Math.max(-32, (effect ? -21 : -25) - gain))),
      fade_in_ms: Math.min(effect ? 4 : 250, Math.floor(duration_ms / 4)),
      fade_out_ms: Math.min(effect ? 70 : 800, Math.floor(duration_ms / 4)),
    };
    changed({ cues: [...mix.cues, cue] });
    setExpanded(mix.cues.length);
    setPlaying(null);
    setResults(null);
    requestAnimationFrame(() => document.querySelector(".cue-editor")?.scrollIntoView({ block: "nearest" }));
  }

  async function search(nextPage = 1) {
    if (searching || !query.trim()) return;
    const controller = new AbortController();
    searchRequest.current = controller;
    if (nextPage === 1) {
      setPlaying(null);
      setResults(null);
    }
    setSearching(true);
    setNotice("");
    try {
      const hits = await request<Hit[]>("/api/sounds/search", { query, include_by: includeBy, page: nextPage }, controller.signal);
      if (!controller.signal.aborted) {
        setPage(nextPage);
        setHasMore(hits.length >= 8);
        setResults(prev => nextPage === 1 ? hits : [...(prev ?? []), ...hits.filter(h => !(prev ?? []).some(p => p.credit.id === h.credit.id))]);
      }
    } catch (e) {
      if (!controller.signal.aborted) setNotice(e instanceof Error ? e.message : "搜索失败");
    } finally { if (!controller.signal.aborted) setSearching(false); }
  }
  function resetSearch(value: string) {
    searchRequest.current?.abort();
    setSearching(false);
    setResults(null);
    setPage(1);
    setHasMore(false);
    setQuery(value);
    setNotice("");
    if (results) setPlaying(null);
  }
  async function collect(id: string) {
    setCollecting(id);
    const next = await update("sounds/collect", { id });
    setCollecting("");
    if (next) resetSearch("");
  }

  return <div className="sound-library">
    <audio ref={player} onEnded={() => setPlaying(null)} onPause={e => {
      if (e.currentTarget.paused && !loading) setPlaying(null);
    }} onTimeUpdate={e => {
      const audio = e.currentTarget;
      if (audio.duration > 0) setProgress(audio.currentTime / audio.duration);
    }} />
    <form className="sound-search" onSubmit={e => { e.preventDefault(); void search(1); }}>
      <Icon name="search" size={17} />
      <input value={query} aria-label="搜索音乐或音效" placeholder="在 Openverse 搜索音乐或音效…"
        onChange={e => resetSearch(e.target.value)} />
      {!!query && <>
        <label><input type="checkbox" checked={includeBy} onChange={e => { setIncludeBy(e.target.checked); resetSearch(query); }} />含 CC BY</label>
        <button type="submit" disabled={searching || !query.trim()}>{searching ? "搜索中…" : "搜索"}</button>
        <IconButton label="关闭搜索结果" icon="close" onClick={() => resetSearch("")} />
      </>}
    </form>
    {notice && <p className="studio-error" role="alert">{notice}</p>}
    {results ? <>
      {!results.length && <p className="studio-note">没有找到可下载的声音，可以试试英文关键词。</p>}
      {results.map(hit => {
        const sound = sounds.find(s => s.credit?.id === hit.credit.id);
        const id = sound?.id ?? `preview:${hit.credit.id}`;
        return <div className="sound-row" key={hit.credit.id}>
          {toggle(id, hit.name)}
          <div className="sound-info"><strong title={hit.name}>{hit.name}</strong>
            {playing === id ? seek : <small>{hit.credit.creator} · {hit.credit.source} · {license(hit.credit)}</small>}
          </div>
          {!!hit.duration_ms && <span className="time">{seconds(hit.duration_ms)} s</span>}
          <button type="button" className="plain" disabled={disabled || !!sound}
            onClick={() => void collect(hit.credit.id)}>{sound ? "已添加" : collecting === hit.credit.id ? "读取中…" : "添加"}</button>
        </div>;
      })}
      {hasMore && <div className="studio-line">
        <button type="button" className="plain" disabled={searching} onClick={() => void search(page + 1)}>
          {searching ? "加载中…" : "加载更多结果"}
        </button>
      </div>}
    </> : <>
      {video && mix && <section className="mix-editor">
        <div className="studio-line">
          <h3>第 {video.number} 版混音</h3>
          {dirty && toggle("trial", "混音")}
          <div className="push-end" />
          {dirty ? <>
            <button className="plain" type="button" disabled={disabled} onClick={() => { onMix(null); setExpanded(null); setPlaying(null); }}>还原</button>
            <button type="button" className="studio-primary" disabled={disabled} onClick={() => {
              setPlaying(null);
              void update("edits", { action: "mix", expected_revision: video.id, mix });
            }}>应用混音</button>
          </> : hasCredits && <a className="button plain" href={`${projectPath(project.id)}/versions/${video.id}/credits?download=true`}>
            <Icon name="download" size={15} />来源与署名</a>}
        </div>
        {playing === "trial" && <div className="trial-progress">{seek}</div>}
        {hasOriginalAudio && <div className="studio-line original-level">
          <label>原声<input type="range" min={-96} max={18} value={mix.source_gain_db}
            onChange={e => changed({ source_gain_db: e.target.valueAsNumber })} /></label>
          <span className="time">{db(mix.source_gain_db)}</span>
          {mix.cues.some(c => c.role === "music") && <label className="push-end">
            <input type="checkbox" checked={mix.duck_music} onChange={e => changed({ duck_music: e.target.checked })} />配乐避让原声
          </label>}
        </div>}
        {mix.cues.map((cue, i) => {
          const sound = sounds.find(s => s.id === cue.sound_id)!;
          return <div className="mix-cue" key={i}>
            <div className="studio-line">
              <button className="cue-toggle" aria-expanded={expanded === i} type="button" onClick={() => setExpanded(expanded === i ? null : i)}>
                <Icon name="right" size={14} />{roles[cue.role]}<span>{sound.name}</span>
              </button>
              <span className="time">{seconds(cue.at_ms)} s</span>
              <span className="time">{db(cue.gain_db)}</span>
              <IconButton label={`移除第 ${i + 1} 段声音`} icon="close" size={16}
                onClick={() => { setExpanded(null); changed({ cues: mix.cues.filter((_, j) => j !== i) }); }} />
            </div>
            {expanded === i && <CueEditor cue={cue} sound={sound} total={total}
              onChange={next => changed({ cues: mix.cues.map((c, j) => j === i ? next : c) })} />}
          </div>;
        })}
      </section>}
      <h3>项目声音 <span>{sounds.length}</span></h3>
      {sounds.length ? [...sounds].reverse().map(sound => <div key={sound.id} className="sound-row">
        {toggle(sound.id, sound.name)}
        <div className="sound-info">
          <strong title={sound.name}>{sound.name}</strong>
          {playing === sound.id ? seek : <small title={sound.credit?.page}>{sound.credit ? `${sound.credit.creator} · ${license(sound.credit)}`
            : sound.synth ? "本地合成" : "本地导入"}{sound.analysis.lufs !== null && ` · ${sound.analysis.lufs} LUFS`}</small>
          }
        </div>
        <div className="sound-wave" aria-hidden>{sound.analysis.rms_db.map((n, i) =>
          <i key={i} style={{ height: `${Math.max(4, 100 + n * 1.8)}%` }} />)}</div>
        <span className="time">{seconds(sound.analysis.duration_ms)} s</span>
        {video && <IconButton label={cueLimitReached ? "混音最多 64 段声音" : `加入混音 ${sound.name}`} icon="plus" size={17} disabled={disabled || cueLimitReached} onClick={() => add(sound)} />}
      </div>) : <p className="studio-note">搜索可用声音，或从本地添加音乐和音效。默认只搜 CC0。</p>}
      {!!sounds.length && !video && <p className="studio-note">将视频加入时间线后，即可添加配乐和音效。</p>}
    </>}
  </div>;
}

function CueEditor({ cue, sound, total, onChange }: {
  cue: SoundCue; sound: Sound; total: number; onChange: (cue: SoundCue) => void;
}) {
  const max = sound.analysis.duration_ms;
  function change(patch: Partial<SoundCue>) {
    const next = { ...cue, ...patch };
    next.duration_ms = Math.min(next.duration_ms, max - next.in_ms, total - next.at_ms);
    if (patch.sync_ms === undefined) {
      next.sync_ms = Math.min(next.duration_ms - 1, Math.max(0, cue.sync_ms + cue.in_ms - next.in_ms));
    } else {
      next.sync_ms = Math.min(next.duration_ms - 1, Math.max(0, patch.sync_ms));
    }
    next.fade_out_ms = Math.min(next.fade_out_ms, next.duration_ms);
    next.fade_in_ms = Math.min(next.fade_in_ms, next.duration_ms - next.fade_out_ms);
    onChange(next);
  }
  const field = (label: string, key: "at_ms" | "in_ms" | "sync_ms" | "duration_ms" | "fade_in_ms" | "fade_out_ms", limit: number) =>
    <label>{label} (s)<input type="number" min={key === "duration_ms" ? .001 : 0} max={seconds(limit)} step="0.001"
      key={cue[key]} defaultValue={seconds(cue[key])} onKeyDown={e => { if (e.key === "Enter") e.currentTarget.blur(); }}
      onBlur={e => {
        const value = Math.round(e.target.valueAsNumber * 1000);
        if (Number.isFinite(value) && value >= (key === "duration_ms" ? 1 : 0) && value <= limit) change({ [key]: value });
        else e.target.value = String(seconds(cue[key]));
      }} /></label>;
  return <div className="cue-editor">
    <select value={cue.role} aria-label="声音类型" onChange={e => change({ role: e.target.value as SoundCue["role"] })}>
      {Object.entries(roles).map(([role, text]) => <option key={role} value={role}>{text}</option>)}
    </select>
    {field("成片位置", "at_ms", total - 1)}
    {field("素材起点", "in_ms", max - 1)}
    {field("时长", "duration_ms", Math.min(max - cue.in_ms, total - cue.at_ms))}
    {cue.role === "effect" && field("同步点", "sync_ms", Math.max(0, cue.duration_ms - 1))}
    {field("淡入", "fade_in_ms", cue.duration_ms - cue.fade_out_ms)}
    {field("淡出", "fade_out_ms", cue.duration_ms - cue.fade_in_ms)}
    <label className="cue-level">增益<input type="range" min={-96} max={18} value={cue.gain_db}
      onChange={e => change({ gain_db: e.target.valueAsNumber })} /></label>
  </div>;
}
