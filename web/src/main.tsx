import { useEffect, useLayoutEffect, useMemo, useRef, useState, type DragEvent, type FormEvent } from "react";
import { createRoot } from "react-dom/client";
import * as Tooltip from "@radix-ui/react-tooltip";
import { apiFailureFrom, projectEntry, projectPath, request, requestJson, type Caption, type CaptionSaveResult, type Design, type EditAction, type Entry, type Health, type LibraryTab, type Mix, type Project, type Revision, type Selection, type Turn, type UpdateProject, type WorkspaceSyncResponse } from "./api";
import {
  beginRequest, canApplyFallbackResponse, canApplyRefreshResponse, classifyIncomingProject,
  clearOwnProjection, createOwnWriteState, createRequestGate, diffExternalPending,
  externalChangeNotice, finishRequest, invalidateRequests, isActiveRequest, isFreshProjectSnapshot,
  makeRefreshPreserve, projectCurrentPath, projectEditsPath, projectVersionMeta,
  projectVersionSignature, pruneOwnWriteState, registerOwnProjection, registerOwnTurn,
  shouldKeepTargetOnRefresh, type ExternalPendingVersions, type RefreshPreserve,
} from "./reviewState";
import { newDesign } from "./CoverEditor";
import { DownloadNotice, ExportMenu } from "./ExportMenu";
import { Conversation, selectionLabel, Starters, StartPanel } from "./Conversation";
import { MAX_REFERENCES, referenceKey, referencePayload, restoreReferences, withSelection } from "./draftReferences";
import { Icon, IconButton, modifier } from "./Icon";
import { Navigation, ProjectSearch, ProjectToggle, type Theme, type Panel } from "./Navigation";
import { folderBasename, sidebarLayout } from "./projectNavigation";
import { Preview, type Cue, type PreviewTab, type Target } from "./Preview";
import { ResizeHandle, WorkspaceDialog } from "./Workspace";
import "./style.css";

const wideScreen = "(min-width: 820px)";

function useMedia(query: string) {
  const [matches, setMatches] = useState(() => window.matchMedia(query).matches);
  useLayoutEffect(() => {
    const screen = window.matchMedia(query);
    const resize = () => setMatches(screen.matches);
    screen.addEventListener("change", resize);
    return () => screen.removeEventListener("change", resize);
  }, [query]);
  return matches;
}

interface Appearance {
  theme: Theme;
  sidebar: "auto" | "open" | "closed";
}

function localAppearance(): Appearance {
  const theme = localStorage.getItem("cutline-appearance");
  const sidebar = localStorage.getItem("cutline-sidebar");
  return {
    theme: theme === "light" || theme === "dark" ? theme : "system",
    sidebar: sidebar === "open" || sidebar === "closed" ? sidebar : "auto",
  };
}

function initialPreview(project: Project): PreviewTab | null {
  if (project.assets.length || project.revisions.length) return "monitor";
  if (project.sounds.length || project.artwork.length || project.covers.length) return "assets";
  return null;
}

function App() {
  const [{ theme, sidebar }, setAppearance] = useState(localAppearance);
  const appearanceWrite = useRef<Promise<void> | null>(null);
  function changeAppearance(next: Appearance) {
    setAppearance(next);
    // Apply locally immediately, but keep rapid toggles in order on disk.
    appearanceWrite.current = (appearanceWrite.current ?? Promise.resolve())
      .then(() => request<void>("/api/appearance", next))
      .catch(() => setError("外观已更改，但无法保存到本机。重启后可能恢复原设置。"));
  }
  const [health, setHealth] = useState<Health | null>(null);
  const [entries, setEntries] = useState<Entry[]>([]);
  const [project, setProject] = useState<Project | null>(null);
  const [opening, setOpening] = useState(true);
  const [writing, setWriting] = useState(false);
  const [syncNotice, setSyncNotice] = useState<WorkspaceSyncResponse["summary"]>(null);
  const [importing, setImporting] = useState(false);
  const [dragSource, setDragSource] = useState<"native" | "browser" | null>(null);
  const [error, setError] = useState("");
  const [draft, setDraft] = useState("");
  const [selection, setSelection] = useState<Selection | null>(null);
  const [attached, setAttached] = useState<Selection[]>([]);
  const references = useMemo(() => withSelection(attached, selection), [attached, selection]);
  const tooManyReferences = references.length > MAX_REFERENCES;
  const historicalReference = references.some(item => "revision_id" in item && item.revision_id !== project?.current);
  const [panel, setPanel] = useState<Panel | null>(null);
  const [redo, setRedo] = useState<string[]>([]);
  const [dismissed, setDismissed] = useState<string>();
  const [externalPending, setExternalPending] = useState<ExternalPendingVersions | null>(null);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [searching, setSearching] = useState(false);
  const desktop = useMedia(wideScreen);
  const roomForThree = useMedia("(min-width: 1220px)");
  const [previewTab, setPreviewTab] = useState<PreviewTab | null>(null);
  const [library, setLibrary] = useState<LibraryTab>("video");
  const [cover, setCover] = useState<Design | null>(null);
  const [mix, setMix] = useState<Mix | null>(null);
  const previewOpen = previewTab !== null;
  const togglePreview = () => setPreviewTab(previewOpen ? null : "monitor");
  const { open: sidebarOpen, drawer } = sidebarLayout(desktop, roomForThree, previewOpen, sidebar, drawerOpen);
  const focusToggle = useRef(false);
  function toggleSidebar() {
    if (drawer) {
      setDrawerOpen(!sidebarOpen);
      return;
    }
    const focused = document.activeElement;
    focusToggle.current = !!focused?.matches(":focus-visible") && !!focused.closest(".sidebar-toggle, .navigation");
    changeAppearance({ theme, sidebar: sidebarOpen ? "closed" : "open" });
  }
  useLayoutEffect(() => {
    localStorage.setItem("cutline-sidebar", sidebar);
    document.documentElement.dataset.sidebar = sidebar;
  }, [sidebar]);
  useLayoutEffect(() => {
    if (!drawer) setDrawerOpen(false);
    if (focusToggle.current) document.querySelector<HTMLButtonElement>(".sidebar-toggle")?.focus();
    focusToggle.current = false;
  }, [drawer, sidebarOpen]);
  const [target, setTarget] = useState<(Target & { suggestion?: Selection }) | null>(null);
  const [cue, setCue] = useState<Cue | null>(null);
  const playheads = useRef(new Map<string, number>());
  const filePicker = useRef<HTMLInputElement>(null);
  const composer = useRef<HTMLTextAreaElement>(null);
  const previous = useRef<{ project: string; current: string | null; count: number } | null>(null);
  const projectRef = useRef<Project | null>(project);
  const ownWriteRef = useRef(createOwnWriteState());
  const refreshPreserveRef = useRef<RefreshPreserve | null>(null);
  const refreshGateRef = useRef(createRequestGate());
  const refreshAbortRef = useRef<AbortController | null>(null);
  const fallbackGateRef = useRef(createRequestGate());
  const fallbackAbortRef = useRef<AbortController | null>(null);
  const externalSeqRef = useRef(0);
  const externalPendingRef = useRef<ExternalPendingVersions | null>(null);
  const projectLoadGateRef = useRef(createRequestGate());
  const projectLoadAbortRef = useRef<AbortController | null>(null);
  const busyOpsRef = useRef({ writing: false, importing: false, opening: false });
  const targetRef = useRef<Target | null>(target);
  targetRef.current = target;
  projectRef.current = project;
  externalPendingRef.current = externalPending;
  busyOpsRef.current = { writing, importing, opening };

  const lastTurn = project?.turns.at(-1);
  const busy = lastTurn?.status === "running";
  const externalDiff = useMemo(
    () => externalPending
      ? diffExternalPending(projectVersionMeta(project), externalPending.pending, externalPending.base)
      : null,
    [project, externalPending],
  );
  const current = project?.revisions.find((entry) => entry.id === project.current);
  const nextRedo = project?.revisions.find((entry) => entry.id === redo.at(-1) && entry.parent === project.current);
  const version = target?.kind === "version" ? project?.revisions.find((entry) => entry.id === target.id)
    : target?.kind === "asset" ? undefined : current;
  const asset = target?.kind === "asset" ? project?.assets.find((entry) => entry.id === target.id)
    : !version ? project?.assets[0] : undefined;
  const exportVersion = previewTab === "assets" && library === "audio" ? current : version ?? current;
  const id = project?.id;
  const design = project && (cover ?? project.covers.at(-1)?.design ?? newDesign(project, version ?? asset, playheads.current));

  function openLibrary(tab: LibraryTab, draft?: Design | Mix) {
    if (draft && "background" in draft) setCover(draft);
    if (draft && "cues" in draft) setMix(draft);
    setLibrary(tab);
    setPreviewTab("assets");
  }

  function showScanIssues(next: Project) {
    setSyncNotice(next.workspace_issues?.length && next.workspace_dir ? {
      workspace_dir: next.workspace_dir, added_videos: 0, added_images: 0, added_sounds: 0,
      total_docs: next.workspace_files?.length ?? 0, skipped_errors: next.workspace_issues,
    } : null);
  }

  function cancelActiveFallback() {
    fallbackAbortRef.current?.abort();
    fallbackAbortRef.current = null;
    fallbackGateRef.current = invalidateRequests(fallbackGateRef.current);
  }

  function cancelActiveRefresh() {
    refreshAbortRef.current?.abort();
    refreshAbortRef.current = null;
    refreshGateRef.current = invalidateRequests(refreshGateRef.current);
    cancelActiveFallback();
  }

  function enter(next: Project) {
    showScanIssues(next);
    cancelActiveRefresh();
    ownWriteRef.current = createOwnWriteState();
    // Resume the exact in-flight turn when reopening a project, including
    // its pending confirmation and the terminal update after the decision.
    const running = next.turns.at(-1);
    if (running?.status === "running") {
      ownWriteRef.current = registerOwnTurn(ownWriteRef.current, running.id, "resume", next.current);
    }
    refreshPreserveRef.current = null;
    externalSeqRef.current += 1;
    projectRef.current = next;
    setExternalPending(null);
    setProject(next);
    setDraft(window.sessionStorage.getItem(`cutline-draft-${next.id}`) ?? "");
    setAttached(restoreReferences(next, window.sessionStorage.getItem(`cutline-references-${next.id}`)));
    setRedo([]);
    setSelection(null);
    setTarget(null);
    setCue(null);
    setCover(null);
    setMix(null);
    setLibrary(next.assets.length ? "video" : next.sounds.length ? "audio" : next.artwork.length || next.covers.length ? "cover" : "video");
    setPreviewTab(desktop ? initialPreview(next) : null);
    const url = new URL(window.location.href);
    url.searchParams.set("project", next.id);
    window.history.replaceState(null, "", url);
  }

  useLayoutEffect(() => {
    const scheme = window.matchMedia("(prefers-color-scheme: dark)");
    const apply = () => {
      document.documentElement.classList.toggle("dark", theme === "dark" || (theme === "system" && scheme.matches));
      document.documentElement.dataset.theme = theme;
    };
    apply();
    window.localStorage.setItem("cutline-appearance", theme);
    scheme.addEventListener("change", apply);
    return () => scheme.removeEventListener("change", apply);
  }, [theme]);

  useEffect(() => {
    if (project) setEntries((list) => list.map((entry) => entry.id === project.id ? projectEntry(project) : entry));
  }, [id, project?.name, project?.workspace_dir, project?.assets.length, project?.revisions.length, project?.covers.length, project?.sounds.length, project?.artwork.length]);

  useEffect(() => {
    if (!id) return;
    const key = `cutline-draft-${id}`;
    if (draft) window.sessionStorage.setItem(key, draft);
    else window.sessionStorage.removeItem(key);
  }, [id, draft]);

  useEffect(() => {
    if (!id) return;
    const key = `cutline-references-${id}`;
    const saved = draft && !tooManyReferences ? references : attached;
    if (saved.length) window.sessionStorage.setItem(key, JSON.stringify(saved));
    else window.sessionStorage.removeItem(key);
  }, [id, !!draft, references, tooManyReferences, attached]);

  useEffect(() => {
    document.title = project?.name ? `${project.name} · Cutline` : "Cutline";
  }, [project?.name]);

  useEffect(() => {
    let active = true;
    void (async () => {
      try {
        const [status, list, saved] = await Promise.all([
          request<Health>("/api/status"),
          request<Entry[]>("/api/projects"),
          request<Appearance | null>("/api/appearance").catch(() => null),
        ]);
        if (!active) return;
        if (saved && !appearanceWrite.current) setAppearance(saved);
        setHealth(status);
        const requested = new URLSearchParams(window.location.search).get("project");
        const entry = list.find((item) => item.id === requested) ?? list[0];
        const next = entry
          ? await request<Project>(projectPath(entry.id))
          : await request<Project>("/api/projects", {});
        if (!active) return;
        setEntries(list.length ? list : [projectEntry(next)]);
        enter(next);
      } catch (reason) {
        if (active) setError(message(reason));
      } finally {
        if (active) setOpening(false);
      }
    })();
    return () => { active = false; };
  }, []);

  useEffect(() => () => {
    refreshAbortRef.current?.abort();
    fallbackAbortRef.current?.abort();
    projectLoadAbortRef.current?.abort();
    refreshGateRef.current = invalidateRequests(refreshGateRef.current);
    fallbackGateRef.current = invalidateRequests(fallbackGateRef.current);
    projectLoadGateRef.current = invalidateRequests(projectLoadGateRef.current);
  }, []);

  function reconcileExternalPending(next: Project) {
    cancelActiveFallback();
    const nextMeta = projectVersionMeta(next);
    setExternalPending((pending) => pending && nextMeta
      && diffExternalPending(nextMeta, pending.pending, pending.base).changed
      ? pending : null);
  }

  function handleIncomingProject(incoming: Project) {
    const current = projectRef.current;
    if (!current || current.id !== incoming.id) return;
    if (!isFreshProjectSnapshot(
      projectVersionMeta(current), projectVersionMeta(incoming),
      externalPendingRef.current?.pending,
    )) return;
    const result = classifyIncomingProject(ownWriteRef.current, current, incoming);
    ownWriteRef.current = result.state;
    if (result.kind === "own" && result.apply) {
      projectRef.current = incoming;
      setProject(incoming);
      // Keep only a pending external change that is genuinely still unseen;
      // own revisions must never be presented as external rollbacks/removals.
      reconcileExternalPending(incoming);
      return;
    }
    if (result.kind === "external") {
      externalSeqRef.current += 1;
      const currentMeta = projectVersionMeta(current);
      const incomingMeta = projectVersionMeta(incoming);
      setExternalPending(currentMeta && incomingMeta
        ? { base: currentMeta, pending: incomingMeta } : null);
      return;
    }
    // "none" snapshots (duplicates/old fallback polls) never clear a pending
    // external banner; only an explicit successful refresh may clear it.
  }

  useEffect(() => {
    if (!id) return;
    const path = projectPath(id);
    let closed = false;
    let fallbackTimer: number | undefined;
    const source = new EventSource(`${path}/events?delta=true`);
    source.addEventListener("turn", event => {
      if (closed) return;
      try {
        const turn = JSON.parse(event.data) as Turn;
        setProject(previous => {
          if (previous?.id !== id || previous.turns.at(-1)?.id !== turn.id) return previous;
          return { ...previous, turns: [...previous.turns.slice(0, -1), turn] };
        });
      } catch {
        // Ignore malformed turn frames.
      }
    });
    source.onmessage = (event) => {
      if (closed) return;
      try {
        const next = JSON.parse(event.data) as Project;
        handleIncomingProject(next);
      } catch {
        // Ignore malformed SSE frames.
      }
    };
    source.onerror = () => {
      if (closed || fallbackTimer !== undefined) return;
      fallbackTimer = window.setTimeout(async () => {
        fallbackTimer = undefined;
        const current = projectRef.current;
        if (closed || !current || current.id !== id
          || refreshGateRef.current.active || projectLoadGateRef.current.active
          || busyOpsRef.current.writing || busyOpsRef.current.importing || busyOpsRef.current.opening) return;
        const currentMeta = projectVersionMeta(current);
        if (!currentMeta) return;
        const startedSignature = projectVersionSignature(currentMeta);
        const startedExternalSeq = externalSeqRef.current;
        const started = beginRequest(fallbackGateRef.current, id, "sse_fallback");
        fallbackGateRef.current = started.gate;
        if (started.supersededToken !== null) fallbackAbortRef.current?.abort();
        const controller = new AbortController();
        fallbackAbortRef.current = controller;
        const token = started.token;
        try {
          const next = await requestJson<Project>(path, undefined, controller.signal);
          if (closed) return;
          const live = projectRef.current;
          if (!live || live.id !== id) return;
          const liveMeta = projectVersionMeta(live);
          if (!canApplyFallbackResponse(
            fallbackGateRef.current, token, id, live.id,
            startedSignature, projectVersionSignature(liveMeta),
            startedExternalSeq, externalSeqRef.current, controller.signal.aborted,
          )) return;
          if (!isFreshProjectSnapshot(
            liveMeta, projectVersionMeta(next), externalPendingRef.current?.pending,
          )) return;
          handleIncomingProject(next);
        } catch {
          // EventSource reconnects automatically.
        } finally {
          if (fallbackAbortRef.current === controller) fallbackAbortRef.current = null;
          fallbackGateRef.current = finishRequest(fallbackGateRef.current, token);
        }
      }, 600);
    };
    return () => {
      closed = true;
      source.close();
      if (fallbackTimer !== undefined) window.clearTimeout(fallbackTimer);
      fallbackAbortRef.current?.abort();
      fallbackAbortRef.current = null;
      fallbackGateRef.current = invalidateRequests(fallbackGateRef.current);
    };
  }, [id]);

  function rememberOwnTurn(next: Project, kind: string, expectedParent: string | null) {
    const last = next.turns?.at(-1);
    if (!last) return;
    const current = projectRef.current;
    if (current?.turns?.some((turn) => turn.id === last.id) || !!ownWriteRef.current.turns[last.id]) return;
    if (last.status !== "running") return;
    ownWriteRef.current = registerOwnTurn(ownWriteRef.current, last.id, kind, expectedParent);
  }

  useEffect(() => {
    if (!project) return;
    const old = previous.current;
    previous.current = { project: project.id, current: project.current, count: project.revisions.length };
    const preserve = refreshPreserveRef.current;
    refreshPreserveRef.current = null;
    const keepTarget = shouldKeepTargetOnRefresh(preserve, projectVersionMeta(project), target?.id ?? null);
    if (old?.project !== project.id || old.current === project.current) return;
    if (keepTarget) return;
    setMix(null);
    if (old.count < project.revisions.length) setRedo([]);
    setTarget(null);
    if (current && selection && "revision_id" in selection && selection.revision_id === current.id) {
      setCue({ id: current.id, frame: selection.start_frame, play: false });
      if (previewOpen) setPreviewTab("monitor");
      return;
    }
    setSelection(null);
    if (current && current.turn_id === lastTurn?.id) {
      setCue({ id: current.id, frame: beforeChange(current), play: false });
      if ((desktop || previewOpen) && previewTab !== "review") setPreviewTab("monitor");
    } else {
      setCue(null);
    }
  }, [project]);

  useEffect(() => {
    const latest = project?.covers.at(-1);
    if (latest?.turn_id && latest.turn_id === lastTurn?.id && previewTab === "assets" && library === "cover") {
      setCover(latest.design);
    }
  }, [project?.covers.at(-1)?.id]);

  async function changeProject(next?: string) {
    if (opening || writing || importing) return;
    setDrawerOpen(false);
    setSearching(false);
    if (next && next === project?.id) return;
    cancelActiveRefresh();
    const targetKey = next ?? "__new_project__";
    const started = beginRequest(projectLoadGateRef.current, targetKey, "open_project");
    projectLoadGateRef.current = started.gate;
    if (started.supersededToken !== null) projectLoadAbortRef.current?.abort();
    const controller = new AbortController();
    projectLoadAbortRef.current = controller;
    const token = started.token;
    setOpening(true);
    setError("");
    try {
      const loaded = next
        ? await request<Project>(projectPath(next), undefined, controller.signal)
        : await request<Project>("/api/projects", {}, controller.signal);
      if (!isActiveRequest(projectLoadGateRef.current, token, targetKey, controller.signal.aborted)) return;
      if (!next) setEntries((list) => [projectEntry(loaded), ...list]);
      enter(loaded);
    } catch (reason) {
      if (!isActiveRequest(projectLoadGateRef.current, token, targetKey, controller.signal.aborted)) return;
      setError(message(reason));
    } finally {
      const stillActive = isActiveRequest(projectLoadGateRef.current, token, targetKey, controller.signal.aborted);
      if (projectLoadAbortRef.current === controller) projectLoadAbortRef.current = null;
      projectLoadGateRef.current = finishRequest(projectLoadGateRef.current, token);
      if (stillActive) setOpening(false);
    }
  }

  function handleWorkspaceUpdated({ project: next, summary }: WorkspaceSyncResponse) {
    if (projectRef.current && projectRef.current.id !== next.id) return;
    projectRef.current = next;
    setProject(next);
    setSyncNotice(summary);
    if (!summary || (project?.assets.length && !summary.added_videos)) return;
    if (next.assets.length) {
      setLibrary("video");
      if (window.matchMedia(wideScreen).matches) setPreviewTab((tab) => tab ?? "monitor");
      if (!next.current) openTarget({ kind: "asset", id: next.assets[0].id });
    } else if (next.sounds.length) {
      openLibrary("audio");
    } else if (next.artwork.length) {
      openLibrary("cover");
    }
  }

  async function syncBoundWorkspace() {
    if (!project?.workspace_dir || opening || writing || importing || busy) return;
    const projectId = project.id;
    setImporting(true);
    setError("");
    try {
      const res = await request<WorkspaceSyncResponse>(`${projectPath(projectId)}/workspace`, { action: "sync" });
      if (projectRef.current?.id !== projectId) return;
      handleWorkspaceUpdated(res);
    } catch (reason) {
      if (projectRef.current?.id === projectId) setError(message(reason));
    } finally {
      setImporting(false);
    }
  }

  async function importFiles(files: File[] | { token: string }) {
    if (!project || !canImport || (Array.isArray(files) && !files.length)) return;
    const projectId = project.id;
    setImporting(true);
    setError("");
    const errors: string[] = [];
    let next = project;
    try {
      if (Array.isArray(files)) {
        for (const file of files) {
          const form = new FormData();
          form.append("file", file);
          try {
            const type = /\.(mp3|wav|ogg|flac|aac|m4a)$/i.test(file.name) ? "sounds"
              : /\.(png|jpe?g)$/i.test(file.name) ? "artwork" : "assets";
            next = await request<Project>(`${projectPath(projectId)}/${type}`, form);
            if (projectRef.current?.id !== projectId) return;
            projectRef.current = next;
            setProject(next);
          } catch (reason) {
            errors.push(`${file.name}: ${message(reason)}`);
          }
        }
      } else {
        const result = await request<{ project: Project; errors: string[] }>(`${projectPath(projectId)}/drop`, files);
        if (projectRef.current?.id !== projectId) return;
        projectRef.current = next = result.project;
        setProject(next);
        errors.push(...result.errors);
      }
      if (projectRef.current?.id !== projectId) return;
      const first = next.assets[project.assets.length];
      const image = next.artwork.length > project.artwork.length && next.artwork.at(-1);
      if (image) {
        setCover({ ...(design ?? newDesign(next, undefined, playheads.current)!),
          background: { kind: "image", id: image.id }, zoom: 100, focus_x: 50, focus_y: 50 });
      }
      if (first) {
        setLibrary("video");
        if (window.matchMedia(wideScreen).matches) setPreviewTab((tab) => tab ?? "monitor");
        if (!current) openTarget({ kind: "asset", id: first.id });
      } else if (next.sounds.length > project.sounds.length) openLibrary("audio");
      else if (image) openLibrary("cover");
      if (errors.length) setError(errors.join("\n"));
    } catch (reason) {
      if (projectRef.current?.id === projectId) setError(message(reason));
    } finally {
      setImporting(false);
    }
  }

  function drop(event: DragEvent<HTMLElement>) {
    event.preventDefault();
    if (dragSource === "native") return; // Tauri delivers the batch with a one-use token.
    setDragSource(null);
    void importFiles(Array.from(event.dataTransfer.files));
  }

  function openTarget(next: Target, frame?: number, play = false, endFrame?: number) {
    setTarget(next);
    setCue(frame === undefined ? null : { id: next.id, frame, play, endFrame });
    setSelection(null);
  }

  function playVersion(revision: Revision, frame = beforeChange(revision)) {
    setPreviewTab("monitor");
    openTarget({ kind: "version", id: revision.id }, frame, true);
  }

  function showReference(reference: Selection, play: boolean) {
    const next: Target = "asset_id" in reference ? { kind: "asset", id: reference.asset_id }
      : { kind: "version", id: reference.revision_id };
    setPreviewTab("monitor");
    // A suggested shot is an editable range on the monitor. It only joins
    // the draft when explicitly attached or adjusted by the user.
    setTarget(play ? { ...next, suggestion: reference } : next);
    setCue({ id: next.id, frame: reference.start_frame, play, endFrame: reference.end_frame });
    if (!play) setSelection(reference);
  }

  function selectRange(range: Selection | null) {
    if (target?.suggestion) {
      setTarget(current => current?.suggestion ? { kind: current.kind, id: current.id } : current);
      if (!range) return;
    }
    setSelection(range);
  }

  function attachReference(reference: Selection, select = true) {
    const next = withSelection(references, reference);
    if (next.length > MAX_REFERENCES) {
      setError(`每条消息最多引用 ${MAX_REFERENCES} 段，请先移除一段。`);
      return;
    }
    setAttached(next);
    if (select) selectRange(reference);
    if (!desktop) setPreviewTab(null);
    requestAnimationFrame(() => composer.current?.focus());
  }

  function removeReference(reference: Selection) {
    const key = referenceKey(reference);
    setAttached(current => current.filter(item => referenceKey(item) !== key));
    if (selection && referenceKey(selection) === key) setSelection(null);
  }

  function suggest(text: string) {
    setDraft(current => current ? `${current.trimEnd()}\n${text}` : text);
    composer.current?.focus();
  }

  const update: UpdateProject = async (path, data, signal) => {
    if (!project || busy || disabled) return null;
    cancelActiveFallback();
    const projectId = project.id;
    const expectedParent = project.current ?? null;
    setWriting(true);
    setError("");
    try {
      const next = await request<Project>(`${projectPath(projectId)}/${path}`, data, signal);
      if (projectRef.current?.id !== projectId) return null;
      rememberOwnTurn(next, "manual_edit", expectedParent);
      projectRef.current = next;
      setProject(next);
      reconcileExternalPending(next);
      return next;
    } catch (reason) {
      if (!signal?.aborted && projectRef.current?.id === projectId) setError(message(reason));
      return null;
    } finally {
      setWriting(false);
    }
  };

  function edit(action: EditAction, reference: Selection) {
    void update("edits", { action, selection: reference, expected_revision: project?.current });
  }

  function manualEdit(payload: Record<string, unknown>) {
    void update("edits", { expected_revision: project?.current, ...payload });
  }

  async function send(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const user = draft.trim();
    if (!project || !user || busy || disabled || tooManyReferences) return;
    if (!health?.model_ready) {
      setPanel("settings");
      return;
    }
    cancelActiveFallback();
    const projectId = project.id;
    const expectedParent = project.current ?? null;
    setWriting(true);
    setError("");
    try {
      const next = await request<Project>(`${projectPath(projectId)}/turns`, {
        text: user, ...referencePayload(references),
        cover: previewTab === "assets" && library === "cover" ? design : undefined,
        mix_draft: previewTab === "assets" && library === "audio" && current && mix &&
          JSON.stringify(mix) !== JSON.stringify(current.mix) ? { revision_id: current.id, mix } : undefined,
      });
      if (projectRef.current?.id !== projectId) return;
      rememberOwnTurn(next, "chat", expectedParent);
      projectRef.current = next;
      setProject(next);
      reconcileExternalPending(next);
      showScanIssues(next);
      setDraft(current => current === draft ? "" : current);
      setAttached(current => current === attached ? [] : current);
      setSelection(current => current === selection ? null : current);
    } catch (reason) {
      if (projectRef.current?.id === projectId) setError(message(reason));
    } finally {
      setWriting(false);
    }
  }

  async function stop() {
    if (!project || !lastTurn || !busy || writing) return;
    const projectId = project.id;
    setWriting(true);
    try {
      await request(`${projectPath(projectId)}/turns/${lastTurn.id}/stop`, {});
    } catch (reason) {
      if (projectRef.current?.id === projectId) setError(message(reason));
    } finally {
      setWriting(false);
    }
  }

  async function activate(revision: string | null, action: "undo" | "redo" | "switch" = "switch") {
    if (!project || busy || writing || importing || opening) return;
    cancelActiveFallback();
    const projectId = project.id;
    const expectedParent = project.current ?? null;
    const registered = registerOwnProjection(ownWriteRef.current, "activate", expectedParent, revision);
    ownWriteRef.current = registered.state;
    setWriting(true);
    setError("");
    try {
      const next = await requestJson<Project>(projectCurrentPath(projectId), {
        expected_revision: project.current, revision,
      });
      if (projectRef.current?.id !== projectId) return;
      ownWriteRef.current = pruneOwnWriteState(
        clearOwnProjection(ownWriteRef.current, registered.token), next);
      setTarget(null);
      setCue(null);
      setExternalPending(null);
      if (action === "undo" && current) setRedo([...redo, current.id]);
      else setRedo(action === "redo" ? redo.slice(0, -1) : []);
      projectRef.current = next;
      setProject(next);
    } catch (reason) {
      if (projectRef.current?.id === projectId) setError(apiFailureFrom(reason).message);
    } finally {
      ownWriteRef.current = clearOwnProjection(ownWriteRef.current, registered.token);
      setWriting(false);
    }
  }

  async function refreshProjectFromServer(preferredRevisionId?: string): Promise<boolean> {
    const activeProject = projectRef.current;
    if (!project || !activeProject || activeProject.id !== project.id || opening
      || projectLoadGateRef.current.active) return false;
    cancelActiveFallback();
    const projectId = project.id;
    const expectedParent = project.current ?? null;
    const startedSignature = projectVersionSignature(projectVersionMeta(project));
    const startedExternalSeq = externalSeqRef.current;
    const started = beginRequest(refreshGateRef.current, projectId, "refresh_project");
    refreshGateRef.current = started.gate;
    if (started.supersededToken !== null) refreshAbortRef.current?.abort();
    const controller = new AbortController();
    refreshAbortRef.current = controller;
    const token = started.token;
    const registered = preferredRevisionId
      ? registerOwnProjection(ownWriteRef.current, "refresh", expectedParent, preferredRevisionId)
      : null;
    if (registered) ownWriteRef.current = registered.state;
    setError("");
    try {
      const next = await requestJson<Project>(projectPath(projectId), undefined, controller.signal);
      const currentProject = projectRef.current;
      const currentSignature = projectVersionSignature(projectVersionMeta(currentProject));
      if (!canApplyRefreshResponse(
        refreshGateRef.current, token, projectId, currentProject?.id ?? null,
        startedSignature, currentSignature, controller.signal.aborted,
      )) {
        return false;
      }
      const nextMeta = projectVersionMeta(next);
      const preferredExists = !!preferredRevisionId
        && next.revisions.some((revision) => revision.id === preferredRevisionId);
      const keepId = preferredExists ? preferredRevisionId : (targetRef.current?.id ?? null);
      refreshPreserveRef.current = nextMeta && keepId ? makeRefreshPreserve(nextMeta, keepId) : null;
      if (preferredExists) {
        setTarget({ kind: "version", id: preferredRevisionId! });
        setSelection(null);
        setCue(null);
      }
      ownWriteRef.current = pruneOwnWriteState(ownWriteRef.current, next);
      projectRef.current = next;
      setProject(next);
      setExternalPending((pending) => {
        if (startedExternalSeq === externalSeqRef.current) return null;
        if (!pending) return null;
        const nextMeta = projectVersionMeta(next);
        return nextMeta && diffExternalPending(nextMeta, pending.pending, pending.base).changed ? pending : null;
      });
      return true;
    } catch (reason) {
      if (canApplyRefreshResponse(
        refreshGateRef.current, token, projectId, projectRef.current?.id ?? null,
        startedSignature, projectVersionSignature(projectVersionMeta(projectRef.current)), controller.signal.aborted,
      )) {
        setError(apiFailureFrom(reason).message);
      }
      return false;
    } finally {
      if (registered) ownWriteRef.current = clearOwnProjection(ownWriteRef.current, registered.token);
      if (refreshAbortRef.current === controller) refreshAbortRef.current = null;
      refreshGateRef.current = finishRequest(refreshGateRef.current, token);
    }
  }

  async function saveCaptionEdit(revisionId: string, captions: Caption[]): Promise<CaptionSaveResult> {
    if (!project || busy || writing || importing || opening) {
      return {
        ok: false,
        failure: { code: "conflict", message: "当前正在处理其他操作，请稍后再试", retryable: true },
      };
    }
    cancelActiveFallback();
    const projectId = project.id;
    setWriting(true);
    setError("");
    try {
      const next = await requestJson<Project>(projectEditsPath(projectId), {
        expected_revision: revisionId,
        action: "captions",
        captions,
      });
      if (projectRef.current?.id !== projectId) {
        return { ok: false, failure: { code: "stale_project", message: "项目已切换，字幕结果已丢弃", retryable: false } };
      }
      rememberOwnTurn(next, "caption", revisionId);
      projectRef.current = next;
      setProject(next);
      reconcileExternalPending(next);
      return { ok: true, project: next };
    } catch (reason) {
      return { ok: false, failure: apiFailureFrom(reason) };
    } finally {
      setWriting(false);
    }
  }

  const missingEngines = health ? [
    !health.engines.ffmpeg && "FFmpeg",
    !health.engines.ffprobe && "FFprobe",
  ].filter(Boolean) : [];
  const disabled = opening || writing || importing;
  const canImport = !!project && !disabled && !busy;
  useLayoutEffect(() => {
    function nativeDrop(event: Event) {
      const detail: unknown = (event as CustomEvent).detail;
      if (typeof detail !== "string") return;
      setDragSource(detail === "enter" ? "native" : null);
      if (detail === "enter" || detail === "leave") return;
      if (canImport) void importFiles({ token: detail });
      else setError("请等当前操作完成后再拖入素材。");
    }
    window.addEventListener("cutline:drop", nativeDrop);
    return () => window.removeEventListener("cutline:drop", nativeDrop);
  });
  const manualRun = busy && lastTurn.model === null;
  const manualFailure = lastTurn?.model === null && lastTurn.status === "failed" && lastTurn.id !== dismissed ? lastTurn.notice : null;
  const chooseFiles = () => filePicker.current?.click();
  const welcome = !project?.turns.length && (!project || !initialPreview(project));
  const startPage = welcome && !previewOpen;
  const appClasses = ["app", sidebarOpen && !drawer && "with-navigation", previewOpen && project && "with-preview"].filter(Boolean).join(" ");
  const showProjects = (!sidebarOpen || drawer) && <ProjectToggle expanded={sidebarOpen} onToggle={toggleSidebar} />;

  const keydownRef = useRef<(event: KeyboardEvent) => void>(() => {});
  keydownRef.current = (event: KeyboardEvent) => {
    if (panel || !project || event.isComposing || event.defaultPrevented || document.querySelector("[role=menu]")) return;
    if (!(event.metaKey || event.ctrlKey) || event.altKey) return;
    const key = event.key.toLowerCase();
    if (key === "k" && !event.shiftKey && !disabled) {
      event.preventDefault();
      if (!event.repeat) setSearching(!searching);
      return;
    }
    if (searching || (drawerOpen && (key !== "b" || event.shiftKey))) return;
    switch (key) {
      case "o":
        if (event.shiftKey) return;
        if (!event.repeat && canImport) chooseFiles();
        break;
      case "b":
        if (!event.repeat) {
          if (event.shiftKey) togglePreview();
          else toggleSidebar();
        }
        break;
      case "/": setPanel("keys"); break;
      case "z":
        if (event.target instanceof HTMLElement && event.target.closest("input, textarea, [contenteditable=true]")) return;
        if (!event.shiftKey && current) void activate(current.parent, "undo");
        if (event.shiftKey && nextRedo) void activate(nextRedo.id, "redo");
        break;
      default: return;
    }
    event.preventDefault();
  };

  useEffect(() => {
    const handler = (event: KeyboardEvent) => keydownRef.current(event);
    window.addEventListener("keydown", handler);
    return () => window.removeEventListener("keydown", handler);
  }, []);

  const issues = syncNotice?.skipped_errors ?? [];
  const externalBanner = externalPending && externalDiff?.changed && <div className="banner external-banner" role="status">
    <div>
      <strong>检测到外部更新</strong>
      <p>{externalChangeNotice(externalDiff)}</p>
    </div>
    <button type="button" className="plain" disabled={opening || writing || importing}
      onClick={() => void refreshProjectFromServer()}>刷新项目</button>
    <IconButton icon="close" label="忽略外部更新提示" onClick={() => setExternalPending(null)} />
  </div>;
  const scanResult = syncNotice && <div className={`banner scan-result${issues.length ? " has-issues" : ""}`} role="status">
    <div>
      <span>{syncNotice.added_videos + syncNotice.added_sounds + syncNotice.added_images > 0
        ? `新增 ${syncNotice.added_videos} 个视频、${syncNotice.added_sounds} 个音频、${syncNotice.added_images} 张图片`
        : issues.length ? "工作区扫描" : "没有新增素材"} · {syncNotice.total_docs} 份文稿</span>
      {issues.length > 0 && <details open={issues.length <= 2}>
        <summary>{issues.length} 项需要处理</summary>
        <ul>{issues.map((issue, i) => <li key={i}>{issue}</li>)}</ul>
      </details>}
    </div>
    {issues.length > 0 && <button type="button" disabled={!canImport} onClick={() => void syncBoundWorkspace()}>重试</button>}
    <IconButton icon="close" label="关闭扫描结果" onClick={() => setSyncNotice(null)} />
  </div>;

  const projectTitle = <div className="head-title-group">
    <h1><button type="button" aria-haspopup="dialog" aria-keyshortcuts="Control+k Meta+k"
      title={project ? `${project.name} · 搜索并切换项目` : undefined}
      disabled={!project || disabled} onClick={() => setSearching(true)}>
      <span>{project?.name ?? (opening ? "正在打开…" : "剪辑项目")}</span><Icon name="down" size={14} />
    </button></h1>
    <IconButton className="rename-project" icon="edit" size={16} label="重命名项目"
      disabled={!project || busy || disabled} onClick={() => setPanel("rename")} />
  </div>;

  const editActions = <div className="top-actions">
    {project?.revisions.length ? <div className="version-actions">
      <IconButton label="撤销当前版本" icon="undo" shortcut="Ctrl Z" disabled={disabled || busy || !current}
        onClick={() => current && void activate(current.parent, "undo")} />
      <IconButton label="重做版本" icon="redo" shortcut="Ctrl Shift Z" disabled={disabled || busy || !nextRedo}
        onClick={() => nextRedo && void activate(nextRedo.id, "redo")} />
    </div> : null}
    {project && (exportVersion || previewOpen) && <ExportMenu projectId={project.id} version={exportVersion} />}
  </div>;

  return <Tooltip.Provider delayDuration={400} skipDelayDuration={150}>
    <main className={appClasses}
      onDragOver={(event) => {
        if (!event.dataTransfer.types.includes("Files")) return;
        event.preventDefault();
        setDragSource(source => source ?? "browser");
      }}
      onDragLeave={(event) => {
        // WebKitGTK can send a null relatedTarget between children. Only
        // Tauri's window-level leave or drop ends a native file drag.
        if (dragSource !== "browser") return;
        if (!(event.relatedTarget instanceof Node) || !event.currentTarget.contains(event.relatedTarget)) setDragSource(null);
      }}
      onDrop={drop}>
      {sidebarOpen && <Navigation entries={entries} current={id} busy={busy} disabled={disabled}
        theme={theme} onTheme={theme => changeAppearance({ theme, sidebar })}
        autoHide={sidebar === "auto"} onAutoHide={auto => changeAppearance({ theme, sidebar: auto ? "auto" : "open" })}
        drawer={drawer} onToggle={toggleSidebar} onPanel={setPanel} onSearch={() => setSearching(true)}
        onOpen={(id) => void changeProject(id)} />}
      {searching && <ProjectSearch entries={entries} current={id} onClose={() => setSearching(false)}
        onOpen={(id) => void changeProject(id)} />}

      <section className={`chat${welcome ? " welcome" : ""}`} aria-label="剪辑对话">
        <header className="chat-head">
          {(desktop || !previewOpen) && showProjects && <div className="head-projects">
            {showProjects}
            <IconButton label="新建剪辑" icon="new" size={20} disabled={disabled} onClick={() => void changeProject()} />
          </div>}
          {!startPage && projectTitle}
          {!previewOpen && editActions}
          <IconButton label="切换预览侧栏" icon="panel" size={21} shortcut="Ctrl Shift B" aria-pressed={previewOpen}
            disabled={!project} onClick={togglePreview} />
        </header>
        {(desktop || !previewOpen) && externalBanner}
        {(desktop || !previewOpen) && scanResult}
        {error && (desktop || !previewOpen) && <div className="banner error" role="alert">
          <span>{error}</span>
          {project
            ? <IconButton icon="close" label="关闭错误" onClick={() => setError("")} />
            : <button type="button" className="plain" onClick={() => window.location.reload()}>重试</button>}
        </div>}
        {missingEngines.length > 0 && <div className="banner">
          找不到 {missingEngines.join(" / ")}。安装或指定引擎路径后重启 Cutline。
        </div>}
        <div className="chat-body">
          {project?.turns.length ? <Conversation key={project.id} project={project}
            onAssets={openLibrary} onPlay={playVersion} onSelection={range => showReference(range, false)}
            onPreviewRange={range => showReference(range, true)} />
            : !welcome && project && <StartPanel project={project} onAssets={openLibrary}
              onPreviewRange={range => showReference(range, true)} onCompose={range => attachReference(range, false)} attached={attached} />}
          <div className="compose-area">
            {startPage && <div className="welcome-title">{projectTitle}</div>}
            <form className="composer" onSubmit={(event) => void send(event)}>
              {!!references.length && project && <div className="draft-references" role="group" aria-label="本次引用">
                {references.map((range, index) => {
                  const { title, content } = selectionLabel(project, range);
                  const pending = index >= attached.length;
                  return <span className="draft-reference" key={referenceKey(range)}>
                    <button type="button" className="plain reference-jump" title={title}
                      onClick={() => {
                        if (!pending && !tooManyReferences) setAttached(references);
                        showReference(range, false);
                      }}>
                      {references.length > 1 ? <b>{index + 1}</b> : <Icon name="range" size={14} />}
                      {content}
                    </button>
                    {pending && !tooManyReferences && <button type="button" className="plain keep-reference"
                      title="固定这段引用，再选下一段" onClick={() => attachReference(range)}>固定</button>}
                    <IconButton label={references.length > 1 ? `移除第 ${index + 1} 段引用` : "移除选区引用"}
                      icon="close" onClick={() => removeReference(range)} />
                  </span>;
                })}
              </div>}
              {tooManyReferences ? <p className="reference-note" role="alert">最多引用 {MAX_REFERENCES} 段，请移除一段后再发送。</p>
                : historicalReference && <p className="reference-note" role="status">包含历史版本，可以讨论。要剪辑，请只引用当前版本或原始素材。</p>}
              <textarea ref={composer} aria-label="剪辑要求" value={draft} rows={2} maxLength={4000}
                placeholder={references.length > 1 ? "比如：用第 1 段的声音，配第 2 段的画面…"
                  : references.length ? "这段怎么改？" : project?.turns.length ? "继续调整…"
                    : project?.assets.length ? "写下剪辑要求…" : "写下剪辑要求，或拖入素材…"}
                onChange={(event) => setDraft(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === "Escape" && !event.nativeEvent.isComposing) {
                    if (references.length > attached.length) setSelection(null);
                    else event.currentTarget.blur();
                  }
                  if (event.key === "Enter" && !event.shiftKey && !event.nativeEvent.isComposing) {
                    event.preventDefault();
                    event.currentTarget.form?.requestSubmit();
                  }
                }} />
              <div className="composer-actions">
                <button type="button" className="composer-import" disabled={!canImport} onClick={chooseFiles}
                  aria-label="从本机导入素材（可多选）" aria-keyshortcuts="Control+o Meta+o"
                  title={`从本机导入素材（可多选） · ${modifier} O`}>
                  <Icon name="plus" size={17} /><span>导入素材</span>
                  {startPage && <kbd>{modifier} O</kbd>}
                </button>
                <div className="composer-inputs">
                  {importing && <span role="status" className="model-name">正在读取素材…</span>}
                  {!importing && <button type="button" className="model-name" aria-label="模型设置"
                    title={health?.model_ready ? [health.pi_provider, health.model, health.thinking_level].filter(Boolean).join(" · ") : undefined}
                    disabled={!project} onClick={() => setPanel("settings")}>
                    <span>{health?.model_ready ? health.model : opening ? "正在打开…" : "配置模型"}</span>
                    <Icon name="down" size={12} />
                  </button>}
                </div>
                {busy
                  ? <IconButton className="send stop" icon="stop" weight="fill" label={manualRun ? "停止剪辑" : "停止回复"} disabled={writing} onClick={() => void stop()} />
                  : <IconButton type="submit" className="send" icon="send" weight="bold" size={19} label="发送剪辑要求"
                      disabled={!draft.trim() || !project || disabled || tooManyReferences} />}
              </div>
            </form>
            {project && <div className="composer-context">
              <button type="button" className="head-workspace" disabled={busy || disabled}
                aria-label={project.workspace_dir ? `工作区：${project.workspace_dir}` : "设置工作区目录"}
                title={project.workspace_dir ? `工作区目录：${project.workspace_dir}（点击切换或重新扫描）` : "绑定本地文件夹，自动读取目录内素材与文稿"}
                onClick={() => setPanel("workspace")}>
                <Icon name="folder" size={16} />
                <span>{project.workspace_dir ? folderBasename(project.workspace_dir) : "选择工作区"}</span>
                <Icon name="down" size={12} />
              </button>
              {project.workspace_dir && <button type="button" className="head-sync-btn"
                disabled={busy || disabled} title="重新扫描工作区目录中的新增文件" onClick={() => void syncBoundWorkspace()}>同步</button>}
              {!project.turns.length && !opening && <Starters onSuggest={suggest} />}
            </div>}
            <input className="visually-hidden" ref={filePicker} type="file" accept=".mp4,.mov,.mkv,.webm,.mp3,.m4a,.aac,.wav,.flac,.ogg,.jpg,.jpeg,.png,video/mp4,video/quicktime,video/x-matroska,video/webm" multiple
              aria-label="上传素材" tabIndex={-1} onChange={(event) => {
                const files = Array.from(event.currentTarget.files ?? []);
                event.currentTarget.value = "";
                void importFiles(files);
              }} />
          </div>
        </div>
      </section>

      {previewOpen && project && <>
        <Preview maxCaptions={health!.max_captions} key={project.id} project={project} version={version} source={asset} cue={cue}
          library={{ tab: library, onTab: setLibrary, design, onDesign: setCover, mix, onMix: setMix, update,
            model: health?.model_ready ? health.image_model : null, onSettings: () => setPanel("settings") }}
          tab={previewTab} onTab={setPreviewTab} playheads={playheads.current} onCueHandled={() => setCue(null)} actions={editActions}
          projectButton={!desktop && showProjects}
          selection={target?.suggestion ?? selection} disabled={disabled || busy} onEdit={(action, range) => void edit(action, range)}
          onManualEdit={manualEdit}
          onTarget={openTarget} onSelect={selectRange} onImport={chooseFiles} onCompose={attachReference}
          onWorkspace={() => setPanel("workspace")}
          onActivate={(id) => void activate(id)}
          onUndo={() => { if (current) void activate(current.parent, "undo"); }}
          onSaveCaption={saveCaptionEdit}
          onProjectRefresh={refreshProjectFromServer}
          externalNotice={externalPending && externalDiff?.changed ? externalChangeNotice(externalDiff) : null}
          onRefreshExternal={() => void refreshProjectFromServer()} />
        <ResizeHandle side="dock" />
        {!desktop && externalPending && externalDiff?.changed && <div className="preview-notice" role="status">
          <span>{externalChangeNotice(externalDiff)}</span>
          <button type="button" className="plain" disabled={opening || writing || importing}
            onClick={() => void refreshProjectFromServer()}>刷新项目</button>
        </div>}
        {!desktop && syncNotice && !error && !manualRun && <div className="preview-notice scan-popup">{scanResult}</div>}
        {(manualRun || (!desktop && error) || manualFailure) && <div className="preview-notice" role="status">
          {manualRun ? <><span className="status-dot working" />正在生成试看…
            <button className="plain" type="button" disabled={writing} onClick={() => void stop()}>停止</button></>
            : <><span>{(!desktop && error) || manualFailure}</span>
              <IconButton icon="close" label="关闭提示" onClick={() => {
                if (!desktop && error) setError("");
                else setDismissed(lastTurn?.id);
              }} /></>}
        </div>}
      </>}
      {panel && project && health && <WorkspaceDialog panel={panel} project={project} health={health} onHealth={setHealth}
        onRename={(next) => {
          if (projectRef.current?.id !== next.id) return;
          projectRef.current = next;
          setProject(next);
        }}
        onWorkspaceUpdated={handleWorkspaceUpdated}
        onClose={() => setPanel(null)} />}
      <DownloadNotice />
      {canImport && dragSource && <div className="upload-overlay"><Icon name="upload" size={24} /><span>松开以导入素材</span></div>}
    </main>
  </Tooltip.Provider>;
}

function beforeChange(revision: Revision) {
  return Math.max(0, revision.focus_frame - Math.ceil(revision.rate.num / revision.rate.den));
}

function message(reason: unknown) {
  return reason instanceof Error ? reason.message : "操作失败，请重试";
}

createRoot(document.getElementById("root")!).render(<App />);
