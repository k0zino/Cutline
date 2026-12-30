import { useEffect, useMemo, useReducer, useRef, useState, type ReactNode } from "react";
import {
  apiFailureFrom, requestJson, stamp,
  type ApiFailure, type Caption, type CaptionSaveResult, type Project, type Rate, type Revision,
} from "./api";
import type { PreviewUiState } from "./previewState";
import { Icon } from "./Icon";
import type { Target } from "./Preview";
import {
  auditionAvailability, auditionEntryKey, auditionPlayedFor, auditionReducer, auditionSideLabel, auditionWindowNote,
  buildTrialRequest, captionDraftAfterProject, captionDraftKey, captionDraftStatus,
  createAuditionStore, createOperationState, createPreviewRetryStore, createReviewReportState,
  defaultOpeningFrames, defaultTrialBudget, deriveReviewStatus, describeApiFailure,
  finishPreviewRetry, previewRetryFor, startPreviewRetry,
  feedbackStorageKey, feedbackValidity, formatMs, formatRange,
  lockRangeSummary, mergePriorJudgment, operationFinish, operationStart,
  parseAuditionManifest, parseProtectionFile, parseReviewReport, parseStoredFeedback,
  previewRetryPath, priorReviewPayload, protectionForRevision,
  protectionLockPath, protectionRepairPath, protectionUnlockPath, protectionsPath,
  reviewAuditionPath, reviewReportReducer, reviewSeamPath, reviewSeamsPath, reviewSeamsQueryPath,
  reviewShortcutAction, reviewTrialPath, riskLabel, riskTone, safeDisplayMessage, seamKindLabel,
  seamSubIdLabel, selectedSeam, serializeFeedback,
  trialEntryFrom, trialErrorHint, trialIntentKey, trialReducer, trialRequestId, trialSubmitBlockReason,
  unlockObjectForLock, validateTimelineRange, validateTrialInput,
} from "./reviewState";
import type {
  CaptionDraft, PreviewRetryResponse, PreviewRetryStore, ProtectionFile, ProtectionLock,
  RevisionSeamReview, SafeCorrectionOutcome, SeamAuditionSide, StoredFeedback,
  TrialStore,
} from "./reviewState";

export interface ReviewPanelProps {
  project: Project;
  version?: Revision;
  disabled: boolean;
  previewUi?: PreviewUiState;
  previewLoading: boolean;
  onReloadPreview: () => void;
  captionDrafts: Record<string, CaptionDraft>;
  onCaptionDraft: (key: string, draft: CaptionDraft | null) => void;
  onTarget: (target: Target, frame?: number, play?: boolean) => void;
  onActivate: (id: string) => void;
  onUndo: () => void;
  onSaveCaption: (revisionId: string, captions: Caption[]) => Promise<CaptionSaveResult>;
  onProjectRefresh: (preferredRevisionId?: string) => Promise<boolean>;
  externalNotice?: string | null;
  onRefreshExternal?: () => void;
}

const PAGE_LIMIT = 3;

function FailureBox({ failure, children }: { failure: ApiFailure; children?: ReactNode }) {
  const desc = describeApiFailure(failure);
  return <div className="review-failure" role="alert">
    <strong>{desc.title}</strong>
    <p>{desc.detail}</p>
    {desc.hint && <p>{desc.hint}</p>}
    <p className="review-code-line">
      <code>{desc.code}</code>
      {desc.reason && <> · reason <code>{desc.reason}</code></>}
      {desc.protectionCode && desc.protectionCode !== desc.code && <> · protection <code>{desc.protectionCode}</code></>}
      {desc.lockId && <> · lock <code>{desc.lockId}</code></>}
    </p>
    {children}
  </div>;
}

function statusLabel(value: string | undefined): string {
  switch (value) {
    case "confirmed_by_human": return "已人工确认";
    case "stale_review": return "复核已失效";
    case "declared_without_evidence": return "声明确认但缺少证据";
    case "unconfirmed": return "未确认";
    default: return value || "未确认";
  }
}

function outcomeLabel(value: string | undefined): string {
  if (value === "applied_improved") return "已应用并改善风险";
  if (value === "rejected_no_improvement") return "未改善（未生成版本）";
  return value || "未知结果";
}

function clipIdFromEvidence(value: unknown): string {
  if (typeof value === "string") return value;
  if (value && typeof value === "object" && "id" in value) {
    const id = (value as { id?: unknown }).id;
    if (typeof id === "string") return id;
  }
  return "—";
}

export function ReviewPanel(props: ReviewPanelProps) {
  const {
    project, version, disabled, previewUi, previewLoading, onReloadPreview,
    captionDrafts, onCaptionDraft, onTarget, onActivate, onUndo, onSaveCaption,
    onProjectRefresh, externalNotice, onRefreshExternal,
  } = props;
  const selectedRevision = version ?? project.revisions.find((item) => item.id === project.current) ?? null;
  const rate: Rate | null = selectedRevision?.rate ?? project.rate ?? null;

  const [reportState, dispatchReport] = useReducer(reviewReportReducer, undefined, createReviewReportState);
  const [auditionState, dispatchAudition] = useReducer(auditionReducer, undefined, createAuditionStore);
  const [trialStore, dispatchTrial] = useReducer(trialReducer, {} as TrialStore);
  const [ops, setOps] = useState(createOperationState);
  const opsRef = useRef(ops);
  const [feedback, setFeedback] = useState<StoredFeedback | null>(null);
  const [feedbackNotice, setFeedbackNotice] = useState("");
  const [protection, setProtection] = useState<{ file: ProtectionFile | null; loading: boolean; failure: ApiFailure | null }>({
    file: null, loading: false, failure: null,
  });
  const [protectionTick, setProtectionTick] = useState(0);
  const [lockStart, setLockStart] = useState(0);
  const [lockEnd, setLockEnd] = useState(0);
  const [lockNotice, setLockNotice] = useState("");
  const [lockFailure, setLockFailure] = useState<ApiFailure | null>(null);
  const [seamIdInput, setSeamIdInput] = useState("");
  const [auditionReload, setAuditionReload] = useState(0);
  const [trialCandidate, setTrialCandidate] = useState("restore-1");
  const [trialBudget, setTrialBudget] = useState(100);
  const [trialApproved, setTrialApproved] = useState(false);
  const [trialNotice, setTrialNotice] = useState("");
  const [trialBanner, setTrialBanner] = useState<{ text: string; childRevisionId?: string | null } | null>(null);
  const [previewRetryStore, setPreviewRetryStore] = useState<PreviewRetryStore>(createPreviewRetryStore);
  const previewRetryRef = useRef(previewRetryStore);
  const [captionNotice, setCaptionNotice] = useState("");
  const [captionFailure, setCaptionFailure] = useState<ApiFailure | null>(null);

  const requestSeqRef = useRef(0);
  const trialContextRef = useRef("");
  const auditionTokenRef = useRef(0);
  const auditionRequestedRef = useRef<Set<string>>(new Set());
  const audioRef = useRef<HTMLAudioElement>(null);
  const audioKeyRef = useRef<string | null>(null);
  const audioSideRef = useRef<"a" | "b" | null>(null);
  const audioFingerprintRef = useRef<string | null>(null);
  const targetRef = useRef<{ projectId: string; revisionId: string; seamId: string | null }>({
    projectId: project.id, revisionId: selectedRevision?.id ?? "", seamId: null,
  });

  const report: RevisionSeamReview | null = reportState.report
    && reportState.report.project_id === project.id
    && reportState.report.revision_id === selectedRevision?.id
    ? reportState.report : null;
  const activeSeamId = report && reportState.selectedSeamId
    ? (report.automatic_detection.seams.find((item) => item.seam_id === reportState.selectedSeamId)?.seam_id ?? null)
    : null;
  const seam = selectedSeam(report, activeSeamId);
  targetRef.current = {
    projectId: project.id,
    revisionId: selectedRevision?.id ?? "",
    seamId: activeSeamId,
  };

  const activeAuditionKey = selectedRevision && seam
    ? auditionEntryKey(project.id, selectedRevision.id, seam.seam_id) : null;
  const currentAuditionEntry = activeAuditionKey ? auditionState.entries[activeAuditionKey] : null;
  const currentManifest = currentAuditionEntry?.manifest ?? null;
  const auditionAvail = auditionAvailability(currentAuditionEntry);
  const playedSides = useMemo(() => {
    const sides: ("a" | "b")[] = [];
    if (!activeAuditionKey) return sides;
    if (auditionPlayedFor(auditionState, activeAuditionKey, "a")) sides.push("a");
    if (auditionPlayedFor(auditionState, activeAuditionKey, "b")) sides.push("b");
    return sides;
  }, [activeAuditionKey, auditionState]);
  const reviewStatus = deriveReviewStatus(report, feedback, {
    canPlay: auditionAvail.canPlay,
    playedSides,
  }, { loading: !report && !reportState.error });
  const previewRetryEntry = selectedRevision
    ? previewRetryFor(previewRetryStore, project.id, selectedRevision.id)
    : null;

  const protectionState = protectionForRevision(protection.file, selectedRevision?.id ?? "");
  const manualCaptionEdits = protectionState.manualCaptionEdits;
  const locks = protectionState.locks;

  // Keep the operation gate reference in sync with state for synchronous double-click guards.
  function beginOperation(key: string, kind: string, deterministicRequestId?: string): string | null {
    const result = operationStart(
      opsRef.current,
      key,
      kind,
      (seq) => {
        const random = typeof crypto !== "undefined" && "randomUUID" in crypto
          ? crypto.randomUUID()
          : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
        return `c07-${kind}-${selectedRevision?.id.slice(0, 8) ?? "rev"}-${seq}-${random}`;
      },
      deterministicRequestId,
    );
    if (!result.allowed) return null;
    opsRef.current = result.state;
    setOps(result.state);
    return result.requestId;
  }

  function endOperation(key: string, result: { status: "ok" | "error"; retryable?: boolean; code?: string }) {
    const next = operationFinish(opsRef.current, key, result);
    opsRef.current = next;
    setOps(next);
  }

  // Load stored feedback for the selected fixed revision.
  useEffect(() => {
    setFeedbackNotice("");
    if (!selectedRevision) {
      setFeedback(null);
      return;
    }
    try {
      const parsed = parseStoredFeedback(window.localStorage.getItem(feedbackStorageKey(project.id, selectedRevision.id)));
      setFeedback(parsed && parsed.project_id === project.id && parsed.revision_id === selectedRevision.id ? parsed : null);
    } catch {
      setFeedback(null);
    }
  }, [project.id, selectedRevision?.id]);

  // Reset review target whenever the fixed revision changes; old reports are cleared.
  useEffect(() => {
    dispatchReport({ type: "target", projectId: project.id, revisionId: selectedRevision?.id ?? null });
  }, [project.id, selectedRevision?.id]);

  // Load seam report for the fixed revision/query; late responses are rejected by seq + target.
  useEffect(() => {
    const projectId = reportState.projectId;
    const revisionId = reportState.revisionId;
    if (!projectId || !revisionId || revisionId !== selectedRevision?.id) return;
    const query = reportState.query;
    const seq = Math.max(requestSeqRef.current, reportState.requestSeq) + 1;
    requestSeqRef.current = seq;
    dispatchReport({ type: "request", seq, projectId, revisionId, query });
    const controller = new AbortController();
    let stored: StoredFeedback | null = null;
    try {
      const parsed = parseStoredFeedback(window.localStorage.getItem(feedbackStorageKey(projectId, revisionId)));
      if (parsed && parsed.project_id === projectId && parsed.revision_id === revisionId) stored = parsed;
    } catch {
      stored = null;
    }
    const run = async () => {
      try {
        if (query.kind === "list") {
          const raw = stored
            ? await requestJson<unknown>(reviewSeamsQueryPath(projectId, revisionId), {
              limit: query.limit, offset: query.offset, ...priorReviewPayload(stored),
            }, controller.signal)
            : await requestJson<unknown>(reviewSeamsPath(projectId, revisionId, {
              limit: query.limit, offset: query.offset,
            }), undefined, controller.signal);
          if (controller.signal.aborted) return;
          const parsed = parseReviewReport(raw, projectId, revisionId);
          if (parsed.report) dispatchReport({ type: "resolve", seq, projectId, revisionId, report: parsed.report });
          else dispatchReport({ type: "reject", seq, projectId, revisionId, failure: parsed.failure! });
        } else {
          const raw = await requestJson<unknown>(reviewSeamPath(projectId, revisionId, query.seamId), undefined, controller.signal);
          if (controller.signal.aborted) return;
          const parsed = parseReviewReport(raw, projectId, revisionId);
          if (!parsed.report) {
            dispatchReport({ type: "reject", seq, projectId, revisionId, failure: parsed.failure! });
            return;
          }
          let nextReport = parsed.report;
          if (stored) {
            const qRaw = await requestJson<unknown>(reviewSeamsQueryPath(projectId, revisionId), {
              limit: 1, offset: 0, ...priorReviewPayload(stored),
            }, controller.signal);
            if (controller.signal.aborted) return;
            const qParsed = parseReviewReport(qRaw, projectId, revisionId);
            if (qParsed.report) nextReport = mergePriorJudgment(nextReport, qParsed.report);
          }
          dispatchReport({ type: "resolve", seq, projectId, revisionId, report: nextReport });
        }
      } catch (reason) {
        if (controller.signal.aborted) return;
        dispatchReport({ type: "reject", seq, projectId, revisionId, failure: apiFailureFrom(reason) });
      }
    };
    void run();
    return () => controller.abort();
  }, [reportState.projectId, reportState.revisionId, reportState.query, reportState.reloadTick, selectedRevision?.id]);

  // Protection state (locks + manual caption edits) is read from the C03 sidecar route.
  useEffect(() => {
    const controller = new AbortController();
    setProtection((current) => ({ ...current, loading: true, failure: null }));
    void requestJson<unknown>(protectionsPath(project.id), undefined, controller.signal)
      .then((raw) => {
        if (controller.signal.aborted) return;
        setProtection({ file: parseProtectionFile(raw), loading: false, failure: null });
      })
      .catch((reason) => {
        if (controller.signal.aborted) return;
        setProtection((current) => ({ ...current, loading: false, failure: apiFailureFrom(reason) }));
      });
    return () => controller.abort();
  }, [project.id, protectionTick, selectedRevision?.id, reportState.reloadTick]);

  useEffect(() => {
    if (!selectedRevision) {
      setLockStart(0);
      setLockEnd(0);
      return;
    }
    setLockStart(0);
    setLockEnd(defaultOpeningFrames(selectedRevision.frames, selectedRevision.rate ?? project.rate));
  }, [selectedRevision?.id]);

  // Audition manifest fetch keyed by project/revision/seam/content fingerprint.
  useEffect(() => {
    if (!activeAuditionKey || !selectedRevision || !seam || !report) return;
    dispatchAudition({ type: "select", key: activeAuditionKey });
    const requestKey = `${activeAuditionKey}|${report.content_fingerprint}|${auditionReload}`;
    if (auditionRequestedRef.current.has(requestKey)) return;
    auditionRequestedRef.current.add(requestKey);
    const token = auditionTokenRef.current + 1;
    auditionTokenRef.current = token;
    dispatchAudition({ type: "request", key: activeAuditionKey, token });
    const projectId = project.id;
    const revisionId = selectedRevision.id;
    const seamId = seam.seam_id;
    const controller = new AbortController();
    void requestJson<unknown>(reviewAuditionPath(projectId, revisionId, seamId), undefined, controller.signal)
      .then((raw) => {
        if (controller.signal.aborted) return;
        const parsed = parseAuditionManifest(raw, projectId, revisionId, seamId);
        if (parsed.manifest) dispatchAudition({ type: "resolve", key: activeAuditionKey, token, manifest: parsed.manifest });
        else dispatchAudition({ type: "reject", key: activeAuditionKey, token, failure: parsed.failure! });
      })
      .catch((reason) => {
        if (controller.signal.aborted) return;
        dispatchAudition({ type: "reject", key: activeAuditionKey, token, failure: apiFailureFrom(reason) });
      });
    return () => controller.abort();
  }, [activeAuditionKey, selectedRevision?.id, report?.content_fingerprint, auditionReload, project.id, seam?.seam_id]);

  // Selecting another seam/revision please stop previous audio and clear its source.
  useEffect(() => {
    const audio = audioRef.current;
    audioKeyRef.current = null;
    audioSideRef.current = null;
    audioFingerprintRef.current = null;
    if (audio) {
      audio.pause();
      audio.removeAttribute("src");
      audio.load();
    }
    dispatchAudition({ type: "stop" });
  }, [activeAuditionKey, currentManifest?.input_fingerprint]);

  useEffect(() => () => {
    const audio = audioRef.current;
    if (audio) {
      audio.pause();
      audio.removeAttribute("src");
      audio.load();
    }
  }, []);

  // Trial form defaults reset only when the fixed revision/seam context changes.
  // Report reloads (locks/refresh) must not discard an explicit approval/edit.
  useEffect(() => {
    if (!selectedRevision || !seam) return;
    const context = `${project.id}:${selectedRevision.id}:${seam.seam_id}`;
    if (trialContextRef.current === context) return;
    trialContextRef.current = context;
    setTrialApproved(false);
    setTrialNotice("");
    setTrialCandidate("restore-1");
    setTrialBudget(defaultTrialBudget(seam.evidence?.removed_source_range ?? null));
  }, [project.id, selectedRevision?.id, seam?.seam_id]);
  useEffect(() => {
    setTrialApproved(false);
    setTrialNotice("");
  }, [trialCandidate, trialBudget]);

  const trialInput = selectedRevision && seam ? {
    projectId: project.id,
    revisionId: selectedRevision.id,
    seamId: seam.seam_id,
    candidateId: trialCandidate.trim(),
    maxChangedFrames: trialBudget,
  } : null;
  useEffect(() => {
    if (!trialInput) return;
    const key = trialIntentKey(trialInput);
    dispatchTrial({ type: "ensure", key, entry: trialEntryFrom(trialInput) });
  }, [project.id, selectedRevision?.id, seam?.seam_id, trialCandidate, trialBudget]);
  const trialKey = trialInput ? trialIntentKey(trialInput) : null;
  const trialEntry = trialKey ? trialStore[trialKey] : null;

  // Process submitted caption drafts when project snapshots arrive (own turn/revision).
  useEffect(() => {
    for (const [key, draft] of Object.entries(captionDrafts)) {
      if (draft.projectId !== project.id) continue;
      const result = captionDraftAfterProject(draft, project);
      if (result.action === "clear") {
        onCaptionDraft(key, null);
        setCaptionNotice(result.message ?? "字幕已保存。");
      } else if (result.action === "failed") {
        onCaptionDraft(key, { ...draft, submitted: false, submittedTurnId: undefined });
        setCaptionNotice(result.message ?? "字幕保存失败，草稿已保留。");
      }
    }
  }, [project, captionDrafts, onCaptionDraft]);

  function playSide(side: "a" | "b") {
    const audio = audioRef.current;
    if (!audio || !activeAuditionKey || !currentManifest || !auditionAvail.canPlay) return;
    const info: SeamAuditionSide = side === "a" ? currentManifest.a : currentManifest.b;
    if (!info.audio_url) return;
    if (auditionState.playing && auditionState.activeSide === side) {
      audioSideRef.current = null;
      audio.pause();
      dispatchAudition({ type: "stop", key: activeAuditionKey });
      return;
    }
    audioKeyRef.current = activeAuditionKey;
    audioSideRef.current = side;
    audioFingerprintRef.current = currentManifest.input_fingerprint;
    audio.pause();
    if (audio.getAttribute("src") !== info.audio_url) {
      audio.setAttribute("src", info.audio_url);
      audio.load();
    }
    dispatchAudition({ type: "side", key: activeAuditionKey, side });
    void audio.play().catch((reason) => {
      const message = safeDisplayMessage(
        reason instanceof Error ? reason.message : "",
        "浏览器无法播放该音频（可能文件缺失或编码不受支持）",
      );
      dispatchAudition({ type: "playerError", key: activeAuditionKey, message });
      dispatchAudition({ type: "playing", key: activeAuditionKey, playing: false });
    });
  }

  function onAudioPlaying() {
    const key = audioKeyRef.current;
    const side = audioSideRef.current;
    const fingerprint = audioFingerprintRef.current;
    if (!key || !side || !fingerprint) return;
    dispatchAudition({ type: "playing", key, playing: true });
    dispatchAudition({ type: "played", key, side, fingerprint });
  }

  function onAudioPause() {
    const key = audioKeyRef.current;
    if (!key || !audioRef.current?.paused) return;
    dispatchAudition({ type: "playing", key, playing: false });
  }

  function onAudioEnded() {
    const key = audioKeyRef.current;
    audioSideRef.current = null;
    if (key) dispatchAudition({ type: "playing", key, playing: false });
  }

  function onAudioError() {
    const key = audioKeyRef.current;
    if (!key || !audioRef.current?.getAttribute("src")) return;
    const message = "音频加载失败（可能文件缺失或当前浏览器不支持该编码）";
    dispatchAudition({ type: "playerError", key, message });
    dispatchAudition({ type: "playing", key, playing: false });
  }

  function reloadAudition() {
    const audio = audioRef.current;
    if (audio) {
      audio.pause();
      audio.removeAttribute("src");
      audio.load();
    }
    audioKeyRef.current = null;
    audioSideRef.current = null;
    audioFingerprintRef.current = null;
    dispatchAudition({ type: "stop" });
    setAuditionReload((value) => value + 1);
  }

  async function submitLock(kind: "opening" | "range", start: number, end: number) {
    if (!selectedRevision || disabled) return;
    const validation = validateTimelineRange(start, end, selectedRevision.frames);
    if (validation) {
      setLockNotice(validation);
      setLockFailure(null);
      return;
    }
    const opKey = `lock:${project.id}:${selectedRevision.id}:${start}:${end}`;
    const requestId = beginOperation(opKey, "lock");
    if (!requestId) return;
    setLockNotice("");
    setLockFailure(null);
    setLockNotice("正在提交锁定请求…");
    try {
      await requestJson<unknown>(protectionLockPath(project.id), {
        project_id: project.id,
        expected_revision: selectedRevision.id,
        request_id: requestId,
        object: { kind: "timeline_range", start_frame: start, end_frame: end },
      });
      if (targetRef.current.revisionId !== selectedRevision.id) {
        endOperation(opKey, { status: "ok" });
        return;
      }
      setLockNotice(`${kind === "opening" ? "已保护开头" : "已锁定范围"}：时间线 ${start}–${end} 帧。`);
      endOperation(opKey, { status: "ok" });
      setProtectionTick((value) => value + 1);
      dispatchReport({ type: "reload" });
    } catch (reason) {
      const failure = apiFailureFrom(reason);
      setLockNotice("");
      setLockFailure(failure);
      endOperation(opKey, { status: "error", retryable: failure.retryable, code: failure.code });
    }
  }

  async function submitUnlock(lock: ProtectionLock) {
    if (!selectedRevision || disabled) return;
    const object = unlockObjectForLock(lock);
    if (!object) {
      setLockFailure({
        code: "invalid_request",
        message: "该保护对象由其他入口创建，无法在此重建解锁对象。",
        retryable: false,
      });
      return;
    }
    const opKey = `unlock:${project.id}:${selectedRevision.id}:${lock.lock_id}`;
    const requestId = beginOperation(opKey, "unlock");
    if (!requestId) return;
    setLockNotice("");
    setLockFailure(null);
    setLockNotice("正在解锁…");
    try {
      const outcome = await requestJson<{ unlocked_lock_id?: string; replayed?: boolean }>(protectionUnlockPath(project.id), {
        project_id: project.id,
        expected_revision: selectedRevision.id,
        request_id: requestId,
        object,
      });
      if (targetRef.current.revisionId !== selectedRevision.id) {
        endOperation(opKey, { status: "ok" });
        return;
      }
      setLockNotice(`已解锁：${lockRangeSummary(lock)}${outcome.replayed ? "（幂等重放）" : ""}。`);
      endOperation(opKey, { status: "ok" });
      setProtectionTick((value) => value + 1);
      dispatchReport({ type: "reload" });
    } catch (reason) {
      const failure = apiFailureFrom(reason);
      setLockNotice("");
      setLockFailure(failure);
      endOperation(opKey, { status: "error", retryable: failure.retryable, code: failure.code });
    }
  }

  async function repairProtection() {
    if (disabled) return;
    const opKey = `repair:${project.id}`;
    const requestId = beginOperation(opKey, "repair");
    if (!requestId) return;
    setLockNotice("");
    setLockFailure(null);
    setLockNotice("正在修复保护记录…");
    try {
      await requestJson<unknown>(protectionRepairPath(project.id), {});
      setLockNotice("保护记录已修复并重新读取。");
      endOperation(opKey, { status: "ok" });
      setProtectionTick((value) => value + 1);
      dispatchReport({ type: "reload" });
    } catch (reason) {
      const failure = apiFailureFrom(reason);
      setLockNotice("");
      setLockFailure(failure);
      endOperation(opKey, { status: "error", retryable: failure.retryable, code: failure.code });
    }
  }

  async function submitTrial() {
    if (!selectedRevision || !seam || !trialInput || disabled) return;
    const requestId = trialRequestId(trialInput);
    const existingEntry = trialStore[trialKey ?? ""];
    const existingBlock = trialSubmitBlockReason(existingEntry);
    if (existingBlock) {
      setTrialNotice(existingBlock);
      return;
    }
    const validation = validateTrialInput({
      ...trialInput,
      approved: trialApproved,
      allowedCandidateIds: [trialInput.candidateId],
    });
    if (!validation.ok) {
      setTrialNotice(validation.reason ?? "请检查安全修正范围。");
      return;
    }
    const seamRestorable = (seam.kind === "remove_words" || seam.kind === "pause_trim")
      && !!seam.evidence?.removed_source_range;
    if (!seamRestorable) {
      setTrialNotice("该接缝没有可恢复的删除区间（或类型不支持），无法执行安全修正。");
      return;
    }
    if (seam.risk_level !== "high") {
      setTrialNotice("该接缝不是高风险，安全修正试验不会执行。");
      return;
    }
    const key = trialKey!;
    const operationKey = `trial:${key}`;
    const opRequestId = beginOperation(operationKey, "trial", requestId);
    if (!opRequestId) return;
    dispatchTrial({ type: "ensure", key, entry: trialEntryFrom(trialInput) });
    dispatchTrial({ type: "begin", key, requestId });
    setTrialNotice("正在提交一次安全修正…");
    try {
      const raw = await requestJson<SafeCorrectionOutcome>(
        reviewTrialPath(project.id, selectedRevision.id, seam.seam_id),
        buildTrialRequest({ ...trialInput, approved: true, allowedCandidateIds: [trialInput.candidateId] }, requestId),
      );
      dispatchTrial({ type: "resolve", key, requestId, outcome: raw });
      endOperation(operationKey, { status: "ok" });
      setTrialNotice(outcomeLabel(raw.outcome));
      const childLabel = raw.child_revision_number ? `第 ${raw.child_revision_number} 版` : "无新版本";
      setTrialBanner({
        text: `安全修正结果：${outcomeLabel(raw.outcome)} · ${childLabel} · 高风险 ${raw.before?.high_risk_count ?? "?"} → ${raw.after?.high_risk_count ?? "?"}${raw.replayed ? "（幂等重放）" : ""}`,
        childRevisionId: raw.child_revision_id ?? null,
      });
      const stillCurrent = targetRef.current.projectId === project.id
        && targetRef.current.revisionId === selectedRevision.id
        && targetRef.current.seamId === seam.seam_id;
      if (raw.outcome === "applied_improved" && raw.committed) {
        if (stillCurrent) {
          await onProjectRefresh(raw.child_revision_id ?? undefined);
        }
      } else if (stillCurrent) {
        dispatchReport({ type: "reload" });
      }
    } catch (reason) {
      const failure = apiFailureFrom(reason);
      dispatchTrial({ type: "reject", key, requestId, failure });
      setTrialNotice("");
      endOperation(operationKey, { status: "error", retryable: failure.retryable, code: failure.code });
    }
  }

  async function retryPreview() {
    if (!selectedRevision || disabled) return;
    const projectId = project.id;
    const revisionId = selectedRevision.id;
    const started = startPreviewRetry(previewRetryRef.current, projectId, revisionId, () => {
      const random = typeof crypto !== "undefined" && "randomUUID" in crypto
        ? crypto.randomUUID()
        : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
      return `c07-preview-${revisionId.slice(0, 8)}-${random}`;
    });
    if (!started.allowed) return;
    previewRetryRef.current = started.state;
    setPreviewRetryStore(started.state);
    const stillCurrent = () => targetRef.current.projectId === projectId
      && targetRef.current.revisionId === revisionId;
    try {
      const outcome = await requestJson<PreviewRetryResponse>(previewRetryPath(projectId, revisionId), {});
      const next = finishPreviewRetry(previewRetryRef.current, started.key, started.requestId, { outcome });
      previewRetryRef.current = next;
      setPreviewRetryStore(next);
      if (stillCurrent()) onReloadPreview();
    } catch (reason) {
      const failure = apiFailureFrom(reason);
      const next = finishPreviewRetry(previewRetryRef.current, started.key, started.requestId, { failure });
      previewRetryRef.current = next;
      setPreviewRetryStore(next);
      if (stillCurrent()) onReloadPreview();
    }
  }

  function saveFeedback(patch: Partial<StoredFeedback>, message: string) {
    if (!report || !selectedRevision) return;
    const currentFp = report.content_fingerprint;
    const existing = feedback && feedback.project_id === project.id && feedback.revision_id === selectedRevision.id
      && feedback.content_fingerprint === currentFp ? feedback : null;
    const next: StoredFeedback = {
      project_id: project.id,
      revision_id: selectedRevision.id,
      reviewed_revision: selectedRevision.id,
      content_fingerprint: currentFp,
      confirmed_by_human: patch.confirmed_by_human ?? existing?.confirmed_by_human ?? false,
      human_verified: patch.human_verified ?? existing?.human_verified ?? false,
      listened: patch.listened ?? existing?.listened ?? false,
      real_vote_count: patch.real_vote_count ?? existing?.real_vote_count ?? 0,
      reviewer: patch.reviewer ?? existing?.reviewer,
      notes: patch.notes ?? existing?.notes,
    };
    try {
      window.localStorage.setItem(feedbackStorageKey(project.id, selectedRevision.id), serializeFeedback(next));
    } catch {
      setFeedbackNotice("无法写入本地反馈存储，确认仅保存在当前页面。");
    }
    setFeedback(next);
    setFeedbackNotice(message);
    dispatchReport({ type: "reload" });
  }

  function beginConfirm() {
    if (!report || !selectedRevision) return;
    if (playedSides.length === 0) {
      setFeedbackNotice("请先在当前内容指纹下播放 A 或 B 试听；仅自动风险分或未试听不能确认。");
      return;
    }
    saveFeedback({
      confirmed_by_human: true,
      human_verified: true,
      listened: true,
      real_vote_count: 0,
    }, "已绑定当前内容指纹提交人工确认；正在与服务器核对。");
  }

  function recordListenedOnly() {
    if (!report || !selectedRevision) return;
    if (playedSides.length === 0) {
      setFeedbackNotice("还没有播放 A/B 试听，不能记录已试听。");
      return;
    }
    saveFeedback({
      listened: true,
      confirmed_by_human: false,
      human_verified: false,
    }, "已记录试听（仍为未确认；试听不等于认可）。");
  }

  function selectSeam(seamId: string) {
    dispatchReport({ type: "selectSeam", seamId });
  }

  function queryById(rawId?: string) {
    const target = (rawId ?? seamIdInput).trim();
    if (!target) return;
    dispatchReport({ type: "query", query: { kind: "seam", seamId: target } });
  }

  function goList(offset: number) {
    dispatchReport({ type: "query", query: { kind: "list", offset: Math.max(0, offset), limit: PAGE_LIMIT } });
  }

  function beginCaptionDraft(caption: Caption) {
    if (!selectedRevision || !caption.id) return;
    const key = captionDraftKey(selectedRevision.id, caption.id);
    onCaptionDraft(key, {
      projectId: project.id,
      revisionId: selectedRevision.id,
      captionId: caption.id,
      baseText: caption.text ?? "",
      text: caption.text ?? "",
    });
    setCaptionFailure(null);
    setCaptionNotice("");
  }

  function updateCaptionDraft(draft: CaptionDraft, text: string) {
    const key = captionDraftKey(draft.revisionId, draft.captionId);
    onCaptionDraft(key, { ...draft, text });
    setCaptionNotice("");
    setCaptionFailure(null);
  }

  async function saveCaption(caption: Caption, draft: CaptionDraft) {
    if (!selectedRevision || !caption.id || disabled) return;
    const status = captionDraftStatus(draft, selectedRevision, project.current, manualCaptionEdits);
    if (status.status !== "ok") {
      setCaptionNotice(status.message ?? "当前无法保存字幕。");
      return;
    }
    const key = captionDraftKey(selectedRevision.id, caption.id);
    const opKey = `caption:${project.id}:${selectedRevision.id}:${caption.id}`;
    const requestId = beginOperation(opKey, "caption");
    if (!requestId) return;
    setCaptionNotice("正在提交字幕修改…");
    setCaptionFailure(null);
    const updated = (selectedRevision.captions ?? []).map((item) =>
      item.id === caption.id ? { ...item, text: draft.text } : item);
    const result = await onSaveCaption(selectedRevision.id, updated);
    if (result.ok) {
      const turn = result.project.turns.at(-1);
      onCaptionDraft(key, { ...draft, submitted: true, submittedTurnId: turn?.id });
      setCaptionNotice(turn ? "已提交字幕修改，等待生成新版本…" : "已提交字幕修改。");
      endOperation(opKey, { status: "ok" });
    } else {
      setCaptionNotice("");
      setCaptionFailure(result.failure);
      endOperation(opKey, { status: "error", retryable: result.failure.retryable, code: result.failure.code });
    }
  }

  const openingFrames = selectedRevision
    ? defaultOpeningFrames(selectedRevision.frames, selectedRevision.rate ?? project.rate) : 0;
  const seamRestorable = !!seam && (seam.kind === "remove_words" || seam.kind === "pause_trim")
    && !!seam.evidence?.removed_source_range;
  const seamHighRisk = seam?.risk_level === "high";
  const trialBlockReason = trialSubmitBlockReason(trialEntry) ?? (
    !seamRestorable ? "该接缝没有可恢复的删除区间（或类型不可恢复）。"
      : !seamHighRisk ? "该接缝不是高风险，安全修正试验不会执行。"
        : !trialApproved ? "请先勾选批准本次候选与预算范围。"
          : null
  );
  const trialPending = trialEntry?.phase === "pending";
  const feedbackValidityNow = feedbackValidity(feedback, report);
  const reportFailure = reportState.error;
  const orderedIds = report?.automatic_detection.ordered_seam_ids ?? [];
  const seams = report?.automatic_detection.seams ?? [];
  const currentAuditionKey = activeAuditionKey;
  const audioSource = currentManifest && auditionState.activeSide && currentAuditionKey
    && (auditionState.activeKey === currentAuditionKey) && auditionAvail.canPlay
    ? (auditionState.activeSide === "a" ? currentManifest.a.audio_url : currentManifest.b.audio_url)
    : undefined;
  // Keep the DOM audio source in sync when a manifest is reloaded/changed.
  useEffect(() => {
    const audio = audioRef.current;
    if (!audio) return;
    if (!audioSource) {
      audio.pause();
      audio.removeAttribute("src");
      audio.load();
      return;
    }
    if (audio.getAttribute("src") !== audioSource) {
      audio.pause();
      audio.setAttribute("src", audioSource);
      audio.load();
    }
  }, [audioSource]);

  if (!selectedRevision) {
    return <section className="review-panel" aria-label="接缝审片">
      <header className="review-header"><h2>接缝审片</h2></header>
      <div className="review-empty" role="status">
        <Icon name="preview" size={20} />
        <strong>尚无剪辑版本</strong>
        <p>生成第一版后，可以在这里检查剪点、对比试听和修改字幕。</p>
      </div>
    </section>;
  }

  const revisionTrialEntry = trialEntry;
  const captionList = selectedRevision.captions ?? [];
  const orphanDrafts = Object.entries(captionDrafts)
    .filter(([, draft]) => draft.projectId === project.id && draft.revisionId === selectedRevision.id)
    .filter(([, draft]) => !captionList.some((caption) => caption.id === draft.captionId));
  const revisionAudioError = currentAuditionEntry?.playerError;

  return <section
    className="review-panel"
    aria-label="接缝审片"
    onKeyDown={(event) => {
      const target = event.target instanceof HTMLElement ? event.target : null;
      const action = reviewShortcutAction(event.key, {
        defaultPrevented: event.defaultPrevented,
        ctrlKey: event.ctrlKey,
        metaKey: event.metaKey,
        altKey: event.altKey,
        isComposing: event.nativeEvent.isComposing,
        targetTag: target?.tagName,
        targetEditable: target?.isContentEditable === true,
        dialogOpen: !!document.querySelector("dialog[open]"),
        menuOpen: !!document.querySelector("[role=menu]"),
        canPlay: auditionAvail.canPlay && !!currentManifest,
        activeSide: auditionState.activeSide,
      });
      if (!action) return;
      event.preventDefault();
      if (action === "play_a") playSide("a");
      else if (action === "play_b") playSide("b");
      else if (audioRef.current) {
        const audio = audioRef.current;
        audioSideRef.current = null;
        audio.pause();
        dispatchAudition({ type: "stop" });
      }
    }}>
    <header className="review-header">
      <div className="review-title-group">
        <h2>接缝审片</h2>
        <p className="review-subtitle" title={`版本 ID：${selectedRevision.id}`}>
          第 {selectedRevision.number} 版{selectedRevision.id === project.current ? " · 当前" : " · 历史版本（只读）"}
        </p>
      </div>
      <div className="review-header-controls">
        <label className="review-inline-field">
          <span>审片版本</span>
          <select aria-label="选择审片版本" value={selectedRevision.id}
            onChange={(event) => onTarget({ kind: "version", id: event.target.value })}>
            {[...project.revisions].sort((a, b) => b.number - a.number).map((item) => <option key={item.id} value={item.id}>
              第 {item.number} 版{item.id === project.current ? " · 当前" : " · 历史"}
            </option>)}
          </select>
        </label>
        <button type="button" className="plain review-refresh" disabled={disabled || reportState.loading}
          onClick={() => dispatchReport({ type: "reload" })}>
          刷新审片
        </button>
        {selectedRevision.id !== project.current && <button type="button" className="plain" disabled={disabled}
          onClick={() => onActivate(selectedRevision.id)}>
          以此版继续
        </button>}
        {selectedRevision.id === project.current && selectedRevision.parent && <button type="button" className="plain"
          disabled={disabled} onClick={onUndo}>
          撤销当前版
        </button>}
      </div>
    </header>

    {externalNotice && <div className="review-external" role="status">
      <span>{externalNotice}</span>
      {onRefreshExternal && <button type="button" className="plain" onClick={onRefreshExternal}>刷新项目</button>}
    </div>}

    {trialBanner && <div className="review-external" role="status">
      <span>{trialBanner.text}</span>
      {trialBanner.childRevisionId && trialBanner.childRevisionId === project.current &&
        <button type="button" className="plain" disabled={disabled} onClick={onUndo}>撤销本次修正</button>}
    </div>}

    <div className="review-status-row" aria-label="审核状态（可听/已播放/已确认/失效分开记录）">
      <span className={`review-chip tone-${reviewStatus.audible ? "success" : "neutral"}`}>{reviewStatus.labels.audible}</span>
      <span className={`review-chip tone-${reviewStatus.played ? "success" : "neutral"}`}>{reviewStatus.labels.played}</span>
      <span className={`review-chip tone-${reviewStatus.confirmed ? "success" : "neutral"}`}>{reviewStatus.labels.confirmed}</span>
      <span className={`review-chip tone-${reviewStatus.stale ? "error" : "neutral"}`}>{reviewStatus.labels.stale}</span>
      <span className="review-chip tone-neutral">自动风险≠人工认可</span>
    </div>

    {reportState.loading && <div className="review-loading" role="status">正在读取第 {selectedRevision.number} 版审片报告…</div>}
    {reportFailure && !reportState.loading && <div className="review-error-panel" role="alert">
      <FailureBox failure={reportFailure}>
        <div className="review-inline-actions">
          {reportFailure.code === "seam_not_found" && <button type="button" className="plain" onClick={() => goList(0)}>返回接缝列表</button>}
          <button type="button" className="plain" onClick={() => dispatchReport({ type: "reload" })}>重试读取报告</button>
        </div>
      </FailureBox>
    </div>}

    {!reportState.loading && !report && !reportFailure && <div className="review-empty"><p>暂无审片报告。</p></div>}

    {report && <div className={`review-layout${report.pagination.total_seams === 0 ? " is-empty" : ""}`}>
      <aside className="review-aside">
        <section className="review-card" aria-label="自动检测摘要">
          <div className="review-card-head">
            <h3>自动检测</h3>
            <span className="review-muted">检测结果不代表人工确认</span>
          </div>
          <p className="review-headline">{report.pagination.total_seams === 0
            ? "这一版没有需要复核的剪点。"
            : report.automatic_detection.summary?.headline ?? "未提供摘要"}</p>
          {report.pagination.total_seams > 0 && <dl className="review-counts">
            <div><dt>高风险</dt><dd>{report.automatic_detection.summary?.high_risk ?? 0}</dd></div>
            <div><dt>中风险</dt><dd>{report.automatic_detection.summary?.medium_risk ?? 0}</dd></div>
            <div><dt>偏低</dt><dd>{report.automatic_detection.summary?.low_risk ?? 0}</dd></div>
            <div><dt>未知</dt><dd>{report.automatic_detection.summary?.unknown_risk ?? 0}</dd></div>
            <div><dt>保护/锁定</dt><dd>{report.automatic_detection.summary?.protected_or_locked ?? 0}</dd></div>
            <div><dt>总接缝</dt><dd>{report.pagination.total_seams}</dd></div>
          </dl>}
          <details className="review-metadata">
            <summary>报告信息</summary>
            <p>版本 ID：<code>{selectedRevision.id}</code></p>
            <p>排序：<code>{report.pagination.sort_order ?? "未注明"}</code></p>
            <p>内容指纹：<code>{report.content_fingerprint}</code></p>
          </details>
          {report.automatic_detection.top_risks && report.automatic_detection.top_risks.length > 0 && <div className="review-top-risks">
            <h4>最值得复核（默认最多 3 处）</h4>
            <ol>
              {report.automatic_detection.top_risks.map((item) => <li key={`${item.rank}-${item.seam_id}`}>
                <button type="button" className="review-link-button" onClick={() => queryById(item.seam_id)}>
                  <span className={`risk-dot tone-${riskTone(item.risk_level)}`} />
                  <span>{item.rank}. {seamKindLabel(item.kind)} · {riskLabel(item.risk_level)} · 第 {item.timeline_frame ?? "?"} 帧</span>
                </button>
                <code>{item.seam_id}</code>
                {item.primary_reason_code && <small>{item.primary_reason_code}</small>}
              </li>)}
            </ol>
          </div>}
        </section>

        <section className="review-card" aria-label="接缝列表与分页">
          <div className="review-card-head">
            <h3>接缝列表</h3>
            <span className="review-muted">
              {report.pagination.total_seams === 0
                ? "共 0 条"
                : `第 ${report.pagination.offset + 1}–${report.pagination.offset + report.pagination.returned} 条，共 ${report.pagination.total_seams} 条`}
            </span>
          </div>
          <div className="review-query-row">
            <input aria-label="按接缝 ID 查询" placeholder="精确接缝 ID（含 -tail/-mid-N）" value={seamIdInput}
              onChange={(event) => setSeamIdInput(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter" && !event.nativeEvent.isComposing) {
                  event.preventDefault();
                  queryById();
                }
              }} />
            <button type="button" className="plain" disabled={!seamIdInput.trim() || reportState.loading}
              onClick={() => queryById()}>按 ID 查询</button>
          </div>
          {orderedIds.length > 0 && <label className="review-inline-field">
            <span>服务端返回的全部 ID</span>
            <select aria-label="按服务端接缝 ID 选择" value={reportState.query.kind === "seam" ? reportState.query.seamId : activeSeamId ?? ""}
              onChange={(event) => { if (event.target.value) queryById(event.target.value); }}>
              {orderedIds.map((id) => <option key={id} value={id}>{id}</option>)}
            </select>
          </label>}
          {reportState.query.kind === "seam" && <div className="review-inline-actions">
            <span className="review-muted">正在查看单条接缝（按 ID 查询）</span>
            <button type="button" className="plain" onClick={() => goList(0)}>返回完整分页列表</button>
          </div>}
          {seams.length === 0 && <p className="review-empty-inline" role="status">
            {report.pagination.total_seams === 0
              ? "该版本没有需要复核的接缝记录（或记录已退休/完全恢复）。自动风险与保护状态仍会随版本变化。"
              : "当前页没有接缝。"}
          </p>}
          <ul className="seam-list" aria-label="接缝列表">
            {seams.map((item) => <li key={item.seam_id}>
              <button type="button" className={`seam-card${item.seam_id === activeSeamId ? " active" : ""}`}
                aria-pressed={item.seam_id === activeSeamId} onClick={() => selectSeam(item.seam_id)}>
                <span className="seam-card-top">
                  <span className={`risk-badge tone-${riskTone(item.risk_level)}`}>{riskLabel(item.risk_level)}</span>
                  <span className="seam-score">{item.score ?? "—"} 分</span>
                  <span className="seam-kind">{seamKindLabel(item.kind)}</span>
                </span>
                <code className="seam-id">{item.seam_id}</code>
                <span className="seam-meta">
                  {seamSubIdLabel(item.seam_id)} · 第 {item.timeline_frame ?? "?"} 帧
                </span>
                {(item.protected_or_locked?.locked || item.protected_or_locked?.protected || item.evidence?.protection?.seam_locked || item.evidence?.protection?.seam_protected) &&
                  <span className="seam-protection-flags">
                    {(item.protected_or_locked?.locked || item.evidence?.protection?.seam_locked) && <span className="review-chip tone-warn">已锁定</span>}
                    {(item.protected_or_locked?.protected || item.evidence?.protection?.seam_protected) && <span className="review-chip tone-warn">受保护</span>}
                  </span>}
              </button>
            </li>)}
          </ul>
          <div className="review-pagination">
            <button type="button" className="plain" disabled={reportState.loading || report.pagination.offset <= 0}
              onClick={() => goList(Math.max(0, report.pagination.offset - report.pagination.limit))}>
              上一页
            </button>
            <span className="review-muted">每页 {report.pagination.limit} 条</span>
            <button type="button" className="plain" disabled={reportState.loading || report.pagination.next_offset == null}
              onClick={() => goList(report.pagination.next_offset ?? 0)}>
              下一页
            </button>
          </div>
        </section>

        <section className="review-card" aria-label="缺失信息与证据缺口">
          <div className="review-card-head"><h3>缺失信息</h3><span className="review-muted">缺失不等于无风险</span></div>
          {report.missing_inputs.length === 0 && report.evidence_gaps.length === 0 && <p className="review-muted">服务端未列出缺失项。</p>}
          {report.missing_inputs.length > 0 && <ul className="review-bullet-list">
            {report.missing_inputs.map((item, index) => <li key={`${item.code}-${index}`}>
              <code>{item.code}</code>{item.seam_id && <> · 接缝 <code>{item.seam_id}</code></>}
              <p>{item.detail}</p>
            </li>)}
          </ul>}
          {report.evidence_gaps.length > 0 && <>
            <h4>证据缺口</h4>
            <ul className="review-bullet-list">
              {report.evidence_gaps.map((gap) => <li key={gap.gap_id}>
                <code>{gap.gap_id}</code> · {gap.reason ?? "未知原因"}
                {gap.source_range && <span> · 源 {formatRange(gap.source_range)}</span>}
              </li>)}
            </ul>
          </>}
        </section>

        <section className="review-card" aria-label="人工判断与内容指纹">
          <div className="review-card-head"><h3>人工判断</h3><span className="review-muted">与自动检测分栏</span></div>
          <p className="review-judgment-status">
            <span className={`review-chip tone-${report.manual_judgment.confirmed_by_human && report.manual_judgment.fingerprint_status === "matched" ? "success" : report.manual_judgment.stale ? "error" : "neutral"}`}>
              {statusLabel(report.manual_judgment.status)}
            </span>
            <span className="review-muted">指纹状态 <code>{report.manual_judgment.fingerprint_status ?? "未返回"}</code></span>
          </p>
          <p className="review-judgment-note">{report.manual_judgment.note}</p>
          <dl className="review-facts">
            <div><dt>已人工确认</dt><dd>{report.manual_judgment.confirmed_by_human ? "是" : "否"}</dd></div>
            <div><dt>已听</dt><dd>{report.manual_judgment.listened ? "是" : "否"}</dd></div>
            <div><dt>真实投票</dt><dd>{report.manual_judgment.real_vote_count ?? 0}</dd></div>
            <div><dt>自动认可</dt><dd>{report.manual_judgment.auto_approved ? "服务器声明为是（客户端不采信）" : "否"}</dd></div>
            <div><dt>指纹绑定</dt><dd>{report.manual_judgment.fingerprint_bound ? "已绑定" : "未绑定"}</dd></div>
          </dl>
          {feedback && <>
            <p className="review-muted">本地反馈指纹 <code title={feedback.content_fingerprint}>{feedback.content_fingerprint.slice(0, 12)}…</code>{feedbackValidityNow === "matched" ? " · 与当前报告一致" : " · 与当前报告不一致"}</p>
            {feedbackValidityNow !== "matched" && <p className="review-warning-text" role="alert">
              旧的人工确认/试听记录已失效：当前内容指纹或版本已变化。需要时请重新试听并确认。
            </p>}
          </>}
          <div className="review-button-row">
            <button type="button" className="plain" disabled={playedSides.length === 0}
              title={playedSides.length === 0 ? "请先播放 A 或 B 试听" : "记录已试听但不认可"}
              onClick={recordListenedOnly}>
              保存试听记录（不认可）
            </button>
            <button type="button" className="primary review-primary" disabled={playedSides.length === 0}
              title={playedSides.length === 0 ? "需要先在当前内容下播放 A 或 B 试听" : "绑定当前内容指纹的人工确认"}
              onClick={beginConfirm}>
              人工确认本版
            </button>
          </div>
          <p className="review-muted">
            {playedSides.length === 0
              ? "仅播放 A/B 不会记录认可；未播放时也不能确认或记录已听。"
              : `本会话已播放：${playedSides.map((side) => side === "a" ? "A（剪前）" : "B（剪后）").join("、")}；仍需单独确认。`}
          </p>
          {feedbackNotice && <p className="review-notice" role="status">{feedbackNotice}</p>}
          <p className="review-muted">确认与试听记录只保存在本机并绑定固定版本 + 内容指纹；不写入或认可自动风险。</p>
        </section>
      </aside>

      <div className="review-main">
        <section className="review-card" aria-label="所选接缝详情">
          <div className="review-card-head">
            <h3>{seam ? "接缝详情" : "审片详情"}</h3>
            {seam && <span className="review-muted">{seamSubIdLabel(seam.seam_id)}</span>}
          </div>
          {!seam && <p className="review-empty-inline">
            {report.pagination.total_seams === 0
              ? "当前版本没有接缝可显示；可以在下方管理保护、字幕与预览重试。"
              : "请选择左侧任一接缝查看证据、A/B 试听与安全修正。"}
          </p>}
          {seam && <>
            <div className="seam-detail-head">
              <code className="seam-id">{seam.seam_id}</code>
              <div className="seam-detail-badges">
                <span className={`risk-badge tone-${riskTone(seam.risk_level)}`}>{riskLabel(seam.risk_level)}</span>
                <span className="review-chip tone-neutral">{seam.score ?? "—"} 分</span>
                <span className="review-chip tone-neutral">{seamKindLabel(seam.kind)}</span>
                <span className="review-chip tone-neutral">第 {seam.timeline_frame ?? "?"} 帧</span>
              </div>
            </div>
            <dl className="review-facts">
              <div><dt>删除源区间</dt><dd>{formatRange(seam.evidence?.removed_source_range)}</dd></div>
              <div><dt>可恢复源区间</dt><dd>{formatRange(seam.evidence?.recoverable_source_range)}</dd></div>
              <div><dt>有效源区间</dt><dd>{formatRange(seam.evidence?.effective_source_range)}</dd></div>
              <div><dt>两侧片段相邻</dt><dd>{seam.evidence?.adjacent_clips_flush === undefined ? "未知" : seam.evidence.adjacent_clips_flush ? "是（flush）" : "否（可能被其他素材阻断）"}</dd></div>
              <div><dt>左侧片段</dt><dd><code>{seam.left_clip ?? clipIdFromEvidence(seam.evidence?.left_clip)}</code></dd></div>
              <div><dt>右侧片段</dt><dd><code>{seam.right_clip ?? clipIdFromEvidence(seam.evidence?.right_clip)}</code></dd></div>
              <div><dt>保护/锁定</dt><dd>
                {(seam.protected_or_locked?.locked || seam.evidence?.protection?.seam_locked) && <span className="review-chip tone-warn">已锁定</span>}
                {(seam.protected_or_locked?.protected || seam.evidence?.protection?.seam_protected) && <span className="review-chip tone-warn">受保护</span>}
                {seam.protected_or_locked?.preserved_as_is && <span className="review-chip tone-warn">保留原样</span>}
                {seam.protected_or_locked?.manual_action_required && <span className="review-chip tone-warn">需人工处理</span>}
                {!seam.protected_or_locked?.locked && !seam.protected_or_locked?.protected
                  && !seam.evidence?.protection?.seam_locked && !seam.evidence?.protection?.seam_protected && <span className="review-muted">未命中保护</span>}
              </dd></div>
            </dl>
            {seam.protected_or_locked?.note && <p className="review-muted">{seam.protected_or_locked.note}</p>}
            {seam.risk_factors && seam.risk_factors.length > 0 && <div className="review-subsection">
              <h4>自动风险因素</h4>
              <ul className="review-bullet-list">
                {seam.risk_factors.map((factor, index) => <li key={`${factor.code}-${index}`}>
                  <span className={`risk-dot tone-${riskTone(factor.severity)}`} />
                  <code>{factor.code}</code> · {riskLabel(factor.severity)}
                  {factor.message && <p>{factor.message}</p>}
                  {factor.evidence && <small>{factor.evidence}</small>}
                </li>)}
              </ul>
            </div>}
            {seam.score_breakdown && seam.score_breakdown.length > 0 && <div className="review-subsection">
              <h4>分数构成（服务端）</h4>
              <p className="review-muted">{seam.score_breakdown.map((item) => `${item.code}:${item.points}`).join(" · ")}</p>
            </div>}
            {seam.missing_items && seam.missing_items.length > 0 && <div className="review-subsection">
              <h4>本接缝缺失项</h4>
              <ul className="review-bullet-list">
                {seam.missing_items.map((item, index) => <li key={`${item.code}-${index}`}><code>{item.code}</code> {item.detail}</li>)}
              </ul>
            </div>}
            {seam.evidence?.word_evidence && seam.evidence.word_evidence.length > 0 && <div className="review-subsection">
              <h4>词证据（截断预览）</h4>
              <ul className="review-bullet-list">
                {seam.evidence.word_evidence.slice(0, 12).map((word, index) => <li key={`${word.word_id ?? index}-${index}`}>
                  <code>{word.word_id ?? "?"}</code> · {word.text_preview ?? "（无文本预览）"}
                </li>)}
              </ul>
            </div>}
            {(seam.feasible_fixes?.length ?? 0) > 0 && <div className="review-subsection">
              <h4>自动修复建议（仅建议，不自动执行）</h4>
              <ul className="review-bullet-list">
                {seam.feasible_fixes!.map((fix, index) => <li key={`${fix.code}-${index}`}>
                  <code>{fix.code}</code>{fix.risk && <> · 风险 {fix.risk}</>}{fix.requires_human && <> · 需人工</>}
                  {fix.blocked_by_protection && <> · 被保护阻挡</>}
                  {fix.description && <p>{fix.description}</p>}
                  {fix.expected_effect && <small>预期：{fix.expected_effect}</small>}
                </li>)}
              </ul>
            </div>}
          </>}
        </section>

        {seam && <section className="review-card" aria-label="同一接缝 A/B 试听">
          <div className="review-card-head">
            <h3>A/B 试听（同一接缝）</h3>
            <span className="review-muted">约 6 秒窗口；首尾不足按真实时间线截短</span>
          </div>
          <div className="review-inline-actions">
            <button type="button" className="plain" disabled={auditionStatusLoading(currentAuditionEntry)}
              onClick={reloadAudition}>
              {currentAuditionEntry?.status === "error" ? "重新加载试听" : "刷新试听"}
            </button>
            <span className="review-muted">快捷键：面板内焦点按 A / B 播放或暂停当前侧；输入框内不触发。</span>
          </div>
          {currentAuditionEntry?.status === "loading" && <p className="review-notice" role="status">正在生成/读取 A/B 试听（可能需要先生成固定版本预览）…</p>}
          {currentAuditionEntry?.status === "error" && currentAuditionEntry.failure && <FailureBox failure={currentAuditionEntry.failure}>
            <div className="review-inline-actions">
              <button type="button" className="plain" onClick={reloadAudition}>重新加载试听</button>
              <button type="button" className="plain" disabled={disabled || previewRetryEntry?.phase === "pending"}
                onClick={() => void retryPreview()}>重试预览（固定版本）</button>
            </div>
          </FailureBox>}
          {!auditionAvail.canPlay && auditionAvail.reason && currentAuditionEntry?.status !== "loading" && <p className="review-warning-text" role="status">
            播放已禁用：{auditionAvail.reason}
          </p>}
          {currentManifest && <>
            <div className="review-audio-controls">
              {(["a", "b"] as const).map((side) => {
                const info = side === "a" ? currentManifest.a : currentManifest.b;
                const active = auditionState.activeSide === side && auditionState.playing;
                return <button key={side} type="button" className={`review-audio-button${active ? " active" : ""}`}
                  aria-pressed={active}
                  disabled={disabled || !auditionAvail.canPlay}
                  onClick={() => playSide(side)}>
                  <Icon name={active ? "pause" : "play"} size={16} weight="fill" />
                  <span>{active ? "暂停" : "播放"} {auditionSideLabel(side, info)}</span>
                  {auditionPlayedFor(auditionState, activeAuditionKey ?? "", side) && <span className="review-chip tone-success">已播放</span>}
                </button>;
              })}
            </div>
            <audio ref={audioRef} className="review-audio" controls preload="metadata"
              aria-label="接缝 A/B 试听播放器"
              onPlaying={onAudioPlaying}
              onPause={onAudioPause}
              onEnded={onAudioEnded}
              onError={onAudioError} />
            {revisionAudioError && <FailureBox failure={{ code: "audition_media_missing", message: revisionAudioError, retryable: true }} />}
            <dl className="review-audio-meta">
              {(["a", "b"] as const).map((side) => {
                const info: SeamAuditionSide = side === "a" ? currentManifest.a : currentManifest.b;
                return <div key={side} className="review-audio-side">
                  <dt>{auditionSideLabel(side, info)}</dt>
                  <dd>
                    <span>{auditionWindowNote(info)}</span>
                    {typeof info.cut_marker_ms === "number" && <span> · 切点 {formatMs(info.cut_marker_ms)}（第 {info.cut_marker_frame ?? "?"} 帧）</span>}
                    {info.seam_marker_ms !== undefined && <span> · 接缝 {formatMs(info.seam_marker_ms)}</span>}
                    {info.codec && <span> · {info.codec} {info.sample_rate ?? "?"} Hz {info.channels ?? "?"} 声道</span>}
                    {info.source_kind && <span> · 来源 {info.source_kind}</span>}
                    {typeof info.size_bytes === "number" && <span> · {info.size_bytes} 字节</span>}
                    <span> · 本地引用 <code>{info.audio_url || "缺失"}</code></span>
                  </dd>
                </div>;
              })}
            </dl>
            <p className="review-muted">
              缓存：{currentManifest.cache?.hit ? "命中" : currentManifest.cache?.rebuilt ? "已重建" : "未注明"}
              {currentManifest.cache?.miss_reason && `（${currentManifest.cache.miss_reason}）`}
              {" · "}试听不记录认可（approval.confirmed_by_human=
              {String(currentManifest.approval?.confirmed_by_human ?? false)}）。
            </p>
          </>}
          {(!currentManifest || !auditionAvail.canPlay) && <div className="review-text-evidence">
            <h4>文本证据与本地引用（无音频客户端可用）</h4>
            <pre>{report.text_evidence || "（服务端未返回文本证据）"}</pre>
            {currentManifest && <p className="review-muted">本地引用：A=<code>{currentManifest.a.audio_url || "缺失"}</code> · B=<code>{currentManifest.b.audio_url || "缺失"}</code></p>}
          </div>}
        </section>}

        {seam && <section className="review-card" aria-label="安全修正与仅恢复当前接缝">
          <div className="review-card-head">
            <h3>{seam.kind === "pause_trim" || seam.kind === "restore_pause" ? "只恢复当前停顿（安全修正）" : "应用安全修正（恢复当前接缝）"}</h3>
            <span className="review-muted">一次提交 · 批准范围 · 预算 · 幂等请求号</span>
          </div>
          <div className="review-trial-grid">
            <label className="review-field">
              <span>批准的候选 ID</span>
              <input aria-label="安全修正候选 ID" value={trialCandidate}
                onChange={(event) => setTrialCandidate(event.target.value)}
                disabled={disabled || trialPending || trialEntry?.budgetBlocked} />
            </label>
            <label className="review-field">
              <span>最大变化帧数预算</span>
              <input aria-label="安全修正最大变化帧数预算" type="number" min={1} step={1} value={trialBudget}
                onChange={(event) => setTrialBudget(Number(event.target.value))}
                disabled={disabled || trialPending || trialEntry?.budgetBlocked} />
            </label>
          </div>
          <label className="review-approval">
            <input type="checkbox" checked={trialApproved}
              disabled={disabled || trialPending || !!trialEntry?.budgetBlocked}
              onChange={(event) => setTrialApproved(event.target.checked)} />
            <span>我批准仅对当前接缝执行一次安全修正：候选 <code>{trialCandidate.trim() || "（空）"}</code>，最多 {trialBudget || 0} 帧；不自动循环重试。</span>
          </label>
          <div className="review-inline-actions">
            <button type="button" className="primary review-primary"
              disabled={disabled || trialPending || !!trialBlockReason}
              title={trialBlockReason ?? "提交一次安全修正"}
              onClick={() => void submitTrial()}>
              {trialPending ? "正在提交安全修正…" : seam.kind === "pause_trim" || seam.kind === "restore_pause" ? "只恢复当前停顿（一次）" : "应用安全修正（一次）"}
            </button>
            <span className="review-muted">请求号 <code title={trialKey ? trialRequestId(trialInput!) : ""}>{trialKey ? trialRequestId(trialInput!).slice(0, 18) : "—"}…</code></span>
          </div>
          {trialBlockReason && <p className="review-muted">{trialBlockReason}</p>}
          {trialNotice && <p className="review-notice" role="status">{trialNotice}</p>}
          {revisionTrialEntry?.phase === "error" && revisionTrialEntry.failure && <>
            <FailureBox failure={revisionTrialEntry.failure} />
            {trialErrorHint(revisionTrialEntry) && <p className="review-muted">{trialErrorHint(revisionTrialEntry)}</p>}
          </>}
          {revisionTrialEntry?.outcome && <div className="review-outcome" role="status">
            <strong>{outcomeLabel(revisionTrialEntry.outcome.outcome)}</strong>
            <dl className="review-facts">
              <div><dt>结果</dt><dd>{revisionTrialEntry.outcome.outcome ?? "—"} · committed={String(revisionTrialEntry.outcome.committed ?? false)} · new_version={String(revisionTrialEntry.outcome.new_version ?? false)}</dd></div>
              <div><dt>高风险数</dt><dd>{revisionTrialEntry.outcome.before?.high_risk_count ?? "—"} → {revisionTrialEntry.outcome.after?.high_risk_count ?? "—"}</dd></div>
              <div><dt>目标接缝存在</dt><dd>{String(revisionTrialEntry.outcome.before?.target_seam_present ?? "?")} → {String(revisionTrialEntry.outcome.after?.target_seam_present ?? "?")}</dd></div>
              <div><dt>恢复范围</dt><dd>{revisionTrialEntry.outcome.restore?.source_range ? formatRange(revisionTrialEntry.outcome.restore.source_range) : "—"} · 变化 {revisionTrialEntry.outcome.restore?.changed_frames ?? "—"} 帧</dd></div>
              <div><dt>子版本</dt><dd>{revisionTrialEntry.outcome.child_revision_number ? `第 ${revisionTrialEntry.outcome.child_revision_number} 版` : "无新版本"}</dd></div>
            </dl>
            {revisionTrialEntry.replayNotice && <p className="review-muted">同请求号返回原结果（幂等重放），没有重复提交。</p>}
            {revisionTrialEntry.outcome.outcome === "applied_improved" && revisionTrialEntry.outcome.child_revision_id === project.current &&
              <button type="button" className="plain" disabled={disabled} onClick={onUndo}>撤销本次修正（切回上一版）</button>}
          </div>}
          <p className="review-muted">
            安全修正只提交一次；同一接缝预算用尽后客户端禁用再次提交（服务端仍会强制 project_seam 一次）。锁/人工改字冲突返回结构化错误且零写。
          </p>
        </section>}

        <section className="review-card" aria-label="保护、锁定与解锁">
          <div className="review-card-head">
            <h3>保护与锁定</h3>
            <span className="review-muted">固定第 {selectedRevision.number} 版 · {selectedRevision.frames} 帧</span>
          </div>
          {protection.loading && <p className="review-muted">正在读取保护记录…</p>}
          {protection.failure && <FailureBox failure={protection.failure}>
            {protection.failure.repairable && <div className="review-inline-actions">
              <button type="button" className="plain" disabled={disabled || isPending(ops, `repair:${project.id}`)}
                onClick={() => void repairProtection()}>修复保护记录</button>
            </div>}
          </FailureBox>}
          <div className="review-lock-form">
            <div className="review-lock-opening">
              <button type="button" className="plain" disabled={disabled || openingFrames <= 0 || isPending(ops, `lock:${project.id}:${selectedRevision.id}:0:${openingFrames}`)}
                onClick={() => void submitLock("opening", 0, openingFrames)}>
                保护开头（0–{openingFrames} 帧）
              </button>
              <span className="review-muted">默认开头约 1 秒，按固定版本帧数取整</span>
            </div>
            <div className="review-trial-grid">
              <label className="review-field">
                <span>锁定起始帧</span>
                <input aria-label="锁定起始帧" type="number" min={0} max={selectedRevision.frames} step={1}
                  value={Number.isFinite(lockStart) ? lockStart : 0}
                  onChange={(event) => setLockStart(Number(event.target.value))}
                  disabled={disabled || isPending(ops, `lock:${project.id}:${selectedRevision.id}:${lockStart}:${lockEnd}`)} />
              </label>
              <label className="review-field">
                <span>锁定结束帧（不含）</span>
                <input aria-label="锁定结束帧" type="number" min={1} max={selectedRevision.frames} step={1}
                  value={Number.isFinite(lockEnd) ? lockEnd : 0}
                  onChange={(event) => setLockEnd(Number(event.target.value))}
                  disabled={disabled || isPending(ops, `lock:${project.id}:${selectedRevision.id}:${lockStart}:${lockEnd}`)} />
              </label>
            </div>
            <div className="review-inline-actions">
              <button type="button" className="plain"
                disabled={disabled || isPending(ops, `lock:${project.id}:${selectedRevision.id}:${lockStart}:${lockEnd}`)}
                onClick={() => void submitLock("range", lockStart, lockEnd)}>
                锁定范围
              </button>
              <span className="review-muted">时间为固定版本时间线帧；范围需在 0–{selectedRevision.frames} 内</span>
            </div>
          </div>
          {lockNotice && <p className="review-notice" role="status">{lockNotice}</p>}
          {lockFailure && <FailureBox failure={lockFailure} />}
          <div className="review-subsection">
            <h4>当前版本生效的锁（{locks.length}）</h4>
            {locks.length === 0 && <p className="review-muted">当前版本没有锁定范围。</p>}
            <ul className="review-lock-list">
              {locks.map((lock) => {
                const unlockObject = unlockObjectForLock(lock);
                const unlockKey = `unlock:${project.id}:${selectedRevision.id}:${lock.lock_id}`;
                return <li key={lock.lock_id}>
                  <div>
                    <strong>{lockRangeSummary(lock)}</strong>
                    <span className="review-muted"> · 锁 <code title={lock.lock_id}>{lock.lock_id}</code></span>
                    {lock.targets && lock.targets.length > 0 && <span className="review-muted"> · {(lock.targets ?? []).map((target) => target.kind ?? "range").join("/")}</span>}
                  </div>
                  <button type="button" className="plain" disabled={disabled || !unlockObject || isPending(ops, unlockKey)}
                    title={!unlockObject ? "该保护对象由其他入口创建，无法在此重建解锁对象。" : "解除该锁"}
                    onClick={() => void submitUnlock(lock)}>
                    解锁
                  </button>
                </li>;
              })}
            </ul>
          </div>
        </section>

        <section className="review-card" aria-label="字幕与人工改字">
          <div className="review-card-head">
            <h3>字幕与人工改字</h3>
            <span className="review-muted">只改一行字幕，基于固定版本 {selectedRevision.id.slice(0, 8)}…</span>
          </div>
          {selectedRevision.id !== project.current && <p className="review-warning-text">
            当前查看的是历史版本，不能直接改字；请先「以此版继续」切为当前版本。
          </p>}
          {manualCaptionEdits.length > 0 && <div className="review-subsection">
            <h4>人工改字保护记录（{manualCaptionEdits.length}）</h4>
            <ul className="review-bullet-list">
              {manualCaptionEdits.map((edit, index) => <li key={`${edit.edit_id ?? index}-${edit.caption_id ?? index}`}>
                <code>{edit.caption_id}</code> · 「{edit.text}」
                {edit.timeline_range && <span> · {formatRange(edit.timeline_range)}</span>}
              </li>)}
            </ul>
          </div>}
          {captionList.length === 0 && orphanDrafts.length === 0 && <p className="review-muted">当前版本没有字幕。可先在台词面板生成字幕后再手工改字。</p>}
          <ul className="review-caption-list">
            {captionList.map((caption, index) => {
              if (!caption.id) return <li key={`caption-noid-${index}`} className="review-muted">
                字幕 {index + 1}「{caption.text}」缺少稳定 ID，无法人工改字。
              </li>;
              const key = captionDraftKey(selectedRevision.id, caption.id);
              const draft = captionDrafts[key];
              const protectedCaption = manualCaptionEdits.some((edit) => edit.caption_id === caption.id);
              const status = draft ? captionDraftStatus(draft, selectedRevision, project.current, manualCaptionEdits) : null;
              const captionPending = isPending(ops, `caption:${project.id}:${selectedRevision.id}:${caption.id}`);
              return <li key={caption.id} className="review-caption-item">
                <div className="review-caption-head">
                  <span className="review-muted">
                    {rate ? `${stamp(caption.start_frame, rate, true)} – ${stamp(caption.end_frame, rate, true)}` : `${caption.start_frame}–${caption.end_frame}`}
                  </span>
                  <code title={caption.id}>{caption.id.slice(0, 12)}…</code>
                  {protectedCaption && <span className="review-chip tone-warn">人工改字已保护</span>}
                  {draft?.submitted && <span className="review-chip tone-progress">已提交，等待新版本</span>}
                </div>
                {!draft && <>
                  <p className="review-caption-text">{caption.text}</p>
                  <div className="review-inline-actions">
                    <button type="button" className="plain" disabled={disabled || protectedCaption}
                      title={protectedCaption ? "该字幕已受人工改字保护，不能再次覆盖" : "编辑这一行字幕"}
                      onClick={() => beginCaptionDraft(caption)}>
                      改这一行
                    </button>
                    {protectedCaption && <span className="review-muted">人工改字已保护，当前版本不允许再次覆盖。</span>}
                  </div>
                </>}
                {draft && <>
                  <label className="review-field">
                    <span>字幕正文（第 {selectedRevision.number} 版 · {caption.id.slice(0, 8)}…）</span>
                    <textarea aria-label={`编辑字幕 ${caption.id}`} rows={2} value={draft.text}
                      disabled={disabled || captionPending || !!draft.submitted}
                      onChange={(event) => updateCaptionDraft(draft, event.target.value)} />
                  </label>
                  {status?.message && <p className="review-muted">{status.message}</p>}
                  {status?.status === "stale_base" && <p className="review-warning-text" role="alert">原字幕已被外部更新为「{caption.text}」；你的草稿仍是「{draft.text}」，未自动覆盖。</p>}
                  <div className="review-inline-actions">
                    <button type="button" className="primary review-primary"
                      disabled={disabled || captionPending || !!draft.submitted || status?.status !== "ok"}
                      onClick={() => void saveCaption(caption, draft)}>
                      {captionPending ? "正在保存…" : "保存这一行字幕"}
                    </button>
                    <button type="button" className="plain" disabled={disabled || captionPending || !!draft.submitted}
                      onClick={() => {
                        onCaptionDraft(key, null);
                        setCaptionNotice("已放弃未保存字幕草稿。");
                        setCaptionFailure(null);
                      }}>
                      放弃草稿
                    </button>
                  </div>
                </>}
              </li>;
            })}
            {orphanDrafts.map(([key, draft]) => <li key={key} className="review-caption-item">
              <div className="review-caption-head">
                <code>{draft.captionId}</code>
                <span className="review-chip tone-warn">字幕已不存在</span>
              </div>
              <p className="review-warning-text">目标字幕在当前版本已不存在；未发送文本已保留在下方，不会自动覆盖或丢弃。</p>
              <label className="review-field">
                <span>未发送的字幕草稿（保留）</span>
                <textarea aria-label="保留下来的字幕草稿" rows={2} value={draft.text}
                  onChange={(event) => updateCaptionDraft(draft, event.target.value)} />
              </label>
              <button type="button" className="plain" onClick={() => onCaptionDraft(key, null)}>放弃草稿</button>
            </li>)}
          </ul>
          {captionNotice && <p className="review-notice" role="status">{captionNotice}</p>}
          {captionFailure && <FailureBox failure={captionFailure} />}
        </section>

        <section className="review-card" aria-label="预览状态与重试">
          <div className="review-card-head">
            <h3>预览重试（固定版本）</h3>
            <span className="review-muted">不新增版本，不移动当前版本</span>
          </div>
          {previewUi && <div className="review-preview-state">
            <span className={`preview-state-label tone-${previewUi.tone}`}>{previewUi.label}</span>
            <strong>{previewUi.title}</strong>
            {previewUi.errorCode && <span>错误代码：<code>{previewUi.errorCode}</code></span>}
            {previewUi.errorMessage && <p>{previewUi.errorMessage}</p>}
            <p className="review-muted">{previewUi.description}</p>
          </div>}
          <div className="review-inline-actions">
            <button type="button" className="plain"
              disabled={disabled || previewRetryEntry?.phase === "pending"}
              onClick={() => void retryPreview()}>
              {previewRetryEntry?.phase === "pending" ? "正在重试预览…" : previewLoading ? "正在刷新预览状态…" : "重试预览（固定版本）"}
            </button>
            <button type="button" className="plain" disabled={previewLoading} onClick={onReloadPreview}>刷新预览状态</button>
          </div>
          {previewRetryEntry?.outcome && <div className="review-outcome" role="status">
            <dl className="review-facts">
              <div><dt>状态</dt><dd>{previewRetryEntry.outcome.state ?? "—"}</dd></div>
              <div><dt>结果</dt><dd>{previewRetryEntry.outcome.outcome ?? "—"}</dd></div>
              <div><dt>预览已更新</dt><dd>{previewRetryEntry.outcome.preview_changed ? "是" : "否"}</dd></div>
              <div><dt>新增版本</dt><dd>{previewRetryEntry.outcome.new_version ? "是（异常，应复核）" : "否"}</dd></div>
              {previewRetryEntry.outcome.error && <div><dt>错误</dt><dd><code>{previewRetryEntry.outcome.error.code}</code> · {previewRetryEntry.outcome.error.message}</dd></div>}
            </dl>
          </div>}
          {previewRetryEntry?.failure && <FailureBox failure={previewRetryEntry.failure} />}
        </section>

        <details className="review-card review-evidence-details">
          <summary>完整文本证据（无音频客户端/本地引用）</summary>
          <pre>{report.text_evidence || "（服务端未返回文本证据）"}</pre>
        </details>
      </div>
    </div>}
  </section>;
}

function auditionStatusLoading(entry: { status?: string } | null | undefined): boolean {
  return entry?.status === "loading";
}

function isPending(ops: { pending: Record<string, unknown> }, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(ops.pending, key);
}
