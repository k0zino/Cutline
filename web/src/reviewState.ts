// Pure seam-review state, schemas and guards for C07.
// This module must stay free of React/DOM/runtime imports so Node's native
// TypeScript test runner can import it directly.

// ---------------------------------------------------------------------------
// Structured API failures (C03/C05 envelopes, legacy {error:string}, network)
// ---------------------------------------------------------------------------

export interface ApiFailure {
  code: string;
  message: string;
  retryable: boolean;
  status?: number;
  path?: string;
  reason?: string;
  protectionCode?: string;
  lockId?: string;
  repairable?: boolean;
  repairAction?: string;
  context?: Record<string, unknown>;
}

const CJK = /[\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff]/;
const PATH_PREFIX = /(?:\/(?:Users|home|root|Volumes|private\/var|var\/folders)\/|[A-Za-z]:\\Users\\|~\/)/i;

export function truncateText(text: string, limit: number): string {
  if (!Number.isFinite(limit) || limit <= 0) return "";
  const points = Array.from(text);
  if (points.length <= limit) return text;
  return `${points.slice(0, Math.max(0, limit - 1)).join("")}…`;
}

/** Bounded, control-free display text; strips obvious credentials and absolute paths. */
export function safeDisplayMessage(raw: unknown, fallback: string, limit = 240): string {
  if (typeof raw !== "string") return truncateText(fallback, limit);
  let text = raw.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim();
  if (!text) return truncateText(fallback, limit);
  text = text
    .replace(/\bBearer\s+[A-Za-z0-9._~+/=:%-]+/gi, "Bearer [已隐藏]")
    .replace(/\bBasic\s+[A-Za-z0-9+/=]{8,}/gi, "Basic [已隐藏]")
    .replace(
      /\b((?:access|refresh|id|auth)[_-]?token|api[_-]?key|token|secret|password|passwd)\b(["']?\s*[:=]\s*["']?)([A-Za-z0-9._~+/=:%@-]{4,})/gi,
      (match, name: string, sep: string, value: string) => (value.length >= 4 ? `${name}${sep}[已隐藏]` : match),
    )
    .replace(/((?:sk|pk)_(?:live|test)_[A-Za-z0-9]{6,})/gi, "[已隐藏]")
    .replace(/\b(sk-[A-Za-z0-9][A-Za-z0-9_-]{4,})\b/g, "[已隐藏]");
  // Replace absolute path tokens without eating the following Chinese prose.
  const parts: string[] = [];
  let cursor = 0;
  while (cursor < text.length) {
    const rest = text.slice(cursor);
    const match = PATH_PREFIX.exec(rest);
    if (!match) {
      parts.push(rest);
      break;
    }
    const start = cursor + match.index;
    parts.push(text.slice(cursor, start));
    let end = start + match[0].length;
    while (end < text.length) {
      const ch = text[end];
      if (/[\s"'`<>，。；：！？、,;|#））」』]/.test(ch)) break;
      if (CJK.test(ch)) break;
      end += 1;
    }
    parts.push("[本地路径]");
    cursor = Math.max(end, start + match[0].length);
  }
  text = parts.join("");
  return truncateText(text, limit);
}

function asRecord(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null;
}

function stringValue(record: Record<string, unknown> | null, key: string): string | undefined {
  const value = record?.[key];
  return typeof value === "string" && value.trim() ? value : undefined;
}

function boolValue(record: Record<string, unknown> | null, key: string): boolean | undefined {
  const value = record?.[key];
  return typeof value === "boolean" ? value : undefined;
}

function failureFromEnvelope(error: Record<string, unknown>, status: number): ApiFailure {
  const context = asRecord(error.context) ?? undefined;
  const code = safeCode(stringValue(error, "code") ?? "http_error");
  const rawRetryable = boolValue(error, "retryable") ?? boolValue(context ?? null, "retryable");
  const fallback = code === "endpoint_unauthorized" ? "仅允许本机同源请求" : `请求失败（${status || "网络"}）`;
  const message = safeDisplayMessage(error.message, fallback);
  const failure: ApiFailure = {
    code,
    message,
    retryable: rawRetryable ?? (status >= 500 || status === 429 || status === 0),
    status: status || undefined,
  };
  const path = stringValue(error, "path");
  if (path) failure.path = safeDisplayMessage(path, "$", 128);
  if (context) failure.context = context;
  const reason = stringValue(context ?? null, "reason") ?? stringValue(error, "reason");
  if (reason) failure.reason = safeCode(reason);
  const protectionCode = stringValue(context ?? null, "protection_code") ?? stringValue(error, "protection_code");
  if (protectionCode) failure.protectionCode = safeCode(protectionCode);
  const lockId = stringValue(context ?? null, "lock_id") ?? stringValue(error, "lock_id");
  if (lockId && /^[A-Za-z0-9-]{1,80}$/.test(lockId)) failure.lockId = lockId;
  const repairable = boolValue(context ?? null, "repairable") ?? boolValue(error, "repairable");
  if (repairable !== undefined) failure.repairable = repairable;
  const repairAction = stringValue(context ?? null, "repair_action") ?? stringValue(error, "repair_action");
  if (repairAction) failure.repairAction = safeCode(repairAction);
  return failure;
}

function safeCode(raw: string): string {
  const trimmed = raw.trim();
  return /^[A-Za-z0-9_.-]{1,80}$/.test(trimmed) ? trimmed : "unknown_error";
}

/** Parse non-2xx response text from either structured review/protection envelopes or legacy errors. */
export function parseApiFailure(status: number, bodyText: string): ApiFailure {
  const trimmed = (bodyText ?? "").trim();
  if (!trimmed) {
    if (status === 0) {
      return { code: "network", message: "无法连接本机服务，请确认 Cutline 仍在运行", retryable: true };
    }
    return {
      code: status === 409 ? "conflict" : "http_error",
      message: `请求失败（${status}）`,
      retryable: status >= 500 || status === 429,
      status,
    };
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    if (status === 0) return { code: "network", message: safeDisplayMessage(trimmed, "无法连接本机服务"), retryable: true };
    return {
      code: status === 409 ? "conflict" : "http_error",
      message: safeDisplayMessage(trimmed, `请求失败（${status}）`),
      retryable: status >= 500 || status === 429,
      status,
    };
  }
  const record = asRecord(parsed);
  if (!record) {
    return { code: "http_error", message: `请求失败（${status || "网络"}）`, retryable: status >= 500, status };
  }
  if (record.ok === false) {
    const error = asRecord(record.error);
    if (error) return failureFromEnvelope(error, status);
    const text = stringValue(record, "error") ?? stringValue(record, "message");
    if (text) {
      return {
        code: safeCode(stringValue(record, "code") ?? (status === 409 ? "conflict" : "http_error")),
        message: safeDisplayMessage(text, `请求失败（${status}）`),
        retryable: status >= 500 || status === 429,
        status,
      };
    }
  }
  // Legacy routes: { "error": "<text>" } or { "error": { ... } }
  const legacyError = record.error;
  if (typeof legacyError === "string" && legacyError.trim()) {
    return {
      code: safeCode(stringValue(record, "code") ?? (status === 409 ? "conflict" : "request_failed")),
      message: safeDisplayMessage(legacyError, `请求失败（${status}）`),
      retryable: status >= 500 || status === 429,
      status,
    };
  }
  const nested = asRecord(legacyError);
  if (nested) return failureFromEnvelope(nested, status);
  const message = stringValue(record, "message");
  return {
    code: safeCode(stringValue(record, "code") ?? (status === 409 ? "conflict" : "http_error")),
    message: safeDisplayMessage(message, `请求失败（${status || "网络"}）`),
    retryable: status >= 500 || status === 429,
    status,
  };
}

const FAILURE_TITLES: Record<string, string> = {
  network: "本机服务暂时不可达",
  endpoint_unauthorized: "本机请求被拒绝",
  invalid_request: "请求参数无效",
  project_mismatch: "项目身份不匹配",
  project_not_found: "找不到该项目",
  revision_not_found: "找不到指定剪辑版本",
  seam_not_found: "找不到该接缝",
  parent_revision_missing: "接缝的父版本不存在",
  audition_no_audio: "该版本没有可用音轨",
  audition_media_missing: "缺少可读媒体文件",
  preview_failed: "预览生成失败",
  locked_region: "目标位于锁定或保护区域",
  corrupt_protection: "保护记录损坏或不一致",
  protection_inconsistent: "保护记录需要修复",
  unrepairable_protection: "保护记录无法自动修复",
  already_locked: "该范围已经被锁定",
  not_locked: "该范围当前没有被锁定",
  request_conflict: "请求号已用于不同内容",
  stale_revision: "版本已变化",
  parent_conflict: "提交时父版本已变化",
  trial_scope_rejected: "候选或批准范围不符合要求",
  trial_not_high_risk: "当前接缝不是高风险",
  trial_no_margin: "该接缝没有足够可恢复余量",
  trial_not_restorable: "该接缝无法按当前范围恢复",
  trial_budget_exhausted: "安全修正预算已用尽或超出",
  corrupt_record: "审片记录损坏",
  storage: "无法访问本机存储",
  conflict: "状态冲突，请刷新后重试",
};

const REASON_HINTS: Record<string, string> = {
  adjacent_clips_not_flush: "接缝两侧片段被其他素材隔开（例如中间插入了 B-roll）；请先移除或移开障碍，再对同一接缝重试。",
  seam_kind_not_restorable: "此类接缝不支持安全修正恢复；可以试听或用普通编辑处理。",
  restore_range_outside_removed_range: "批准范围超出了该接缝记录的可恢复区间，请缩小范围或恢复完整区间。",
  restore_range_without_recoverable_margin: "批准范围超出该接缝记录的可恢复余量。",
  restore_range_outside_asset: "批准范围超出素材长度。",
  restore_exceeds_budget: "本次恢复需要的变化帧数超过批准预算。",
  no_change_budget: "批准预算必须大于 0 帧。",
  scope_not_approved: "需要显式勾选批准本次范围后才能提交。",
  candidate_not_in_approved_scope: "候选 ID 不在批准的白名单中。",
  max_attempts_must_be_one: "安全修正每次只能尝试一次。",
  manual_caption_overwritten: "该字幕已经是人工改字，当前版本不允许再次覆盖。",
  manual_caption_removed: "该字幕已受人工改字保护，不能删除。",
  locked_source_range_removed: "编辑范围命中锁定区域，请先解锁或避开该范围。",
  main_and_backup_corrupt: "保护主记录与备份都损坏；已保留原件，请人工处理。",
};

export interface FailureDescription {
  title: string;
  detail: string;
  hint?: string;
  code: string;
  reason?: string;
  protectionCode?: string;
  lockId?: string;
  repairable?: boolean;
  repairAction?: string;
}

export function describeApiFailure(failure: ApiFailure | null | undefined): FailureDescription {
  if (!failure) return { title: "", detail: "", code: "" };
  const title = FAILURE_TITLES[failure.code] ?? (failure.code === "conflict" ? "状态冲突" : "操作未完成");
  const hintKey = failure.reason ?? failure.protectionCode;
  const hint = (hintKey && REASON_HINTS[hintKey])
    ?? (failure.code === "locked_region" ? "请先解除对应锁定，或选择未被保护的范围。" : undefined)
    ?? (failure.code === "audition_no_audio" ? "该版本没有音轨，无法生成 A/B 试听；仍可查看文本证据与本地引用，不会标记已听或已确认。" : undefined)
    ?? (failure.code === "audition_media_missing" || failure.code === "preview_failed"
      ? "可先对固定版本重试预览（不会新增版本），成功后再重新加载试听。"
      : undefined)
    ?? (failure.repairable ? "可尝试修复保护记录后重试。" : undefined);
  return {
    title,
    detail: failure.message,
    hint,
    code: failure.code,
    reason: failure.reason,
    protectionCode: failure.protectionCode,
    lockId: failure.lockId,
    repairable: failure.repairable,
    repairAction: failure.repairAction,
  };
}

// ---------------------------------------------------------------------------
// URL builders using fixed revisions (never current/latest)
// ---------------------------------------------------------------------------

const UNSTABLE_REVISIONS = /^(?:current|latest|null|none|empty)$/i;

export function fixedRevisionValue(raw: string | null | undefined): string | null {
  if (typeof raw !== "string" || !raw || raw !== raw.trim()) return null;
  if (/[\u0000-\u001f\u007f]/.test(raw)) return null;
  if (UNSTABLE_REVISIONS.test(raw)) return null;
  return raw;
}

function segment(value: string): string {
  return encodeURIComponent(value);
}

export function reviewSeamsPath(
  projectId: string,
  revisionId: string,
  params?: { limit?: number; offset?: number },
): string {
  const fixed = fixedRevisionValue(revisionId);
  if (!projectId || !fixed) throw new Error("需要固定的项目与版本 UUID");
  let path = `/api/projects/${segment(projectId)}/review/revisions/${segment(fixed)}/seams`;
  const query: string[] = [];
  if (params?.limit !== undefined) query.push(`limit=${Math.max(1, Math.min(100, Math.floor(params.limit)))}`);
  if (params?.offset !== undefined) query.push(`offset=${Math.max(0, Math.floor(params.offset))}`);
  if (query.length) path += `?${query.join("&")}`;
  return path;
}

export function reviewSeamPath(projectId: string, revisionId: string, seamId: string): string {
  const fixed = fixedRevisionValue(revisionId);
  if (!projectId || !fixed || !seamId || seamId !== seamId.trim()) throw new Error("需要固定的版本与接缝 ID");
  return `/api/projects/${segment(projectId)}/review/revisions/${segment(fixed)}/seams/${segment(seamId)}`;
}

export function reviewSeamsQueryPath(projectId: string, revisionId: string): string {
  const fixed = fixedRevisionValue(revisionId);
  if (!projectId || !fixed) throw new Error("需要固定的项目与版本 UUID");
  return `/api/projects/${segment(projectId)}/review/revisions/${segment(fixed)}/seams/query`;
}

export function reviewAuditionPath(
  projectId: string,
  revisionId: string,
  seamId: string,
  contextMs?: number,
): string {
  let path = `${reviewSeamPath(projectId, revisionId, seamId)}/audition`;
  if (contextMs !== undefined) {
    const bounded = Math.max(100, Math.min(30000, Math.floor(contextMs)));
    path += `?context_ms=${bounded}`;
  }
  return path;
}

export function reviewTrialPath(projectId: string, revisionId: string, seamId: string): string {
  return `${reviewSeamPath(projectId, revisionId, seamId)}/trial`;
}

export function previewRetryPath(projectId: string, revisionId: string): string {
  const fixed = fixedRevisionValue(revisionId);
  if (!projectId || !fixed) throw new Error("需要固定的项目与版本 UUID");
  return `/api/projects/${segment(projectId)}/versions/${segment(fixed)}/preview/retry`;
}

export function protectionsPath(projectId: string): string {
  return `/api/projects/${segment(projectId)}/protections`;
}

export function protectionLockPath(projectId: string): string {
  return `/api/projects/${segment(projectId)}/protections/locks`;
}

export function protectionUnlockPath(projectId: string): string {
  return `/api/projects/${segment(projectId)}/protections/unlocks`;
}

export function protectionRepairPath(projectId: string): string {
  return `/api/projects/${segment(projectId)}/protections/repair`;
}

export function projectEditsPath(projectId: string): string {
  return `/api/projects/${segment(projectId)}/edits`;
}

export function projectCurrentPath(projectId: string): string {
  return `/api/projects/${segment(projectId)}/current`;
}

// ---------------------------------------------------------------------------
// C05 response shapes (tolerant optional fields)
// ---------------------------------------------------------------------------

export type RiskLevel = "high" | "medium" | "low" | "none" | "unknown";

export interface SeamFrameRange {
  start_frame: number;
  end_frame: number;
}

export interface SeamRisk {
  seam_id: string;
  kind?: string;
  timeline_frame?: number;
  left_clip?: string | null;
  right_clip?: string | null;
  risk_level?: RiskLevel | string;
  score?: number;
  score_breakdown?: { code: string; severity: string; points: number }[];
  risk_factors?: { code: string; severity: string; evidence?: string; message?: string }[];
  evidence?: {
    left_clip?: unknown;
    right_clip?: unknown;
    effective_source_range?: SeamFrameRange | null;
    removed_source_range?: SeamFrameRange | null;
    restored_source_range?: SeamFrameRange | null;
    recoverable_source_range?: SeamFrameRange | null;
    adjacent_clips_flush?: boolean;
    seam_timeline_ms?: number | null;
    protection?: {
      seam_locked?: boolean;
      seam_protected?: boolean;
      intersects_locked?: boolean;
      intersects_protected?: boolean;
      mapping_unknown?: boolean;
      locked_clips?: string[];
      protected_clips?: string[];
    };
    word_evidence?: { word_id?: string; text_preview?: string }[];
    audio?: Record<string, unknown> | null;
  };
  missing_items?: { code: string; seam_id?: string | null; detail?: string }[];
  feasible_fixes?: {
    code: string;
    description?: string;
    expected_effect?: string;
    requires_human?: boolean;
    risk?: string;
    blocked_by_protection?: boolean;
  }[];
  protected_or_locked?: {
    locked?: boolean;
    protected?: boolean;
    preserved_as_is?: boolean;
    auto_modification_allowed?: boolean;
    manual_action_required?: boolean;
    note?: string;
  };
  confirmed_by_human?: boolean;
}

export interface MissingItem {
  code: string;
  seam_id?: string | null;
  detail?: string;
}

export interface SeamFixGroup {
  seam_id: string;
  fixes: {
    code: string;
    description?: string;
    expected_effect?: string;
    requires_human?: boolean;
    risk?: string;
    blocked_by_protection?: boolean;
  }[];
}

export interface SeamManualJudgment {
  revision_id?: string;
  status?: string;
  confirmed_by_human?: boolean;
  human_verified?: boolean;
  listened?: boolean;
  declared_confirmed_by_human?: boolean;
  declared_human_verified?: boolean;
  real_vote_count?: number;
  has_real_votes?: boolean;
  stale?: boolean;
  note?: string;
  approval_separate_from_risk?: boolean;
  auto_approved?: boolean;
  content_fingerprint?: string;
  fingerprint_status?: string;
  fingerprint_bound?: boolean;
}

export interface SeamEvidenceGap {
  gap_id: string;
  clip_id?: string;
  sentence_id?: string | null;
  word_id?: string | null;
  reason?: string;
  source_range?: SeamFrameRange | null;
  timeline_range?: SeamFrameRange | null;
}

export interface SeamSummary {
  total_seams?: number;
  high_risk?: number;
  medium_risk?: number;
  unknown_risk?: number;
  low_risk?: number;
  none_risk?: number;
  protected_or_locked?: number;
  requires_listening?: boolean;
  confirmed_by_human?: boolean;
  headline?: string;
}

export interface RevisionSeamReview {
  schema_version?: string;
  project_id: string;
  revision_id: string;
  revision_number: number;
  revision_fingerprint?: string;
  content_fingerprint: string;
  snapshot_id?: string | null;
  generated_for?: string | null;
  rate?: { num: number; den: number } | null;
  automatic_detection: {
    summary?: SeamSummary;
    seams: SeamRisk[];
    top_risks?: {
      rank: number;
      seam_id: string;
      kind?: string;
      timeline_frame?: number;
      risk_level?: string;
      score?: number;
      primary_reason_code?: string | null;
      primary_evidence?: string;
      top_factor_codes?: string[];
      missing_items?: string[];
    }[];
    ordered_seam_ids: string[];
    selected_seam_id?: string | null;
  };
  missing_inputs: MissingItem[];
  automatic_fixes: SeamFixGroup[];
  manual_judgment: SeamManualJudgment;
  evidence_gaps: SeamEvidenceGap[];
  pagination: {
    offset: number;
    limit: number;
    total_seams: number;
    returned: number;
    next_offset?: number | null;
    sort_order?: string;
    selected_seam_id?: string | null;
  };
  text_evidence?: string;
}

export function parseReviewReport(
  raw: unknown,
  expectedProjectId: string,
  expectedRevisionId: string,
): { report?: RevisionSeamReview; failure?: ApiFailure } {
  const record = asRecord(raw);
  if (!record) {
    return { failure: { code: "invalid_response", message: "服务器返回的审片报告格式无法识别", retryable: true } };
  }
  const projectId = stringValue(record, "project_id");
  const revisionId = stringValue(record, "revision_id");
  if (!projectId || !revisionId) {
    return { failure: { code: "invalid_response", message: "审片报告缺少项目或版本身份", retryable: true } };
  }
  if (projectId !== expectedProjectId || revisionId !== expectedRevisionId) {
    return { failure: { code: "stale_response", message: "收到其他项目或版本的审片报告，已丢弃", retryable: true } };
  }
  const detection = asRecord(record.automatic_detection);
  const pagination = asRecord(record.pagination);
  const contentFingerprint = stringValue(record, "content_fingerprint");
  if (!detection || !pagination || !contentFingerprint || !Array.isArray(detection.seams)) {
    return { failure: { code: "invalid_response", message: "审片报告缺少必要字段，已停止展示", retryable: true } };
  }
  const seams = detection.seams.filter((item): item is SeamRisk => {
    const seam = asRecord(item);
    return !!seam && typeof seam.seam_id === "string" && seam.seam_id.length > 0;
  });
  const ordered = Array.isArray(detection.ordered_seam_ids)
    ? detection.ordered_seam_ids.filter((id): id is string => typeof id === "string" && id.length > 0)
    : [];
  if (seams.length !== detection.seams.length) {
    return { failure: { code: "invalid_response", message: "审片报告含无法识别的接缝条目", retryable: true } };
  }
  const manual = asRecord(record.manual_judgment);
  const report: RevisionSeamReview = {
    schema_version: stringValue(record, "schema_version"),
    project_id: projectId,
    revision_id: revisionId,
    revision_number: typeof record.revision_number === "number" ? record.revision_number : 0,
    revision_fingerprint: stringValue(record, "revision_fingerprint"),
    content_fingerprint: contentFingerprint,
    snapshot_id: typeof record.snapshot_id === "string" ? record.snapshot_id : null,
    generated_for: typeof record.generated_for === "string" ? record.generated_for : null,
    rate: asRecord(record.rate) as RevisionSeamReview["rate"],
    automatic_detection: {
      summary: asRecord(detection.summary) as SeamSummary | undefined,
      seams,
      top_risks: Array.isArray(detection.top_risks) ? detection.top_risks as NonNullable<RevisionSeamReview["automatic_detection"]["top_risks"]> : [],
      ordered_seam_ids: ordered,
      selected_seam_id: typeof detection.selected_seam_id === "string" ? detection.selected_seam_id : null,
    },
    missing_inputs: Array.isArray(record.missing_inputs) ? record.missing_inputs.filter((item): item is MissingItem => !!asRecord(item)) : [],
    automatic_fixes: Array.isArray(record.automatic_fixes) ? record.automatic_fixes.filter((item): item is SeamFixGroup => !!asRecord(item)) : [],
    manual_judgment: (manual ?? {}) as SeamManualJudgment,
    evidence_gaps: Array.isArray(record.evidence_gaps) ? record.evidence_gaps.filter((item): item is SeamEvidenceGap => !!asRecord(item)) : [],
    pagination: {
      offset: typeof pagination.offset === "number" ? pagination.offset : 0,
      limit: typeof pagination.limit === "number" ? pagination.limit : seams.length,
      total_seams: typeof pagination.total_seams === "number" ? pagination.total_seams : seams.length,
      returned: typeof pagination.returned === "number" ? pagination.returned : seams.length,
      next_offset: typeof pagination.next_offset === "number" ? pagination.next_offset : null,
      sort_order: stringValue(pagination, "sort_order"),
      selected_seam_id: typeof pagination.selected_seam_id === "string" ? pagination.selected_seam_id : null,
    },
    text_evidence: typeof record.text_evidence === "string" ? record.text_evidence : "",
  };
  return { report };
}

/** Merge the revision-global prior-review judgment from a query response into a by-ID report. */
export function mergePriorJudgment(
  report: RevisionSeamReview,
  queryReport: RevisionSeamReview | null | undefined,
): RevisionSeamReview {
  if (!queryReport
    || queryReport.project_id !== report.project_id
    || queryReport.revision_id !== report.revision_id
    || queryReport.content_fingerprint !== report.content_fingerprint) return report;
  return { ...report, manual_judgment: queryReport.manual_judgment };
}

export interface SeamAuditionSide {
  side?: "a" | "b";
  role?: string;
  revision_id?: string;
  revision_number?: number;
  revision_fingerprint?: string;
  mix_fingerprint?: string;
  source_kind?: string;
  audio_url?: string;
  artifact_sha256?: string;
  size_bytes?: number;
  codec?: string;
  sample_rate?: number;
  channels?: number;
  timeline_frames?: number;
  timeline_duration_ms?: number;
  window_start_ms?: number;
  window_end_ms?: number;
  window_duration_ms?: number;
  duration_ms?: number;
  truncated_start?: boolean;
  truncated_end?: boolean;
  seam_timeline_frame?: number;
  seam_marker_ms?: number;
  cut_marker_ms?: number;
  cut_marker_frame?: number;
  adjacent_clip_ids?: string[];
  source_asset_ids?: string[];
}

export interface SeamAuditionManifest {
  schema_version?: string;
  project_id: string;
  seam_id: string;
  seam_kind?: string;
  seam_fingerprint?: string;
  boundary_fingerprint?: string;
  adjacent_content_fingerprint?: string;
  mix_fingerprint?: string;
  input_fingerprint: string;
  cache_key?: string;
  parent_revision_id?: string;
  child_revision_id: string;
  parent_revision_number?: number;
  child_revision_number?: number;
  context_ms?: number;
  a: SeamAuditionSide;
  b: SeamAuditionSide;
  approval?: { confirmed_by_human?: boolean; listened?: boolean; auto_marked?: boolean; note?: string };
  cache?: { key?: string; hit?: boolean; rebuilt?: boolean; miss_reason?: string; cache_namespace?: string };
}

export function parseAuditionManifest(
  raw: unknown,
  expectedProjectId: string,
  expectedRevisionId: string,
  expectedSeamId: string,
): { manifest?: SeamAuditionManifest; failure?: ApiFailure } {
  const record = asRecord(raw);
  if (!record) return { failure: { code: "invalid_response", message: "试听清单格式无法识别", retryable: true } };
  const projectId = stringValue(record, "project_id");
  const seamId = stringValue(record, "seam_id");
  const childId = stringValue(record, "child_revision_id");
  const fingerprint = stringValue(record, "input_fingerprint");
  const a = asRecord(record.a);
  const b = asRecord(record.b);
  if (!projectId || !seamId || !childId || !fingerprint || !a || !b) {
    return { failure: { code: "invalid_response", message: "试听清单缺少必要字段", retryable: true } };
  }
  if (projectId !== expectedProjectId || childId !== expectedRevisionId || seamId !== expectedSeamId) {
    return { failure: { code: "stale_response", message: "收到其他项目/版本/接缝的试听结果，已丢弃", retryable: true } };
  }
  return {
    manifest: {
      schema_version: stringValue(record, "schema_version"),
      project_id: projectId,
      seam_id: seamId,
      seam_kind: stringValue(record, "seam_kind"),
      seam_fingerprint: stringValue(record, "seam_fingerprint"),
      boundary_fingerprint: stringValue(record, "boundary_fingerprint"),
      adjacent_content_fingerprint: stringValue(record, "adjacent_content_fingerprint"),
      mix_fingerprint: stringValue(record, "mix_fingerprint"),
      input_fingerprint: fingerprint,
      cache_key: stringValue(record, "cache_key"),
      parent_revision_id: stringValue(record, "parent_revision_id"),
      child_revision_id: childId,
      parent_revision_number: typeof record.parent_revision_number === "number" ? record.parent_revision_number : undefined,
      child_revision_number: typeof record.child_revision_number === "number" ? record.child_revision_number : undefined,
      context_ms: typeof record.context_ms === "number" ? record.context_ms : undefined,
      a: a as SeamAuditionSide,
      b: b as SeamAuditionSide,
      approval: asRecord(record.approval) as SeamAuditionManifest["approval"],
      cache: asRecord(record.cache) as SeamAuditionManifest["cache"],
    },
  };
}

export interface SafeCorrectionOutcome {
  schema_version?: string;
  replayed?: boolean;
  trial_id?: string;
  request_id?: string;
  project_id?: string;
  seam_id?: string;
  candidate_id?: string;
  outcome?: "applied_improved" | "rejected_no_improvement" | string;
  committed?: boolean;
  new_version?: boolean;
  rolled_back?: boolean;
  child_revision_id?: string | null;
  child_revision_number?: number | null;
  current_revision_id?: string | null;
  version_count?: number;
  before?: {
    revision_id?: string;
    revision_number?: number;
    target_seam_present?: boolean;
    target_risk_level?: string | null;
    target_score?: number | null;
    high_risk_count?: number;
    total_seams?: number;
    max_score?: number;
  };
  after?: {
    revision_id?: string;
    revision_number?: number;
    target_seam_present?: boolean;
    target_risk_level?: string | null;
    target_score?: number | null;
    high_risk_count?: number;
    total_seams?: number;
    max_score?: number;
  };
  restore?: {
    asset_id?: string;
    source_range?: SeamFrameRange;
    timeline_frame?: number;
    speed?: number;
    changed_frames?: number;
  };
}

export interface PreviewRetryResponse {
  schema_version?: string;
  project_id?: string;
  revision_id?: string;
  revision_number?: number;
  state?: "saved" | "pending" | "generating" | "playable" | "failed";
  outcome?: string;
  preview_changed?: boolean;
  new_version?: boolean;
  current_revision_id?: string | null;
  version_count?: number;
  preview_url?: string;
  task_id?: string;
  generation?: number;
  size_bytes?: number;
  preview_elapsed_ms?: number;
  error?: { code?: string; message?: string };
  errors_are_structured?: boolean;
}

// ---------------------------------------------------------------------------
// Preview retry store: per project+revision pending/outcome isolation
// ---------------------------------------------------------------------------

export interface PreviewRetryEntry {
  key: string;
  projectId: string;
  revisionId: string;
  requestId: string;
  phase: "pending" | "success" | "error";
  outcome?: PreviewRetryResponse;
  failure?: ApiFailure;
}

export interface PreviewRetryStore {
  entries: Record<string, PreviewRetryEntry>;
  seq: number;
}

export function createPreviewRetryStore(): PreviewRetryStore {
  return { entries: {}, seq: 0 };
}

export function previewRetryEntryKey(projectId: string, revisionId: string): string {
  return `${projectId}:${revisionId}`;
}

export function startPreviewRetry(
  store: PreviewRetryStore,
  projectId: string,
  revisionId: string,
  makeRequestId: (seq: number) => string,
): { state: PreviewRetryStore; allowed: boolean; requestId: string; key: string } {
  const key = previewRetryEntryKey(projectId, revisionId);
  const existing = store.entries[key];
  if (existing?.phase === "pending") {
    return { state: store, allowed: false, requestId: existing.requestId, key };
  }
  const seq = store.seq + 1;
  const requestId = makeRequestId(seq);
  return {
    state: {
      seq,
      entries: {
        ...store.entries,
        [key]: { key, projectId, revisionId, requestId, phase: "pending" },
      },
    },
    allowed: true,
    requestId,
    key,
  };
}

export function finishPreviewRetry(
  store: PreviewRetryStore,
  key: string,
  requestId: string,
  result: { outcome?: PreviewRetryResponse; failure?: ApiFailure },
): PreviewRetryStore {
  const existing = store.entries[key];
  if (!existing || existing.requestId !== requestId || existing.phase !== "pending") return store;
  const next: PreviewRetryEntry = result.failure
    ? { ...existing, phase: "error", failure: result.failure, outcome: undefined }
    : { ...existing, phase: "success", outcome: result.outcome, failure: undefined };
  return { ...store, entries: { ...store.entries, [key]: next } };
}

export function previewRetryFor(
  store: PreviewRetryStore,
  projectId: string,
  revisionId: string,
): PreviewRetryEntry | null {
  return store.entries[previewRetryEntryKey(projectId, revisionId)] ?? null;
}

// ---------------------------------------------------------------------------
// Report reducer: generations + fixed project/revision guards
// ---------------------------------------------------------------------------

export type ReviewQuery =
  | { kind: "list"; offset: number; limit: number }
  | { kind: "seam"; seamId: string };

export interface ReviewReportState {
  projectId: string | null;
  revisionId: string | null;
  requestSeq: number;
  loading: boolean;
  report: RevisionSeamReview | null;
  error: ApiFailure | null;
  query: ReviewQuery;
  selectedSeamId: string | null;
  reloadTick: number;
  lastContext: string | null;
}

export type ReviewReportAction =
  | { type: "target"; projectId: string; revisionId: string | null }
  | { type: "request"; seq: number; projectId: string; revisionId: string; query: ReviewQuery }
  | { type: "resolve"; seq: number; projectId: string; revisionId: string; report: RevisionSeamReview }
  | { type: "reject"; seq: number; projectId: string; revisionId: string; failure: ApiFailure }
  | { type: "selectSeam"; seamId: string | null }
  | { type: "query"; query: ReviewQuery }
  | { type: "reload" };

export function createReviewReportState(): ReviewReportState {
  return {
    projectId: null,
    revisionId: null,
    requestSeq: 0,
    loading: false,
    report: null,
    error: null,
    query: { kind: "list", offset: 0, limit: 3 },
    selectedSeamId: null,
    reloadTick: 0,
    lastContext: null,
  };
}

function contextKey(projectId: string, revisionId: string): string {
  return `${projectId}:${revisionId}`;
}

export function reviewReportReducer(state: ReviewReportState, action: ReviewReportAction): ReviewReportState {
  switch (action.type) {
    case "target": {
      if (state.projectId === action.projectId && state.revisionId === action.revisionId) return state;
      return {
        ...state,
        projectId: action.projectId,
        revisionId: action.revisionId,
        // Invalidate any in-flight response from the previous target.
        requestSeq: state.requestSeq + 1,
        loading: false,
        report: null,
        error: null,
        query: { kind: "list", offset: 0, limit: 3 },
        selectedSeamId: null,
        lastContext: null,
      };
    }
    case "request": {
      if (action.projectId !== state.projectId || action.revisionId !== state.revisionId) return state;
      if (action.seq <= state.requestSeq) return state;
      return {
        ...state,
        requestSeq: action.seq,
        loading: true,
        report: null,
        error: null,
        query: action.query,
        selectedSeamId: action.query.kind === "seam" ? action.query.seamId : state.selectedSeamId,
        lastContext: contextKey(action.projectId, action.revisionId),
      };
    }
    case "resolve": {
      if (action.projectId !== state.projectId || action.revisionId !== state.revisionId) return state;
      if (action.seq !== state.requestSeq) return state;
      if (action.report.project_id !== state.projectId || action.report.revision_id !== state.revisionId) return state;
      const ids = action.report.automatic_detection.seams.map((seam) => seam.seam_id);
      const selected = state.selectedSeamId && ids.includes(state.selectedSeamId)
        ? state.selectedSeamId
        : (ids[0] ?? null);
      return {
        ...state,
        loading: false,
        report: action.report,
        error: null,
        selectedSeamId: selected,
      };
    }
    case "reject": {
      if (action.projectId !== state.projectId || action.revisionId !== state.revisionId) return state;
      if (action.seq !== state.requestSeq) return state;
      return { ...state, loading: false, report: null, error: action.failure };
    }
    case "selectSeam": {
      if (action.seamId === null) return { ...state, selectedSeamId: null };
      const report = state.report;
      if (!report) return state;
      const known = report.automatic_detection.seams.some((seam) => seam.seam_id === action.seamId)
        || report.automatic_detection.ordered_seam_ids.includes(action.seamId);
      if (!known) return state;
      return { ...state, selectedSeamId: action.seamId };
    }
    case "query":
      return {
        ...state,
        query: action.query,
        selectedSeamId: action.query.kind === "seam" ? action.query.seamId : state.selectedSeamId,
        reloadTick: state.reloadTick + 1,
      };
    case "reload":
      return { ...state, reloadTick: state.reloadTick + 1 };
  }
}

export function selectedSeam(report: RevisionSeamReview | null, seamId: string | null): SeamRisk | null {
  if (!report || !seamId) return null;
  return report.automatic_detection.seams.find((seam) => seam.seam_id === seamId) ?? null;
}

export function seamKindLabel(kind: string | undefined): string {
  switch (kind) {
    case "remove_words": return "删词";
    case "restore_pause": return "恢复停顿";
    case "pause_trim": return "停顿剪短";
    case "manual": return "手动剪辑";
    default: return kind || "接缝";
  }
}

export function seamSubIdLabel(seamId: string): string {
  if (/-tail(?:-\d+)?$/.test(seamId)) return "残余子缝（尾段）";
  if (/-mid-\d+(?:-\d+)?$/.test(seamId)) return "残余子缝（中段）";
  return "基础接缝";
}

export function riskLabel(level: string | undefined): string {
  switch (level) {
    case "high": return "高风险";
    case "medium": return "中风险";
    case "low": return "低风险";
    case "none": return "无风险";
    case "unknown": return "风险未知";
    default: return "风险未确认";
  }
}

export function riskTone(level: string | undefined): "high" | "medium" | "low" | "none" | "unknown" {
  return level === "high" || level === "medium" || level === "low" || level === "none" || level === "unknown"
    ? level : "unknown";
}

export function formatMs(ms: number | null | undefined): string {
  if (typeof ms !== "number" || !Number.isFinite(ms)) return "—";
  const clamped = Math.max(0, Math.round(ms));
  const minutes = Math.floor(clamped / 60000);
  const seconds = (clamped % 60000) / 1000;
  return `${minutes}:${seconds.toFixed(2).padStart(5, "0")}`;
}

export function formatRange(range: SeamFrameRange | null | undefined): string {
  if (!range || typeof range.start_frame !== "number" || typeof range.end_frame !== "number") return "—";
  return `[${range.start_frame}, ${range.end_frame}) · ${range.end_frame - range.start_frame} 帧`;
}

export function auditionWindowNote(side: SeamAuditionSide): string {
  const parts: string[] = [];
  const duration = side.window_duration_ms ?? side.duration_ms;
  if (typeof duration === "number") parts.push(`${(duration / 1000).toFixed(2)} 秒`);
  if (typeof side.window_start_ms === "number" && typeof side.window_end_ms === "number") {
    parts.push(`${formatMs(side.window_start_ms)}–${formatMs(side.window_end_ms)}`);
  }
  if (side.truncated_start) parts.push("首部不足，已按真实时间线截短");
  if (side.truncated_end) parts.push("尾部不足，已按真实时间线截短");
  return parts.join(" · ") || "窗口信息缺失";
}

export function auditionSideLabel(side: "a" | "b", sideInfo?: SeamAuditionSide): string {
  const role = side === "a" ? "剪前 A" : "剪后 B";
  const number = sideInfo?.revision_number;
  return typeof number === "number" ? `${role}（第 ${number} 版）` : role;
}

// ---------------------------------------------------------------------------
// Audition store: per-seam manifest, played (not approval), stale guards
// ---------------------------------------------------------------------------

export interface AuditionEntry {
  key: string;
  token: number;
  status: "idle" | "loading" | "ready" | "error";
  manifest: SeamAuditionManifest | null;
  failure: ApiFailure | null;
  playerError: string | null;
}

export interface PlayedRecord {
  fingerprint: string;
  side: "a" | "b";
}

export interface AuditionStore {
  activeKey: string | null;
  entries: Record<string, AuditionEntry>;
  activeSide: "a" | "b" | null;
  playing: boolean;
  played: Record<string, PlayedRecord>;
  tokenSeq: number;
}

export type AuditionAction =
  | { type: "select"; key: string | null }
  | { type: "request"; key: string; token: number }
  | { type: "resolve"; key: string; token: number; manifest: SeamAuditionManifest }
  | { type: "reject"; key: string; token: number; failure: ApiFailure }
  | { type: "side"; key: string; side: "a" | "b" }
  | { type: "stop"; key?: string }
  | { type: "playing"; key: string; playing: boolean }
  | { type: "played"; key: string; side: "a" | "b"; fingerprint: string }
  | { type: "playerError"; key: string; message: string };

export function createAuditionStore(): AuditionStore {
  return {
    activeKey: null,
    entries: {},
    activeSide: null,
    playing: false,
    played: {},
    tokenSeq: 0,
  };
}

export function auditionEntryKey(projectId: string, revisionId: string, seamId: string): string {
  return `${projectId}:${revisionId}:${seamId}`;
}

export function nextAuditionToken(store: AuditionStore): number {
  return store.tokenSeq + 1;
}

export function auditionReducer(state: AuditionStore, action: AuditionAction): AuditionStore {
  switch (action.type) {
    case "select":
      if (state.activeKey === action.key) return state;
      return { ...state, activeKey: action.key, activeSide: null, playing: false };
    case "request": {
      if (action.token <= (state.entries[action.key]?.token ?? 0)) return state;
      return {
        ...state,
        tokenSeq: Math.max(state.tokenSeq, action.token),
        entries: {
          ...state.entries,
          [action.key]: {
            key: action.key,
            token: action.token,
            status: "loading",
            manifest: null,
            failure: null,
            playerError: null,
          },
        },
      };
    }
    case "resolve": {
      const previous = state.entries[action.key];
      if (!previous || previous.token !== action.token) return state;
      const changedFingerprint = previous.manifest?.input_fingerprint
        && previous.manifest.input_fingerprint !== action.manifest.input_fingerprint;
      const isActive = state.activeKey === action.key;
      return {
        ...state,
        activeSide: changedFingerprint || (isActive && !previous.manifest) ? null : state.activeSide,
        playing: changedFingerprint || (isActive && !previous.manifest) ? false : state.playing,
        entries: {
          ...state.entries,
          [action.key]: {
            ...previous,
            status: "ready",
            manifest: action.manifest,
            failure: null,
            playerError: null,
          },
        },
      };
    }
    case "reject": {
      const previous = state.entries[action.key];
      if (!previous || previous.token !== action.token) return state;
      return {
        ...state,
        playing: state.activeKey === action.key ? false : state.playing,
        entries: {
          ...state.entries,
          [action.key]: {
            ...previous,
            status: "error",
            manifest: null,
            failure: action.failure,
            playerError: null,
          },
        },
      };
    }
    case "side":
      return {
        ...state,
        activeKey: action.key,
        activeSide: action.side,
        playing: true,
      };
    case "stop":
      if (action.key !== undefined && state.activeKey !== action.key) return state;
      if (state.activeSide === null && !state.playing) return state;
      return { ...state, activeSide: null, playing: false };
    case "playing":
      if (state.activeKey !== action.key && action.playing) return state;
      if (state.activeKey !== action.key) return state;
      return { ...state, playing: action.playing };
    case "played": {
      const entry = state.entries[action.key];
      if (!entry?.manifest || entry.manifest.input_fingerprint !== action.fingerprint) return state;
      const playedKey = `${action.key}|${action.side}`;
      const existing = state.played[playedKey];
      if (existing && existing.fingerprint === action.fingerprint) return state;
      return { ...state, played: { ...state.played, [playedKey]: { fingerprint: action.fingerprint, side: action.side } } };
    }
    case "playerError": {
      const previous = state.entries[action.key];
      if (!previous) return state;
      return {
        ...state,
        playing: state.activeKey === action.key ? false : state.playing,
        entries: {
          ...state.entries,
          [action.key]: { ...previous, playerError: action.message },
        },
      };
    }
  }
}

export function auditionPlayedFor(
  state: AuditionStore,
  key: string,
  side: "a" | "b",
): boolean {
  const entry = state.entries[key];
  const played = state.played[`${key}|${side}`];
  return !!entry?.manifest && !!played && played.fingerprint === entry.manifest.input_fingerprint;
}

export function auditionAvailability(entry: AuditionEntry | null | undefined): {
  canLoad: boolean;
  canPlay: boolean;
  reason: string | null;
} {
  if (!entry) return { canLoad: true, canPlay: false, reason: null };
  if (entry.status === "loading") return { canLoad: false, canPlay: false, reason: "正在读取试听清单与音频…" };
  if (entry.status === "error") {
    const desc = describeApiFailure(entry.failure);
    return {
      canLoad: true,
      canPlay: false,
      reason: desc.hint ?? `${desc.title}：${desc.detail}（可查看文本证据与本地引用）`,
    };
  }
  if (entry.status !== "ready" || !entry.manifest) return { canLoad: true, canPlay: false, reason: null };
  if (entry.playerError) {
    return {
      canLoad: true,
      canPlay: false,
      reason: `音频加载失败：${entry.playerError}。请重新加载试听或先重试预览。`,
    };
  }
  const a = entry.manifest.a;
  const b = entry.manifest.b;
  const valid = (side: SeamAuditionSide | undefined) =>
    !!side && typeof side.audio_url === "string" && side.audio_url.length > 0
    && (typeof side.size_bytes !== "number" || side.size_bytes > 0);
  if (!valid(a) || !valid(b)) {
    return { canLoad: true, canPlay: false, reason: "试听音频引用缺失或为空，已禁用播放；可查看文本证据。" };
  }
  return { canLoad: true, canPlay: true, reason: null };
}

// ---------------------------------------------------------------------------
// Prior review feedback with content_fingerprint binding
// ---------------------------------------------------------------------------

export interface StoredFeedback {
  project_id: string;
  revision_id: string;
  reviewed_revision: string;
  content_fingerprint: string;
  confirmed_by_human: boolean;
  human_verified: boolean;
  listened: boolean;
  real_vote_count: number;
  reviewer?: string;
  notes?: string;
}

export function feedbackStorageKey(projectId: string, revisionId: string): string {
  return `cutline-review-feedback-${projectId}-${revisionId}`;
}

export function serializeFeedback(feedback: StoredFeedback): string {
  return JSON.stringify({
    version: 1,
    project_id: feedback.project_id,
    revision_id: feedback.revision_id,
    reviewed_revision: feedback.reviewed_revision,
    content_fingerprint: feedback.content_fingerprint,
    confirmed_by_human: feedback.confirmed_by_human,
    human_verified: feedback.human_verified,
    listened: feedback.listened,
    real_vote_count: feedback.real_vote_count,
    reviewer: feedback.reviewer,
    notes: feedback.notes,
  });
}

export function parseStoredFeedback(raw: string | null | undefined): StoredFeedback | null {
  if (!raw) return null;
  let value: unknown;
  try { value = JSON.parse(raw); } catch { return null; }
  const record = asRecord(value);
  if (!record) return null;
  const projectId = stringValue(record, "project_id");
  const revisionId = stringValue(record, "revision_id");
  const reviewed = stringValue(record, "reviewed_revision");
  const fingerprint = stringValue(record, "content_fingerprint");
  if (!projectId || !revisionId || !reviewed || !fingerprint) return null;
  if (typeof record.confirmed_by_human !== "boolean" || typeof record.listened !== "boolean") return null;
  return {
    project_id: projectId,
    revision_id: revisionId,
    reviewed_revision: reviewed,
    content_fingerprint: fingerprint,
    confirmed_by_human: record.confirmed_by_human,
    human_verified: record.human_verified === true,
    listened: record.listened,
    real_vote_count: typeof record.real_vote_count === "number" && record.real_vote_count >= 0
      ? Math.floor(record.real_vote_count) : 0,
    reviewer: stringValue(record, "reviewer"),
    notes: stringValue(record, "notes"),
  };
}

export interface PriorReviewPayload {
  prior_review: {
    confirmed_by_human: boolean;
    human_verified: boolean;
    listened: boolean;
    real_vote_count: number;
    reviewed_revision: string;
    reviewer?: string;
    notes?: string;
  };
  prior_review_fingerprint: string;
}

export function priorReviewPayload(feedback: StoredFeedback): PriorReviewPayload {
  return {
    prior_review: {
      confirmed_by_human: feedback.confirmed_by_human,
      human_verified: feedback.human_verified,
      listened: feedback.listened,
      real_vote_count: feedback.real_vote_count,
      reviewed_revision: feedback.reviewed_revision,
      ...(feedback.reviewer ? { reviewer: feedback.reviewer } : {}),
      ...(feedback.notes ? { notes: feedback.notes } : {}),
    },
    // Send the originally stored fingerprint; the server decides matched/stale.
    prior_review_fingerprint: feedback.content_fingerprint,
  };
}

export function feedbackValidity(
  feedback: StoredFeedback | null | undefined,
  report: RevisionSeamReview | null | undefined,
): "none" | "matched" | "stale_fingerprint" | "stale_revision" | "stale_content" {
  if (!feedback || !report) return "none";
  if (feedback.project_id !== report.project_id || feedback.revision_id !== report.revision_id) return "stale_revision";
  if (feedback.reviewed_revision !== report.revision_id) return "stale_revision";
  if (feedback.content_fingerprint !== report.content_fingerprint) return "stale_fingerprint";
  if (report.manual_judgment.fingerprint_status && report.manual_judgment.fingerprint_status !== "matched"
    && report.manual_judgment.fingerprint_status !== "no_prior_review") return "stale_content";
  return "matched";
}

export interface ReviewStatusView {
  audible: boolean;
  played: boolean;
  confirmed: boolean;
  stale: boolean;
  loading: boolean;
  listened: boolean;
  autoApproved: boolean;
  labels: { audible: string; played: string; confirmed: string; stale: string };
  notes: string[];
}

export interface ReviewStatusOptions {
  loading?: boolean;
}

export function deriveReviewStatus(
  report: RevisionSeamReview | null,
  feedback: StoredFeedback | null,
  audition: { canPlay: boolean; playedSides: ("a" | "b")[] },
  options?: ReviewStatusOptions,
): ReviewStatusView {
  const loading = options?.loading === true;
  const judgment = report?.manual_judgment ?? {};
  const validity = feedbackValidity(feedback, report);
  const serverStale = !!report && (
    judgment.stale === true
    || ["fingerprint_mismatch", "missing_fingerprint", "revision_mismatch"].includes(judgment.fingerprint_status ?? "")
  );
  // No report yet (first load / reload) must not mark local feedback as stale.
  const stale = !!report && (serverStale || (!!feedback && validity !== "matched"));
  const confirmed = !!report && !stale
    && judgment.confirmed_by_human === true
    && judgment.auto_approved !== true
    && judgment.fingerprint_status === "matched";
  const listened = !!report && !stale && judgment.listened === true && judgment.fingerprint_status === "matched";
  const played = audition.playedSides.length > 0;
  const audible = audition.canPlay;
  const notes: string[] = [];
  if (loading) notes.push("正在读取审片报告；本地反馈暂不判定失效。");
  else if (!report && feedback) notes.push("报告尚未就绪；本地反馈待与内容指纹核对，不提前判为失效。");
  if (report && !audible && !played) notes.push("当前没有可播放的 A/B 试听音频；仅显示文本证据与本地引用。");
  if (played && !confirmed) notes.push("已播放 A/B 试听不等于人工认可；确认需要单独操作。");
  if (stale) notes.push("旧的人工确认/试听记录已失效：版本、内容、混音、接缝或保护状态发生变化。");
  if (judgment.auto_approved === true) notes.push("服务器声明自动认可，但客户端不将自动分析视为人工确认。");
  return {
    audible,
    played,
    confirmed,
    stale,
    loading,
    listened,
    autoApproved: judgment.auto_approved === true,
    labels: {
      audible: audible ? "可听" : "不可听",
      played: played ? "已播放（不等于认可）" : "未播放",
      confirmed: confirmed ? "已人工确认" : "未确认",
      stale: !report ? (loading ? "检查中" : "待核对") : stale ? "已失效" : "未失效",
    },
    notes,
  };
}

// ---------------------------------------------------------------------------
// Operations: double-click gate, stable request ids, trial budget state
// ---------------------------------------------------------------------------

export interface OperationState {
  pending: Record<string, { requestId: string; kind: string; startedSeq: number }>;
  last: Record<string, { requestId: string; status: "ok" | "error"; retryable: boolean; code?: string }>;
  seq: number;
}

export function createOperationState(): OperationState {
  return { pending: {}, last: {}, seq: 0 };
}

export interface OperationStartResult {
  state: OperationState;
  allowed: boolean;
  requestId: string;
  blockedBy: "pending" | null;
}

export function operationStart(
  state: OperationState,
  key: string,
  kind: string,
  makeRequestId: (seq: number) => string,
  deterministicRequestId?: string,
): OperationStartResult {
  const pending = state.pending[key];
  if (pending) return { state, allowed: false, requestId: pending.requestId, blockedBy: "pending" };
  const previous = state.last[key];
  const seq = state.seq + 1;
  const reuse = deterministicRequestId
    ?? (previous?.status === "error" && previous.retryable ? previous.requestId : undefined);
  const requestId = reuse ?? makeRequestId(seq);
  return {
    state: {
      ...state,
      seq,
      pending: { ...state.pending, [key]: { requestId, kind, startedSeq: seq } },
    },
    allowed: true,
    requestId,
    blockedBy: null,
  };
}

export function operationFinish(
  state: OperationState,
  key: string,
  result: { status: "ok" | "error"; retryable?: boolean; code?: string },
): OperationState {
  const pending = state.pending[key];
  if (!pending) return state;
  const nextPending = { ...state.pending };
  delete nextPending[key];
  return {
    ...state,
    pending: nextPending,
    last: {
      ...state.last,
      [key]: {
        requestId: pending.requestId,
        status: result.status,
        retryable: result.retryable === true,
        code: result.code,
      },
    },
  };
}

export function fnv1aHex(input: string): string {
  let hash = 0xcbf29ce484222325n;
  const prime = 0x100000001b3n;
  for (let i = 0; i < input.length; i += 1) {
    hash ^= BigInt(input.charCodeAt(i));
    hash = (hash * prime) & 0xffffffffffffffffn;
  }
  return hash.toString(16).padStart(16, "0");
}

export function stableRequestId(prefix: string, parts: string[]): string {
  const cleanPrefix = prefix.replace(/[^A-Za-z0-9._-]/g, "").slice(0, 32) || "req";
  const joined = parts.join("\u001f");
  return `${cleanPrefix}-${fnv1aHex(joined)}-${fnv1aHex(joined.split("").reverse().join(""))}`;
}

export interface TrialEntry {
  projectId: string;
  revisionId: string;
  seamId: string;
  candidateId: string;
  maxChangedFrames: number;
  requestId: string;
  phase: "idle" | "pending" | "done" | "error";
  outcome: SafeCorrectionOutcome | null;
  failure: ApiFailure | null;
  budgetBlocked: boolean;
  replayNotice: boolean;
}

export interface TrialFormInput {
  projectId: string;
  revisionId: string;
  seamId: string;
  candidateId: string;
  maxChangedFrames: number;
  approved: boolean;
  allowedCandidateIds: string[];
}

export function trialIntentKey(input: {
  projectId: string;
  revisionId: string;
  seamId: string;
  candidateId: string;
  maxChangedFrames: number;
}): string {
  return `${input.projectId}:${input.revisionId}:${input.seamId}:${input.candidateId}:${input.maxChangedFrames}`;
}

export function trialRequestId(input: {
  projectId: string;
  revisionId: string;
  seamId: string;
  candidateId: string;
  maxChangedFrames: number;
}): string {
  return stableRequestId("c07-trial", [
    input.projectId,
    input.revisionId,
    input.seamId,
    input.candidateId,
    String(input.maxChangedFrames),
    "restore_removed_range",
    "1",
  ]);
}

export interface TrialValidation {
  ok: boolean;
  reason?: string;
}

export function validateTrialInput(input: TrialFormInput): TrialValidation {
  const candidate = input.candidateId.trim();
  if (!candidate) return { ok: false, reason: "请填写候选 ID。" };
  if (!/^[A-Za-z0-9_.-]{1,128}$/.test(candidate)) {
    return { ok: false, reason: "候选 ID 只能包含字母、数字、下划线、点和连字符（最多 128 字符）。" };
  }
  if (!Number.isInteger(input.maxChangedFrames) || input.maxChangedFrames <= 0) {
    return { ok: false, reason: "变更帧数预算必须是正整数。" };
  }
  if (!input.approved) return { ok: false, reason: "需要显式勾选批准本次候选与预算范围。" };
  if (!input.allowedCandidateIds.includes(candidate)) {
    return { ok: false, reason: "候选 ID 不在批准白名单中。" };
  }
  return { ok: true };
}

export function buildTrialRequest(input: TrialFormInput & { candidateId: string }, requestId: string) {
  return {
    project_id: input.projectId,
    expected_revision: input.revisionId,
    seam_id: input.seamId,
    request_id: requestId,
    candidate: {
      candidate_id: input.candidateId,
      kind: "restore_removed_range",
    },
    scope: {
      approved: true,
      allowed_candidate_ids: [input.candidateId],
      max_attempts: 1,
      max_changed_frames: input.maxChangedFrames,
    },
  };
}

export function trialEntryFrom(
  input: { projectId: string; revisionId: string; seamId: string; candidateId: string; maxChangedFrames: number },
): TrialEntry {
  return {
    ...input,
    requestId: trialRequestId(input),
    phase: "idle",
    outcome: null,
    failure: null,
    budgetBlocked: false,
    replayNotice: false,
  };
}

export type TrialAction =
  | { type: "ensure"; key: string; entry: TrialEntry }
  | { type: "begin"; key: string; requestId: string }
  | { type: "resolve"; key: string; requestId: string; outcome: SafeCorrectionOutcome }
  | { type: "reject"; key: string; requestId: string; failure: ApiFailure }
  | { type: "reset"; key: string };

export type TrialStore = Record<string, TrialEntry>;

export function trialReducer(store: TrialStore, action: TrialAction): TrialStore {
  if (action.type === "reset") {
    const next = { ...store };
    delete next[action.key];
    return next;
  }
  if (action.type === "ensure") {
    if (store[action.key]) return store;
    return { ...store, [action.key]: action.entry };
  }
  const entry = store[action.key];
  if (!entry) return store;
  if (action.type === "begin") {
    if (entry.phase === "pending" || entry.budgetBlocked) return store;
    if (action.requestId !== entry.requestId) return store;
    return {
      ...store,
      [action.key]: { ...entry, phase: "pending", failure: null, replayNotice: false },
    };
  }
  if (entry.phase !== "pending" || entry.requestId !== action.requestId) return store;
  if (action.type === "resolve") {
    const outcome = action.outcome;
    const consumed = outcome.outcome === "applied_improved" || outcome.outcome === "rejected_no_improvement";
    return {
      ...store,
      [action.key]: {
        ...entry,
        phase: "done",
        outcome,
        failure: null,
        budgetBlocked: consumed || entry.budgetBlocked,
        replayNotice: outcome.replayed === true,
      },
    };
  }
  const failure = action.failure;
  const blocked = failure.code === "trial_budget_exhausted"
    || failure.code === "request_conflict"
    || (failure.code === "trial_scope_rejected" && failure.reason === "max_attempts_must_be_one");
  return {
    ...store,
    [action.key]: { ...entry, phase: "error", failure, budgetBlocked: blocked },
  };
}

export function trialSubmitBlockReason(entry: TrialEntry | null | undefined): string | null {
  if (!entry) return null;
  if (entry.phase === "pending") return "安全修正请求正在提交，请等待结果。";
  if (entry.budgetBlocked) {
    if (entry.outcome?.outcome === "applied_improved") return "本接缝已成功应用一次安全修正，不能重复提交。";
    if (entry.outcome?.outcome === "rejected_no_improvement") return "本接缝的修正尝试已记录为未改善，该接缝预算已用尽。";
    return "本接缝的安全修正预算已用尽或请求号冲突，不能再次提交。";
  }
  return null;
}

export function trialErrorHint(entry: TrialEntry | null | undefined): string | null {
  if (!entry || entry.phase !== "error" || !entry.failure) return null;
  const desc = describeApiFailure(entry.failure);
  if (entry.failure.code === "locked_region") return `${desc.title}：解锁后可重试同一请求。`;
  if (entry.failure.code === "stale_revision" || entry.failure.code === "parent_conflict") {
    return "版本已变化，请刷新审片报告后再决定。";
  }
  return desc.hint ?? null;
}

// ---------------------------------------------------------------------------
// Protection state helpers
// ---------------------------------------------------------------------------

export interface ProtectionTarget {
  kind?: string;
  clip_id?: string;
  asset_id?: string;
  source_id?: string;
  source_range?: SeamFrameRange;
  timeline_range?: SeamFrameRange;
  sentence_id?: string;
  word_ids?: string[];
  snapshot_id?: string;
}

export interface ProtectionLock {
  lock_id: string;
  project_id?: string;
  revision_id?: string;
  request_id?: string;
  targets?: ProtectionTarget[];
}

export interface ManualCaptionEdit {
  edit_id?: string;
  caption_id?: string;
  revision_id?: string;
  text?: string;
  timeline_range?: SeamFrameRange;
  transcript_asset?: string | null;
}

export interface RevisionProtection {
  revision_id?: string;
  locks?: ProtectionLock[];
  manual_caption_edits?: ManualCaptionEdit[];
  local_locks?: ProtectionLock[];
  local_unlocks?: string[];
}

export interface ProtectionFile {
  schema_version?: number;
  project_id?: string;
  revisions?: Record<string, RevisionProtection>;
}

export function parseProtectionFile(raw: unknown): ProtectionFile | null {
  const record = asRecord(raw);
  if (!record) return null;
  const protection = asRecord(record.protection) ?? record;
  if (!asRecord(protection.revisions)) return null;
  return protection as unknown as ProtectionFile;
}

export function protectionForRevision(
  file: ProtectionFile | null | undefined,
  revisionId: string,
): { locks: ProtectionLock[]; manualCaptionEdits: ManualCaptionEdit[] } {
  const state = file?.revisions?.[revisionId];
  const locks = Array.isArray(state?.locks)
    ? state.locks.filter((lock): lock is ProtectionLock => !!asRecord(lock) && typeof lock.lock_id === "string")
    : [];
  const manualCaptionEdits = Array.isArray(state?.manual_caption_edits)
    ? state.manual_caption_edits.filter((edit): edit is ManualCaptionEdit => !!asRecord(edit) && typeof edit.caption_id === "string")
    : [];
  return { locks, manualCaptionEdits };
}

export interface UnlockObject {
  kind: "clip" | "range" | "timeline_range";
  clip?: string;
  start_frame?: number;
  end_frame?: number;
}

/** Reconstruct a C03 unlock object for locks created by common entry shapes. */
export function unlockObjectForLock(lock: ProtectionLock): UnlockObject | null {
  const targets = (lock.targets ?? []).filter((target) => !!target && target.timeline_range);
  if (!targets.length) return null;
  const kinds = new Set(targets.map((target) => target.kind ?? "range"));
  if (kinds.size === 1 && kinds.has("clip")) {
    const clip = targets[0].clip_id;
    if (clip && targets.every((target) => target.clip_id === clip)) return { kind: "clip", clip };
    return null;
  }
  if (targets.some((target) => target.kind === "sentence" || target.kind === "word" || target.kind === "word_range")) {
    return null;
  }
  if (!targets.every((target) => target.kind === "range" || target.kind === "clip" || !target.kind)) return null;
  let start = Number.POSITIVE_INFINITY;
  let end = Number.NEGATIVE_INFINITY;
  for (const target of targets) {
    const range = target.timeline_range!;
    if (typeof range.start_frame !== "number" || typeof range.end_frame !== "number") return null;
    start = Math.min(start, range.start_frame);
    end = Math.max(end, range.end_frame);
  }
  if (!Number.isFinite(start) || !Number.isFinite(end) || end <= start || start < 0) return null;
  return { kind: "timeline_range", start_frame: start, end_frame: end };
}

export function lockRangeSummary(lock: ProtectionLock): string {
  const ranges = (lock.targets ?? [])
    .map((target) => target.timeline_range)
    .filter((range): range is SeamFrameRange => !!range && typeof range.start_frame === "number" && typeof range.end_frame === "number");
  if (!ranges.length) return "无时间线范围";
  const start = Math.min(...ranges.map((range) => range.start_frame));
  const end = Math.max(...ranges.map((range) => range.end_frame));
  return `时间线 ${start}–${end} 帧`;
}

/** Default opening-protection length: one second at the project rate, clamped to the revision. */
export function defaultOpeningFrames(frames: number, rate: { num?: number; den?: number } | null | undefined): number {
  if (!Number.isFinite(frames) || frames <= 0) return 0;
  if (!rate || !Number.isFinite(rate.num) || !Number.isFinite(rate.den) || !rate.num || !rate.den
    || rate.num <= 0 || rate.den <= 0) return Math.min(frames, 1);
  return Math.max(1, Math.min(Math.floor(frames), Math.round(rate.num / rate.den)));
}

export function validateTimelineRange(start: number, end: number, frames: number): string | null {
  if (!Number.isInteger(start) || !Number.isInteger(end)) return "起止帧必须是整数。";
  if (start < 0 || end > frames) return `范围必须位于 0–${frames} 帧内。`;
  if (start >= end) return "锁定范围的结束帧必须大于起始帧。";
  return null;
}

// ---------------------------------------------------------------------------
// Caption draft: preservation, external conflict, manual-edit lock
// ---------------------------------------------------------------------------

export interface CaptionDraft {
  projectId: string;
  revisionId: string;
  captionId: string;
  baseText: string;
  text: string;
  submittedTurnId?: string;
  submitted?: boolean;
}

export interface CaptionLike {
  id?: string;
  text?: string;
  start_frame?: number;
  end_frame?: number;
}

export function captionDraftKey(revisionId: string, captionId: string): string {
  return `${revisionId}:${captionId}`;
}

export function captionDraftStatus(
  draft: CaptionDraft,
  revision: { id: string; captions?: CaptionLike[] } | null | undefined,
  currentRevisionId: string | null | undefined,
  manualCaptionEdits: ManualCaptionEdit[],
): { status: "ok" | "not_current" | "missing_caption" | "protected" | "unchanged" | "stale_base" | "empty"; message?: string; caption?: CaptionLike } {
  if (!revision || draft.revisionId !== revision.id) {
    return { status: "missing_caption", message: "目标版本已变化，未发送文本已保留；请核对后再保存。" };
  }
  const caption = (revision.captions ?? []).find((item) => item.id === draft.captionId);
  if (!caption) {
    return { status: "missing_caption", message: "目标字幕在外部更新中已不存在；未发送文本已保留，无法保存。" };
  }
  if (currentRevisionId !== draft.revisionId) {
    return { status: "not_current", message: "只能在当前版本上改字；历史版本可先“以此版继续”。", caption };
  }
  if (manualCaptionEdits.some((edit) => edit.caption_id === draft.captionId)) {
    return { status: "protected", message: "该字幕已受人工改字保护，当前版本不允许再次覆盖。", caption };
  }
  if ((caption.text ?? "") !== draft.baseText) {
    return {
      status: "stale_base",
      message: "该字幕已由外部更新修改；你的未发送文本已保留，请核对后再保存（不会自动覆盖）。",
      caption,
    };
  }
  if (draft.text === draft.baseText) return { status: "unchanged", message: "字幕内容没有变化。", caption };
  if (!draft.text.trim()) return { status: "empty", message: "字幕正文不能为空。", caption };
  return { status: "ok", caption };
}

export function captionDraftAfterProject(
  draft: CaptionDraft,
  project: {
    revisions: { id: string; number: number; parent?: string | null; turn_id?: string; captions?: CaptionLike[] }[];
    turns?: { id: string; status: string; notice?: string | null }[];
  },
): { action: "keep" | "clear" | "failed"; message?: string } {
  if (!draft.submitted || !draft.submittedTurnId) return { action: "keep" };
  const turn = project.turns?.find((item) => item.id === draft.submittedTurnId);
  if (turn && turn.status !== "running" && turn.status !== "done") {
    return {
      action: "failed",
      message: turn.notice
        ? `字幕修改失败：${safeDisplayMessage(turn.notice, "未知错误")}；草稿已保留。`
        : "字幕修改失败，未生成新版本；草稿已保留。",
    };
  }
  const created = project.revisions.find((revision) => revision.turn_id === draft.submittedTurnId);
  if (created) {
    const caption = (created.captions ?? []).find((item) => item.id === draft.captionId);
    if (!caption || (caption.text ?? "") === draft.text) {
      return { action: "clear", message: `字幕已保存到第 ${created.number} 版。` };
    }
    return { action: "keep", message: "新版本已生成，但字幕文本与提交内容不同，已保留草稿供核对。" };
  }
  return { action: "keep" };
}

export function captionDraftsStorageKey(projectId: string): string {
  return `cutline-caption-drafts-${projectId}`;
}

function isCaptionDraft(value: unknown, projectId: string): value is CaptionDraft {
  const record = asRecord(value);
  if (!record) return false;
  const draftProject = stringValue(record, "projectId");
  const revisionId = stringValue(record, "revisionId");
  const captionId = stringValue(record, "captionId");
  if (draftProject !== projectId || !revisionId || !captionId) return false;
  if (typeof record.baseText !== "string" || typeof record.text !== "string") return false;
  if (record.submitted !== undefined && typeof record.submitted !== "boolean") return false;
  if (record.submittedTurnId !== undefined && typeof record.submittedTurnId !== "string") return false;
  return true;
}

/** Serialize drafts for the per-project localStorage key (confirmed/discarded drafts are removed by caller). */
export function serializeCaptionDrafts(drafts: Record<string, CaptionDraft>): string {
  const sanitized: Record<string, CaptionDraft> = {};
  for (const [key, draft] of Object.entries(drafts)) {
    if (captionDraftKey(draft.revisionId, draft.captionId) !== key) continue;
    sanitized[key] = {
      projectId: draft.projectId,
      revisionId: draft.revisionId,
      captionId: draft.captionId,
      baseText: draft.baseText,
      text: draft.text,
      ...(draft.submitted !== undefined ? { submitted: draft.submitted } : {}),
      ...(draft.submittedTurnId ? { submittedTurnId: draft.submittedTurnId } : {}),
    };
  }
  return JSON.stringify({ version: 1, drafts: sanitized });
}

/** Parse persisted drafts for one project; malformed/foreign entries are dropped, never thrown. */
export function parseCaptionDrafts(raw: string | null | undefined, projectId: string): Record<string, CaptionDraft> {
  if (!raw) return {};
  let parsed: unknown;
  try { parsed = JSON.parse(raw); } catch { return {}; }
  const root = asRecord(parsed);
  const draftsRecord = asRecord(root?.drafts);
  if (!root || root.version !== 1 || !draftsRecord) return {};
  const output: Record<string, CaptionDraft> = {};
  for (const [key, value] of Object.entries(draftsRecord)) {
    if (!isCaptionDraft(value, projectId)) continue;
    if (captionDraftKey(value.revisionId, value.captionId) !== key) continue;
    output[key] = value;
  }
  return output;
}

// ---------------------------------------------------------------------------
// External project diff (SSE / polling)
// ---------------------------------------------------------------------------

export interface ProjectVersionMeta {
  id: string;
  current: string | null;
  revisions: { id: string; number: number; parent?: string | null }[];
}

export function projectVersionMeta(project: ProjectVersionMeta | null | undefined): ProjectVersionMeta | null {
  if (!project || typeof project.id !== "string") return null;
  const revisions = Array.isArray(project.revisions)
    ? project.revisions.map((revision) => ({
      id: revision.id,
      number: revision.number,
      parent: revision.parent ?? null,
    }))
    : [];
  return { id: project.id, current: project.current ?? null, revisions };
}

export interface ExternalDiff {
  changed: boolean;
  items: string[];
  addedRevisions: number[];
  removedRevisions: number[];
  currentBefore: string | null;
  currentAfter: string | null;
}

export function revisionNumber(meta: ProjectVersionMeta, id: string | null): number | null {
  if (!id) return null;
  const found = meta.revisions.find((revision) => revision.id === id);
  return found ? found.number : null;
}

export function diffProjectVersions(
  previous: ProjectVersionMeta | null | undefined,
  next: ProjectVersionMeta | null | undefined,
): ExternalDiff {
  if (!previous || !next || previous.id !== next.id) {
    return {
      changed: false,
      items: [],
      addedRevisions: [],
      removedRevisions: [],
      currentBefore: previous?.current ?? null,
      currentAfter: next?.current ?? null,
    };
  }
  const beforeById = new Map(previous.revisions.map((revision) => [revision.id, revision]));
  const afterById = new Map(next.revisions.map((revision) => [revision.id, revision]));
  const added = next.revisions.filter((revision) => !beforeById.has(revision.id));
  const removed = previous.revisions.filter((revision) => !afterById.has(revision.id));
  const items: string[] = [];
  if (previous.current !== next.current) {
    const beforeNumber = revisionNumber(previous, previous.current);
    const afterNumber = revisionNumber(next, next.current);
    const beforeLabel = beforeNumber ? `第 ${beforeNumber} 版` : (previous.current ? "未知版本" : "空时间线");
    const afterLabel = afterNumber ? `第 ${afterNumber} 版` : (next.current ? "未知版本" : "空时间线");
    items.push(`当前版本：${beforeLabel} → ${afterLabel}`);
  }
  if (added.length) items.push(`新增版本：${added.map((revision) => `第 ${revision.number} 版`).join("、")}`);
  if (removed.length) items.push(`移除版本：${removed.map((revision) => `第 ${revision.number} 版`).join("、")}`);
  if (!added.length && !removed.length && previous.current === next.current
    && previous.revisions.length !== next.revisions.length) {
    items.push("版本列表已变化");
  }
  return {
    changed: items.length > 0,
    items,
    addedRevisions: added.map((revision) => revision.number),
    removedRevisions: removed.map((revision) => revision.number),
    currentBefore: previous.current,
    currentAfter: next.current,
  };
}

export function externalChangeNotice(diff: ExternalDiff): string {
  const detail = diff.items.join("；");
  return `检测到外部更新：${detail}。已保留未发送的文字和当前查看版本，未自动切换。点击「刷新项目」才会读取最新内容。`;
}

/**
 * External pending changes are always reported relative to the current local
 * snapshot, using the baseline captured when the pending server snapshot
 * arrived. Own/local revisions that the pending snapshot predates are never
 * reported as external removals or as a current-version rollback, while unseen
 * external branches and genuine external current switches remain visible.
 */
export function diffExternalPending(
  currentInput: ProjectVersionMeta | null | undefined,
  pendingInput: ProjectVersionMeta | null | undefined,
  baseInput?: ProjectVersionMeta | null,
): ExternalDiff {
  const current = projectVersionMeta(currentInput);
  const pending = projectVersionMeta(pendingInput);
  if (!current || !pending || current.id !== pending.id) {
    return {
      changed: false,
      items: [],
      addedRevisions: [],
      removedRevisions: [],
      currentBefore: current?.current ?? null,
      currentAfter: pending?.current ?? null,
    };
  }
  const base = baseInput && baseInput.id === current.id ? projectVersionMeta(baseInput) : current;
  const baseline = base ?? current;
  const currentById = new Map(current.revisions.map((revision) => [revision.id, revision]));
  const pendingById = new Map(pending.revisions.map((revision) => [revision.id, revision]));
  const added = pending.revisions.filter((revision) => !currentById.has(revision.id));
  const removed = baseline.revisions.filter((revision) =>
    !pendingById.has(revision.id) && currentById.has(revision.id));
  const items: string[] = [];
  const currentChanged = (current.current ?? null) !== (pending.current ?? null);
  const pendingCurrentIsNew = !!pending.current && !currentById.has(pending.current);
  const baselineCurrentMatchesLocal = (baseline.current ?? null) === (current.current ?? null);
  if (currentChanged && (pendingCurrentIsNew || baselineCurrentMatchesLocal)) {
    const beforeNumber = revisionNumber(current, current.current);
    const afterNumber = revisionNumber(pending, pending.current);
    const beforeLabel = beforeNumber ? `第 ${beforeNumber} 版` : (current.current ? "未知版本" : "空时间线");
    const afterLabel = afterNumber ? `第 ${afterNumber} 版` : (pending.current ? "未知版本" : "空时间线");
    items.push(`当前版本：${beforeLabel} → ${afterLabel}`);
  }
  if (added.length) items.push(`新增版本：${added.map((revision) => `第 ${revision.number} 版`).join("、")}`);
  if (removed.length) items.push(`移除版本：${removed.map((revision) => `第 ${revision.number} 版`).join("、")}`);
  return {
    changed: items.length > 0,
    items,
    addedRevisions: added.map((revision) => revision.number),
    removedRevisions: removed.map((revision) => revision.number),
    currentBefore: current.current,
    currentAfter: pending.current,
  };
}

export interface ExternalPendingVersions {
  base: ProjectVersionMeta;
  pending: ProjectVersionMeta;
}

/** Stable project version signature for one-shot refresh target preservation. */
export function projectVersionSignature(meta: ProjectVersionMeta | null | undefined): string {
  if (!meta) return "";
  return JSON.stringify([
    meta.id,
    meta.current,
    meta.revisions.map((revision) => [revision.id, revision.number, revision.parent ?? null]),
  ]);
}

export interface RefreshPreserve {
  projectId: string;
  signature: string;
  targetId: string | null;
}

export function makeRefreshPreserve(project: ProjectVersionMeta, targetId: string | null): RefreshPreserve {
  return { projectId: project.id, signature: projectVersionSignature(project), targetId };
}

/** One-shot check: only the exact refreshed project snapshot may keep an existing pinned target. */
export function shouldKeepTargetOnRefresh(
  preserve: RefreshPreserve | null | undefined,
  project: ProjectVersionMeta | null | undefined,
  targetId: string | null | undefined,
): boolean {
  if (!preserve || !project) return false;
  if (preserve.projectId !== project.id) return false;
  if (preserve.signature !== projectVersionSignature(project)) return false;
  if (preserve.targetId !== (targetId ?? null)) return false;
  return !!targetId && project.revisions.some((revision) => revision.id === targetId);
}

// ---------------------------------------------------------------------------
// Scoped async request gate (project identity + monotonically increasing token)
// ---------------------------------------------------------------------------

export interface RequestGateState {
  seq: number;
  active: { token: number; projectId: string; kind: string } | null;
}

export function createRequestGate(): RequestGateState {
  return { seq: 0, active: null };
}

export function beginRequest(
  gate: RequestGateState,
  projectId: string,
  kind: string,
): { gate: RequestGateState; token: number; supersededToken: number | null } {
  const token = gate.seq + 1;
  return {
    gate: { seq: token, active: { token, projectId, kind } },
    token,
    supersededToken: gate.active?.token ?? null,
  };
}

export function isActiveRequest(
  gate: RequestGateState,
  token: number,
  projectId: string,
  aborted = false,
): boolean {
  return !aborted && gate.active?.token === token && gate.active.projectId === projectId;
}

export function canApplyCurrentProjectRequest(
  gate: RequestGateState,
  token: number,
  projectId: string,
  currentProjectId: string | null | undefined,
  aborted = false,
): boolean {
  return isActiveRequest(gate, token, projectId, aborted) && currentProjectId === projectId;
}

export function canApplyRefreshResponse(
  gate: RequestGateState,
  token: number,
  projectId: string,
  currentProjectId: string | null | undefined,
  startedProjectSignature: string,
  currentProjectSignature: string,
  aborted = false,
): boolean {
  return canApplyCurrentProjectRequest(gate, token, projectId, currentProjectId, aborted)
    && startedProjectSignature === currentProjectSignature;
}

export function finishRequest(gate: RequestGateState, token: number): RequestGateState {
  return gate.active?.token === token ? { ...gate, active: null } : gate;
}

export function invalidateRequests(gate: RequestGateState): RequestGateState {
  return { seq: gate.seq + 1, active: null };
}

/** SSE error fallback poll: refresh-style request gate plus external-event ordering. */
export function canApplyFallbackResponse(
  gate: RequestGateState,
  token: number,
  projectId: string,
  currentProjectId: string | null | undefined,
  startedProjectSignature: string,
  currentProjectSignature: string,
  startedExternalSeq: number,
  currentExternalSeq: number,
  aborted = false,
): boolean {
  return canApplyRefreshResponse(
    gate, token, projectId, currentProjectId,
    startedProjectSignature, currentProjectSignature, aborted,
  ) && startedExternalSeq === currentExternalSeq;
}

/** True when every revision in subset still exists with the same number in superset. */
export function projectVersionsCover(
  subsetInput: ProjectVersionMeta | null | undefined,
  supersetInput: ProjectVersionMeta | null | undefined,
): boolean {
  const subset = projectVersionMeta(subsetInput);
  const superset = projectVersionMeta(supersetInput);
  if (!subset || !superset || subset.id !== superset.id) return false;
  const supersetById = new Map(superset.revisions.map((revision) => [revision.id, revision]));
  return subset.revisions.every((revision) => {
    const found = supersetById.get(revision.id);
    return !!found && found.number === revision.number;
  });
}

/** Reject stale polled snapshots missing local-current or pending-external revisions. */
export function isFreshProjectSnapshot(
  currentInput: ProjectVersionMeta | null | undefined,
  incomingInput: ProjectVersionMeta | null | undefined,
  pendingInput?: ProjectVersionMeta | null,
): boolean {
  const current = projectVersionMeta(currentInput);
  const incoming = projectVersionMeta(incomingInput);
  if (!current || !incoming) return false;
  if (!projectVersionsCover(current, incoming)) return false;
  if (pendingInput) {
    const pending = projectVersionMeta(pendingInput);
    if (!pending || pending.id !== current.id) return false;
    if (!projectVersionsCover(pending, incoming)) return false;
  }
  return true;
}

// ---------------------------------------------------------------------------
// Own-write tracking: match only the exact pending request/turn/revision once
// ---------------------------------------------------------------------------

export interface IncomingTurnLike {
  id: string;
  status: string;
  approval?: { id: string };
  reply?: string;
  notice?: string | null;
  revision?: string | null;
  steps?: unknown[];
}

export interface IncomingProjectLike {
  id: string;
  current: string | null;
  revisions: {
    id: string;
    number: number;
    parent?: string | null;
    turn_id?: string;
    captions?: { id?: string; text?: string }[];
  }[];
  turns?: IncomingTurnLike[];
}

export interface OwnTurnPending {
  turnId: string;
  kind: string;
  expectedParent: string | null;
  revisionId: string | null;
}

export interface OwnProjectionPending {
  token: string;
  kind: string;
  expectedParent: string | null;
  expectedRevisionId: string | null;
}

export interface OwnWriteState {
  turns: Record<string, OwnTurnPending>;
  projections: OwnProjectionPending[];
  seq: number;
}

export function createOwnWriteState(): OwnWriteState {
  return { turns: {}, projections: [], seq: 0 };
}

export function registerOwnTurn(
  state: OwnWriteState,
  turnId: string,
  kind: string,
  expectedParent: string | null = null,
): OwnWriteState {
  if (!turnId || state.turns[turnId]) return state;
  return {
    ...state,
    turns: {
      ...state.turns,
      [turnId]: { turnId, kind, expectedParent, revisionId: null },
    },
  };
}

export function registerOwnProjection(
  state: OwnWriteState,
  kind: string,
  expectedParent: string | null,
  expectedRevisionId: string | null,
): { state: OwnWriteState; token: string } {
  const seq = state.seq + 1;
  const token = `own-projection-${seq}`;
  return {
    state: {
      ...state,
      seq,
      projections: [...state.projections, { token, kind, expectedParent, expectedRevisionId }],
    },
    token,
  };
}

export function clearOwnProjection(state: OwnWriteState, token: string): OwnWriteState {
  if (!state.projections.some((projection) => projection.token === token)) return state;
  return { ...state, projections: state.projections.filter((projection) => projection.token !== token) };
}

function turnSnapshot(turn: IncomingTurnLike): string {
  return JSON.stringify([
    turn.id,
    turn.status,
    turn.approval?.id ?? null,
    turn.reply ?? "",
    turn.notice ?? null,
    turn.revision ?? null,
    Array.isArray(turn.steps) ? turn.steps : [],
  ]);
}

function turnsSnapshot(turns: IncomingProjectLike["turns"] | undefined): string {
  return JSON.stringify((turns ?? []).map(turnSnapshot));
}

function pruneTerminalPendingTurns(
  state: OwnWriteState,
  incomingTurns: NonNullable<IncomingProjectLike["turns"]>,
): { state: OwnWriteState; removed: string[] } {
  const byId = new Map(incomingTurns.map((turn) => [turn.id, turn]));
  const removed: string[] = [];
  const turns: Record<string, OwnTurnPending> = {};
  for (const [id, pending] of Object.entries(state.turns)) {
    const turn = byId.get(id);
    if (turn && turn.status !== "running") {
      removed.push(id);
      continue;
    }
    turns[id] = pending;
  }
  if (!removed.length) return { state, removed };
  return { state: { ...state, turns }, removed };
}

/** Explicit project refresh/project switch: drop pending turns that are terminal or gone. */
export function pruneOwnWriteState(state: OwnWriteState, project: IncomingProjectLike | null | undefined): OwnWriteState {
  if (!project) return createOwnWriteState();
  const byId = new Map((project.turns ?? []).map((turn) => [turn.id, turn]));
  let changed = false;
  const turns: Record<string, OwnTurnPending> = {};
  for (const [id, pending] of Object.entries(state.turns)) {
    const turn = byId.get(id);
    if (!turn || turn.status !== "running") {
      changed = true;
      continue;
    }
    turns[id] = pending;
  }
  return changed ? { ...state, turns } : state;
}

export type OwnClassificationKind = "none" | "own" | "external";

export interface OwnClassification {
  state: OwnWriteState;
  kind: OwnClassificationKind;
  apply: boolean;
  diff: ExternalDiff;
  matchedTurnIds: string[];
  matchedProjection?: string;
  reason: string;
}

/**
 * Decide whether an incoming project snapshot is:
 * - an own update matching ONLY an exact pending own turn/revision/projection,
 * - an external version/current change (never apply; caller shows diff), or
 * - none (duplicate/unrelated turn streaming; never apply).
 * Terminal own turns are consumed immediately so history can never re-match.
 */
export function classifyIncomingProject(
  state: OwnWriteState,
  previous: IncomingProjectLike,
  incoming: IncomingProjectLike,
): OwnClassification {
  const previousMeta = projectVersionMeta(previous);
  const incomingMeta = projectVersionMeta(incoming);
  const diff = diffProjectVersions(previousMeta, incomingMeta);
  const prevRevisions = new Map(previous.revisions.map((revision) => [revision.id, revision]));
  const prevTurns = new Map((previous.turns ?? []).map((turn) => [turn.id, turn]));
  const incomingTurns = incoming.turns ?? [];
  const pendingTurnIds = new Set(Object.keys(state.turns));
  const newRevisions = incoming.revisions.filter((revision) => !prevRevisions.has(revision.id));
  const removedRevisions = previous.revisions.some((revision) => !incoming.revisions.some((item) => item.id === revision.id));
  const unknownNewTurn = incomingTurns.some((turn) => !prevTurns.has(turn.id) && !pendingTurnIds.has(turn.id));

  const ownedRevision = (revision: IncomingProjectLike["revisions"][number]): boolean => {
    const turnId = revision.turn_id;
    if (!turnId) return false;
    const pending = state.turns[turnId];
    if (!pending) return false;
    return (revision.parent ?? null) === (pending.expectedParent ?? null);
  };
  const currentChanged = incoming.current !== previous.current;
  const currentRevision = incoming.current
    ? incoming.revisions.find((revision) => revision.id === incoming.current)
    : undefined;
  const currentOwned = !currentChanged || (!!currentRevision
    && !prevRevisions.has(currentRevision.id)
    && ownedRevision(currentRevision));

  // 1) Exact synchronous own projection (activate / explicit own trial refresh).
  const matchedProjection = state.projections.find((projection) => {
    if (incoming.current !== projection.expectedRevisionId) return false;
    if ((previous.current ?? null) !== (projection.expectedParent ?? null)) return false;
    if (removedRevisions) return false;
    if (projection.expectedRevisionId !== null) {
      const expected = incoming.revisions.find((revision) => revision.id === projection.expectedRevisionId);
      if (!expected) return false;
      if (!prevRevisions.has(projection.expectedRevisionId)) {
        if (!newRevisions.some((revision) => revision.id === projection.expectedRevisionId)) return false;
        if ((expected.parent ?? null) !== (projection.expectedParent ?? null)) return false;
      }
    } else if (newRevisions.length > 0) {
      return false;
    }
    return newRevisions.every((revision) =>
      revision.id === projection.expectedRevisionId || ownedRevision(revision));
  });
  if (matchedProjection) {
    const consumed = pruneTerminalPendingTurns(state, incomingTurns);
    return {
      state: {
        ...consumed.state,
        projections: consumed.state.projections.filter((item) => item.token !== matchedProjection.token),
      },
      kind: "own",
      apply: true,
      diff,
      matchedTurnIds: consumed.removed,
      matchedProjection: matchedProjection.token,
      reason: "matched-own-projection",
    };
  }

  // 2) Version/current change: only clean pending-own revisions are applied.
  if (diff.changed) {
    const allNewOwned = newRevisions.every(ownedRevision);
    const ownVersionUpdate = !removedRevisions
      && newRevisions.length > 0
      && allNewOwned
      && currentOwned
      && !unknownNewTurn;
    if (ownVersionUpdate) {
      const consumed = pruneTerminalPendingTurns(state, incomingTurns);
      return {
        state: consumed.state,
        kind: "own",
        apply: true,
        diff,
        matchedTurnIds: consumed.removed,
        reason: "matched-own-turn-revision",
      };
    }
    const pruned = pruneTerminalPendingTurns(state, incomingTurns);
    return {
      state: pruned.state,
      kind: "external",
      apply: false,
      diff,
      matchedTurnIds: [],
      reason: "external-version-change",
    };
  }

  // 3) No version change: only progress/finish of exact pending own turns is applied.
  if (turnsSnapshot(previous.turns) !== turnsSnapshot(incoming.turns)) {
    const changedTurns = incomingTurns.filter((turn) => {
      const before = prevTurns.get(turn.id);
      return !before || turnSnapshot(before) !== turnSnapshot(turn);
    });
    const changedPending = changedTurns.filter((turn) => pendingTurnIds.has(turn.id));
    const changedOther = changedTurns.filter((turn) => !pendingTurnIds.has(turn.id));
    if (!unknownNewTurn && changedOther.length === 0 && changedPending.length > 0) {
      const consumed = pruneTerminalPendingTurns(state, incomingTurns);
      return {
        state: consumed.state,
        kind: "own",
        apply: true,
        diff,
        matchedTurnIds: consumed.removed,
        reason: "matched-own-turn-progress",
      };
    }
    const pruned = pruneTerminalPendingTurns(state, incomingTurns);
    return {
      state: pruned.state,
      kind: "none",
      apply: false,
      diff,
      matchedTurnIds: [],
      reason: unknownNewTurn ? "external-turn-ignored" : "unrelated-turn-update",
    };
  }

  return { state, kind: "none", apply: false, diff, matchedTurnIds: [], reason: "unchanged-or-duplicate" };
}

// ---------------------------------------------------------------------------
// Layout and keyboard helpers
// ---------------------------------------------------------------------------

export type ReviewLayoutMode = "wide" | "compact";

export function reviewLayoutMode(dockWidth: number): ReviewLayoutMode {
  return Number.isFinite(dockWidth) && dockWidth >= 640 ? "wide" : "compact";
}

export interface ReviewKeyContext {
  defaultPrevented?: boolean;
  ctrlKey?: boolean;
  metaKey?: boolean;
  altKey?: boolean;
  isComposing?: boolean;
  targetTag?: string;
  targetEditable?: boolean;
  dialogOpen?: boolean;
  menuOpen?: boolean;
  canPlay?: boolean;
  activeSide?: "a" | "b" | null;
}

export type ReviewKeyAction = "play_a" | "play_b" | "pause" | null;

export function reviewShortcutAction(key: string, context: ReviewKeyContext): ReviewKeyAction {
  if (context.defaultPrevented || context.ctrlKey || context.metaKey || context.altKey || context.isComposing) return null;
  if (context.dialogOpen || context.menuOpen) return null;
  if (context.targetEditable) return null;
  if (context.targetTag && ["INPUT", "TEXTAREA", "SELECT"].includes(context.targetTag.toUpperCase())) return null;
  const lower = key.toLowerCase();
  if (lower === "a" && context.canPlay) return "play_a";
  if (lower === "b" && context.canPlay) return "play_b";
  if ((key === " " || key === "Spacebar") && context.activeSide && context.canPlay) {
    // Never steal Space from native button/link/summary activation.
    const tag = (context.targetTag ?? "").toUpperCase();
    if (["BUTTON", "A", "SUMMARY"].includes(tag)) return null;
    return "pause";
  }
  return null;
}

/** Default trial budget suggestion derived from the server-reported range in the UI (not risk math). */
export function defaultTrialBudget(removed: SeamFrameRange | null | undefined): number {
  if (!removed || typeof removed.start_frame !== "number" || typeof removed.end_frame !== "number") return 100;
  const span = removed.end_frame - removed.start_frame;
  return Number.isFinite(span) && span > 0 ? Math.ceil(span) : 100;
}
