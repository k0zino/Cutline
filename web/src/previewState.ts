// Pure preview-status contract, state machine, polling policy and UI copy.
// This module must stay free of React/DOM/runtime imports so Node's native
// TypeScript test runner can import it directly.

export const PREVIEW_STATES = ["saved", "pending", "generating", "playable", "failed"] as const;
export type PreviewState = (typeof PREVIEW_STATES)[number];

export interface PreviewError {
  code: string;
  message: string;
}

export interface PreviewStatus {
  state: PreviewState;
  error?: PreviewError;
}

export const PREVIEW_POLL_INTERVAL_MS = 3000;

export function isPreviewState(value: unknown): value is PreviewState {
  return typeof value === "string" && (PREVIEW_STATES as readonly string[]).includes(value);
}

export function truncateCodePoints(text: string, limit: number): string {
  if (!Number.isFinite(limit) || limit <= 0) return "";
  const points = Array.from(text);
  if (points.length <= limit) return text;
  return `${points.slice(0, Math.max(0, limit - 1)).join("")}…`;
}

function looksLikeCredential(value: string): boolean {
  return value.length >= 4
    && /^[A-Za-z0-9._~+/=:%@-]+$/.test(value)
    && /[A-Za-z0-9]/.test(value);
}

function looksLikeBasicCredential(value: string): boolean {
  if (value.length < 8 || !/^[A-Za-z0-9+/]+={0,2}$/.test(value)) return false;
  return /[0-9+/=]/.test(value) || (/[a-z]/.test(value) && /[A-Z]/.test(value));
}

interface TextSpan {
  start: number;
  end: number;
  replacement: string;
}

const CJK_CHARACTER = /[\u3040-\u30ff\u3400-\u9fff\uf900-\ufaff]/;
const PATH_PREFIX_SOURCE = /(?:\/(?:Users|home|root|Volumes|private\/var|var\/folders)\/|[A-Za-z]:\\Users\\|~\/)/i.source;
const QUOTE_CLOSERS: Record<string, string> = {
  "\"": "\"", "'": "'", "`": "`", "“": "”", "‘": "’", "「": "」", "『": "』",
};
const PATH_HARD_STOPS = new Set([
  "\r", "\n", "\t", "\"", "'", "`", "<", ">", "，", "。", "；", "：", "！", "？", "、",
  ",", ";", "|", "?", "#", "）", "」", "』",
]);
const DIAGNOSTIC_PHRASES = [
  "请重试", "请检查", "请稍后", "请稍等", "请确认", "无法", "失败", "错误",
  "不存在", "不可用", "重试", "找不到", "未找到", "异常", "超时", "无效", "拒绝",
];
const MAX_JSON_DEPTH = 24;
const SENSITIVE_JSON_KEY = /^(?:access[_-]?token|refresh[_-]?token|id[_-]?token|auth[_-]?token|session[_-]?token|api[_-]?key|access[_-]?key|authorization|auth|key|token|secret|client[_-]?secret|secret[_-]?key|password|passwd|pwd|credentials?|private[_-]?key)$/i;
const BARE_AUTH_SCHEME = /^(?:basic|bearer|digest|hmac|hoba|negotiate|oauth2?|token|apikey|api-key|aws4-hmac-sha256|ntlm|sso)$/i;
const DANGEROUS_JSON_KEYS = new Set(["__proto__", "prototype", "constructor"]);

function applyTextSpans(text: string, spans: TextSpan[]): string {
  if (!spans.length) return text;
  let output = "";
  let cursor = 0;
  for (const span of spans) {
    if (span.start < cursor) continue;
    output += text.slice(cursor, span.start) + span.replacement;
    cursor = span.end;
  }
  return output + text.slice(cursor);
}

function diagnosticPhraseIndex(value: string): number {
  let earliest = -1;
  for (const phrase of DIAGNOSTIC_PHRASES) {
    const index = value.indexOf(phrase);
    if (index !== -1 && (earliest === -1 || index < earliest)) earliest = index;
  }
  return earliest;
}

function containsDiagnosticPhrase(value: string): boolean {
  return diagnosticPhraseIndex(value) !== -1;
}

function canContinuePathWord(word: string): boolean {
  if (!word) return false;
  return !containsDiagnosticPhrase(word);
}

function findQuotedPathEnd(text: string, start: number, closingQuote: string): number {
  let index = start;
  while (index < text.length) {
    const ch = text[index];
    if (ch === "\\") {
      let run = 1;
      while (text[index + run] === "\\") run += 1;
      index += run;
      if (run % 2 === 1) index += 1;
      continue;
    }
    if (ch === closingQuote) return index;
    index += 1;
  }
  return -1;
}

function redactAbsolutePaths(text: string): string {
  const regex = new RegExp(PATH_PREFIX_SOURCE, "gi");
  const spans: TextSpan[] = [];
  let match: RegExpExecArray | null;
  while ((match = regex.exec(text)) !== null) {
    const start = match.index;
    if (spans.length > 0 && start < spans[spans.length - 1].end) continue;
    const before = start > 0 ? text[start - 1] : "";
    const closingQuote = before ? QUOTE_CLOSERS[before] : undefined;
    if (before && !closingQuote && /[A-Za-z0-9._~-]/.test(before)) continue;
    if (closingQuote) {
      const closingIndex = findQuotedPathEnd(text, start, closingQuote);
      if (closingIndex !== -1) {
        spans.push({ start, end: closingIndex, replacement: "[本地路径]" });
        regex.lastIndex = closingIndex;
        continue;
      }
    }
    let pos = start;
    while (pos < text.length) {
      const ch = text[pos];
      if (PATH_HARD_STOPS.has(ch)) break;
      if (ch === " ") {
        let next = pos + 1;
        while (next < text.length && text[next] === " ") next += 1;
        if (next >= text.length || PATH_HARD_STOPS.has(text[next])) break;
        let wordEnd = next;
        while (wordEnd < text.length && text[wordEnd] !== " " && !PATH_HARD_STOPS.has(text[wordEnd])) {
          wordEnd += 1;
        }
        const word = text.slice(next, wordEnd);
        const phraseIndex = diagnosticPhraseIndex(word);
        if (phraseIndex !== -1) {
          if (phraseIndex > 0) pos = next + phraseIndex;
          break;
        }
        const endsWithExtension = /\.[A-Za-z0-9]{1,8}$/.test(text.slice(start, pos));
        if (endsWithExtension && !/[\\/.]/.test(word)) break;
        if (!canContinuePathWord(word)) break;
        pos = wordEnd;
        continue;
      }
      if (CJK_CHARACTER.test(ch)) {
        let runEnd = pos;
        while (runEnd < text.length && CJK_CHARACTER.test(text[runEnd])) runEnd += 1;
        const run = text.slice(pos, runEnd);
        const previous = pos > start ? text[pos - 1] : "";
        const endsWithExtension = /\.[A-Za-z0-9]{1,8}$/.test(text.slice(start, pos));
        if (previous !== "/" && previous !== "\\"
          && (endsWithExtension || containsDiagnosticPhrase(run))) break;
        pos = runEnd;
        continue;
      }
      pos += 1;
    }
    if (pos > start) {
      spans.push({ start, end: pos, replacement: "[本地路径]" });
      regex.lastIndex = pos;
    }
  }
  return applyTextSpans(text, spans);
}

function scanAuthorizationValueEnd(text: string, start: number): number {
  let index = start;
  let quote = "";
  while (index < text.length) {
    const ch = text[index];
    if (ch === "\r" || ch === "\n" || ch === "\t") break;
    if (CJK_CHARACTER.test(ch)) break;
    if (ch === "，" || ch === "。" || ch === "；" || ch === "：" || ch === "！" || ch === "？" || ch === "、") break;
    if (quote) {
      if (ch === "\\" && index + 1 < text.length) {
        index += 2;
        continue;
      }
      if (ch === quote) quote = "";
      index += 1;
      continue;
    }
    if (ch === "\"" || ch === "'" || ch === "`") {
      quote = ch;
      index += 1;
      continue;
    }
    if (ch === "}" || ch === "]" || ch === ")" || ch === "）") break;
    index += 1;
  }
  while (index > start && text[index - 1] === " ") index -= 1;
  return index;
}

function looksLikeAuthorizationHeader(value: string): boolean {
  const trimmed = value.trim();
  if (!trimmed || /[^\x20-\x7e]/.test(trimmed)) return false;
  return trimmed.toLowerCase() !== "denied access";
}

function redactAuthorizationHeaders(text: string): string {
  const regex = /\bauthorization\b/gi;
  const spans: TextSpan[] = [];
  let match: RegExpExecArray | null;
  while ((match = regex.exec(text)) !== null) {
    let pos = match.index + match[0].length;
    if (text[pos] === "\"" || text[pos] === "'") pos += 1;
    while (pos < text.length && text[pos] === " ") pos += 1;
    if (text[pos] !== ":" && text[pos] !== "=") continue;
    pos += 1;
    while (pos < text.length && text[pos] === " ") pos += 1;
    const contentStart = pos;
    const contentEnd = scanAuthorizationValueEnd(text, pos);
    if (contentEnd <= contentStart) continue;
    const rawValue = text.slice(contentStart, contentEnd);
    if (!looksLikeAuthorizationHeader(rawValue)) continue;
    const trimmedValue = rawValue.trim();
    let next = contentEnd;
    while (next < text.length && text[next] === " ") next += 1;
    if (BARE_AUTH_SCHEME.test(trimmedValue) && next < text.length && CJK_CHARACTER.test(text[next])) continue;
    if (spans.length > 0 && match.index < spans[spans.length - 1].end) continue;
    spans.push({ start: contentStart, end: contentEnd, replacement: "[已隐藏]" });
    regex.lastIndex = contentEnd;
  }
  return applyTextSpans(text, spans);
}

function redactBearerAndBasic(text: string): string {
  return text
    .replace(/\bBearer(?:\s+|%20|\+)+[A-Za-z0-9._~+/=:%-]+/gi, "Bearer [已隐藏]")
    .replace(
      /\bBasic(?:\s+|%20|\+)+([A-Za-z0-9+/]{8,}={0,2})(?![A-Za-z0-9+/=])/gi,
      (match, credential: string) => looksLikeBasicCredential(credential) ? "Basic [已隐藏]" : match,
    );
}

function redactSensitiveKeyValues(text: string): string {
  return text.replace(
    /\b((?:access|refresh|id|auth)[_-]?token|api[_-]?key|credentials?|auth|key|token|secret|password|passwd|pwd)\b(["']?\s*[:=]\s*["']?)(?!Bearer\b)([A-Za-z0-9._~+/=:%@-]{4,})(["']?)/gi,
    (match, name: string, separator: string, value: string, closing: string) =>
      looksLikeCredential(value) ? `${name}${separator}[已隐藏]${closing ?? ""}` : match,
  );
}

function redactTokenPrefixes(text: string): string {
  return text
    .replace(/(^|[^A-Za-z0-9_./-])((?:ghp|gho|ghu|ghs|ghr|npm)_[A-Za-z0-9]{6,})(?![A-Za-z0-9_-])(?!\.[A-Za-z0-9])/g, "$1[已隐藏]")
    .replace(/(^|[^A-Za-z0-9_./-])(github_pat_[A-Za-z0-9_]{6,})(?![A-Za-z0-9_-])(?!\.[A-Za-z0-9])/g, "$1[已隐藏]")
    .replace(/(^|[^A-Za-z0-9_./-])((?:sk|pk)_(?:live|test)_[A-Za-z0-9]{6,})(?![A-Za-z0-9_-])(?!\.[A-Za-z0-9])/gi, "$1[已隐藏]")
    .replace(/(^|[^A-Za-z0-9_./-])(sk-[A-Za-z0-9][A-Za-z0-9_-]{4,}[A-Za-z0-9])(?![A-Za-z0-9_-])(?!\.[A-Za-z0-9])/gi, "$1[已隐藏]")
    .replace(/(^|[^A-Za-z0-9_./-])(xox[baprs]-[A-Za-z0-9-]{6,})(?![A-Za-z0-9-])(?!\.[A-Za-z0-9])/gi, "$1[已隐藏]")
    .replace(/(^|[^A-Za-z0-9_./-])(glpat-[A-Za-z0-9_-]{6,})(?![A-Za-z0-9_-])(?!\.[A-Za-z0-9])/g, "$1[已隐藏]")
    .replace(/(^|[^A-Za-z0-9_./-])(AKIA[0-9A-Z]{16})(?![A-Za-z0-9_-])(?!\.[A-Za-z0-9])/g, "$1[已隐藏]");
}

function sanitizePlainText(raw: string): string {
  let text = raw.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim();
  if (!text) return "";
  text = redactAuthorizationHeaders(text);
  text = redactAbsolutePaths(text);
  text = redactBearerAndBasic(text);
  text = redactSensitiveKeyValues(text);
  text = redactTokenPrefixes(text);
  return text;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

function sanitizeJsonObject(value: Record<string, unknown>, depth: number): Record<string, unknown> {
  // Null-prototype output plus dropping prototype-sensitive keys keeps JSON
  // parsing/sanitizing safe even for hostile `__proto__` input.
  const result: Record<string, unknown> = Object.create(null) as Record<string, unknown>;
  for (const [key, item] of Object.entries(value)) {
    if (DANGEROUS_JSON_KEYS.has(key)) continue;
    if (SENSITIVE_JSON_KEY.test(key)) {
      // Any sensitive key is hidden regardless of value type (array/object/number/bool/null).
      result[key] = "[已隐藏]";
      continue;
    }
    result[key] = sanitizeJsonValue(item, depth + 1);
  }
  return result;
}

function sanitizeJsonValue(value: unknown, depth: number): unknown {
  if (depth > MAX_JSON_DEPTH) return "[嵌套过深]";
  if (Array.isArray(value)) return value.map((item) => sanitizeJsonValue(item, depth + 1));
  if (isPlainObject(value)) return sanitizeJsonObject(value, depth);
  if (typeof value === "string") return sanitizePlainText(value) || value;
  return value;
}

function sanitizeJsonDocument(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed || (trimmed[0] !== "{" && trimmed[0] !== "[")) return null;
  try {
    const parsed: unknown = JSON.parse(trimmed);
    if (!parsed || typeof parsed !== "object") return null;
    return JSON.stringify(sanitizeJsonValue(parsed, 0));
  } catch {
    return null;
  }
}

/**
 * Remove credential-looking ASCII values without eating nearby Chinese
 * diagnostics such as `token: 获取失败`, `password: 请重试` or
 * `Authorization: denied access`.
 */
export function sanitizePreviewMessage(raw: unknown, fallback = "预览生成失败"): string {
  try {
    if (typeof raw !== "string") return truncateCodePoints(fallback, 240);
    const normalized = raw.replace(/[\u0000-\u001f\u007f]+/g, " ").replace(/\s+/g, " ").trim();
    if (!normalized) return truncateCodePoints(fallback, 240);
    // JSON output longer than 240 code points may be truncated mid-structure and
    // is intended as display text only; callers must not rely on re-parsing it.
    const json = sanitizeJsonDocument(raw);
    if (json !== null) return truncateCodePoints(json, 240);
    const text = sanitizePlainText(normalized);
    return truncateCodePoints(text || fallback, 240);
  } catch {
    return truncateCodePoints(typeof fallback === "string" ? fallback : "预览生成失败", 240);
  }
}

function normalizePreviewError(raw: unknown): PreviewError {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) {
    return { code: "preview_failed", message: "预览生成失败" };
  }
  const record = raw as Record<string, unknown>;
  const rawCode = typeof record.code === "string" ? record.code.trim() : "";
  const code = /^[A-Za-z0-9_.-]{1,80}$/.test(rawCode) ? rawCode : "preview_failed";
  const fallback = code === "preview_missing" ? "预览文件不存在" : "预览生成失败";
  return { code, message: sanitizePreviewMessage(record.message, fallback) };
}

/** Strictly validate JSON from GET .../preview. Returns null for malformed input. */
export function parsePreviewStatus(raw: unknown): PreviewStatus | null {
  try {
    if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
    const record = raw as Record<string, unknown>;
    if (!isPreviewState(record.state)) return null;
    if (record.state === "failed") {
      return { state: "failed", error: normalizePreviewError(record.error) };
    }
    // Mirror Rust normalize_preview_status: only Failed carries an error.
    return { state: record.state };
  } catch {
    return null;
  }
}

/**
 * Never-throwing adapter for API responses. Unknown/missing states become a
 * retryable "invalid_status" failure instead of rendering a broken player.
 */
export function adaptPreviewStatus(raw: unknown): PreviewStatus {
  try {
    return parsePreviewStatus(raw) ?? {
      state: "failed",
      error: { code: "invalid_status", message: "无法识别服务器返回的预览状态，请重试。" },
    };
  } catch {
    return {
      state: "failed",
      error: { code: "invalid_status", message: "无法识别服务器返回的预览状态，请重试。" },
    };
  }
}

export interface PreviewEntry {
  key: string;
  status: PreviewStatus | null;
  loading: boolean;
  requestId: number;
  fetchError: string | null;
  videoError: string | null;
  reloadToken: number;
}

export interface PreviewStore {
  activeKey: string | null;
  entries: Record<string, PreviewEntry>;
}

export function createPreviewStore(): PreviewStore {
  return { activeKey: null, entries: {} };
}

function emptyEntry(key: string): PreviewEntry {
  return {
    key,
    status: null,
    loading: false,
    requestId: 0,
    fetchError: null,
    videoError: null,
    reloadToken: 0,
  };
}

export type PreviewAction =
  | { type: "select"; key: string | null }
  | { type: "request"; key: string; requestId: number }
  | { type: "resolve"; key: string; requestId: number; status: PreviewStatus }
  | { type: "reject"; key: string; requestId: number; message: string }
  | { type: "video_error"; key: string; token: number; message?: string };

/**
 * Every response is isolated by revision key and checked against the latest
 * request id for that key. A late v1 response can only ever update entry v1;
 * stale same-key responses are ignored entirely.
 */
export function previewReducer(state: PreviewStore, action: PreviewAction): PreviewStore {
  switch (action.type) {
    case "select":
      if (state.activeKey === action.key) return state;
      return { ...state, activeKey: action.key };

    case "request": {
      const previous = state.entries[action.key];
      if (previous && action.requestId <= previous.requestId) return state;
      const entry: PreviewEntry = previous
        ? { ...previous, loading: true, requestId: action.requestId, fetchError: null }
        : { ...emptyEntry(action.key), loading: true, requestId: action.requestId };
      return { ...state, entries: { ...state.entries, [action.key]: entry } };
    }

    case "resolve": {
      const previous = state.entries[action.key];
      if (!previous || previous.requestId !== action.requestId) return state;
      const status = adaptPreviewStatus(action.status);
      const hadVideoError = previous.videoError !== null;
      const recoveringPlayable = status.state === "playable" && (
        hadVideoError || (previous.status !== null && previous.status.state !== "playable")
      );
      const entry: PreviewEntry = {
        ...previous,
        status,
        loading: false,
        fetchError: null,
        videoError: null,
        reloadToken: recoveringPlayable ? previous.reloadToken + 1 : previous.reloadToken,
      };
      return { ...state, entries: { ...state.entries, [action.key]: entry } };
    }

    case "reject": {
      const previous = state.entries[action.key];
      if (!previous || previous.requestId !== action.requestId) return state;
      const entry: PreviewEntry = {
        ...previous,
        loading: false,
        fetchError: sanitizePreviewMessage(action.message, "无法读取预览状态"),
      };
      return { ...state, entries: { ...state.entries, [action.key]: entry } };
    }

    case "video_error": {
      const previous = state.entries[action.key];
      if (!previous || previous.reloadToken !== action.token
        || previous.status?.state !== "playable") return state;
      const entry: PreviewEntry = {
        ...previous,
        videoError: sanitizePreviewMessage(action.message, "预览视频加载失败"),
      };
      return { ...state, entries: { ...state.entries, [action.key]: entry } };
    }
  }
}

export function previewEntry(state: PreviewStore, key: string | null | undefined): PreviewEntry | undefined {
  const target = key === undefined ? state.activeKey : key;
  return target ? state.entries[target] : undefined;
}

export function previewPollInterval(
  status: PreviewStatus | null | undefined,
  entry?: Pick<PreviewEntry, "loading" | "fetchError"> | null,
): number | null {
  if (!status || (status.state !== "pending" && status.state !== "generating")) return null;
  if (entry && (entry.loading || entry.fetchError)) return null;
  return PREVIEW_POLL_INTERVAL_MS;
}

export function shouldPollPreview(status: PreviewStatus | null | undefined): boolean {
  return previewPollInterval(status) !== null;
}

export function shouldPollEntry(entry: PreviewEntry | null | undefined): boolean {
  return !!entry && previewPollInterval(entry.status, entry) !== null;
}

/** Only monitor media URLs get a cache-buster; exports and history thumbnails stay unchanged. */
export function previewMediaPath(path: string, reloadToken: number): string {
  if (!Number.isFinite(reloadToken) || reloadToken <= 0) return path;
  const token = Math.floor(reloadToken);
  return `${path}${path.includes("?") ? "&" : "?"}reload=${token}`;
}

export function playbackFailure(code: number | undefined, userAgent: string): string {
  if (code === 2) return "读取视频时连接中断，请检查本机服务和文件是否可用。";
  if ((code === 3 || code === 4) && /Linux.*AppleWebKit/.test(userAgent) && !/Chrome|Chromium|Android/.test(userAgent)) {
    return "请检查文件和 Linux 的 GStreamer 播放插件（good、bad、libav）。安装后重启 Cutline。";
  }
  return "请检查文件能否读取，以及播放器是否支持 H.264 视频和 AAC 音频。";
}

export type PreviewUiKind =
  | "loading"
  | "saved"
  | "pending"
  | "generating"
  | "playable"
  | "failed"
  | "video_error"
  | "load_error";

export type PreviewTone = "neutral" | "progress" | "success" | "error";

export interface PreviewUiState {
  kind: PreviewUiKind;
  label: string;
  title: string;
  description: string;
  tone: PreviewTone;
  showPlayer: boolean;
  canRetry: boolean;
  canRefresh: boolean;
  autoPoll: boolean;
  busy: boolean;
  actionLabel?: string;
  errorCode?: string;
  errorMessage?: string;
  fetchError?: string;
}

export function describePreviewEntry(entry: PreviewEntry | null | undefined): PreviewUiState {
  const busy = entry?.loading ?? false;
  const status = entry?.status ?? null;
  const fetchError = entry?.fetchError
    ? sanitizePreviewMessage(entry.fetchError, "状态刷新失败")
    : undefined;
  const videoError = entry?.videoError
    ? sanitizePreviewMessage(entry.videoError, "预览视频加载失败")
    : undefined;
  const base = { canRetry: false, canRefresh: false, autoPoll: false, busy, fetchError };

  if (!status && !fetchError) {
    return {
      ...base,
      kind: "loading",
      label: "加载中",
      title: "正在读取预览状态",
      description: "正在检查这一版是否有可播放的预览…",
      tone: "neutral",
      showPlayer: false,
      busy: true,
    };
  }

  if (!status) {
    return {
      ...base,
      kind: "load_error",
      label: "读取失败",
      title: "无法读取预览状态",
      description: "请确认本地服务正常后重试；这不会影响已保存的版本。",
      tone: "error",
      showPlayer: false,
      canRetry: true,
      actionLabel: "重试读取",
    };
  }

  switch (status.state) {
    case "saved":
      return {
        ...base,
        kind: "saved",
        label: "待生成",
        title: "已保存，尚未生成预览",
        description: "这一版已保存，但还没有可播放的预览视频。可以继续查看时间线和台词，或稍后检查状态；预览生成完成后会在这里显示。",
        tone: "neutral",
        showPlayer: false,
        canRefresh: !fetchError,
        canRetry: !!fetchError,
        actionLabel: fetchError ? "重试刷新" : "检查预览状态",
      };

    case "pending":
      return {
        ...base,
        kind: "pending",
        label: "待生成",
        title: "预览等待生成",
        description: "预览任务已排队，正在等待开始；生成完成后会自动显示，也可以手动刷新状态。",
        tone: "progress",
        showPlayer: false,
        canRefresh: !fetchError,
        canRetry: !!fetchError,
        autoPoll: !busy && !fetchError,
        actionLabel: fetchError ? "重试刷新" : "立即刷新状态",
      };

    case "generating":
      return {
        ...base,
        kind: "generating",
        label: "生成中",
        title: "正在生成预览",
        description: "正在渲染这一版的预览视频，请稍候；完成后会自动更新，也可以手动刷新状态。",
        tone: "progress",
        showPlayer: false,
        canRefresh: !fetchError,
        canRetry: !!fetchError,
        autoPoll: !busy && !fetchError,
        actionLabel: fetchError ? "重试刷新" : "立即刷新状态",
      };

    case "playable": {
      if (videoError) {
        return {
          ...base,
          kind: "video_error",
          label: "播放失败",
          title: "预览视频无法加载",
          description: "预览已生成，播放器未能加载视频。重新检查状态会再次尝试播放。",
          tone: "error",
          showPlayer: false,
          canRetry: true,
          errorCode: "video_load_failed",
          errorMessage: videoError,
          actionLabel: "重新检查状态",
        };
      }
      return {
        ...base,
        kind: "playable",
        label: "可播放",
        title: "预览可播放",
        description: "预览已就绪。",
        tone: "success",
        showPlayer: true,
        canRetry: !!fetchError,
        actionLabel: fetchError ? "重试刷新" : undefined,
      };
    }

    case "failed": {
      const errorCode = status.error?.code ?? "preview_failed";
      const errorMessage = sanitizePreviewMessage(status.error?.message, "预览生成失败");
      if (errorCode === "preview_missing") {
        return {
          ...base,
          kind: "failed",
          label: "文件缺失",
          title: "预览文件缺失",
          description: "预览视频文件缺失，可重试：重试只会重新检查当前预览状态，不会自动创建生成任务；若文件仍未恢复，可在对话中重新生成这一版。",
          tone: "error",
          showPlayer: false,
          canRetry: true,
          errorCode,
          errorMessage,
          actionLabel: "重新检查状态",
        };
      }
      if (errorCode === "invalid_status") {
        return {
          ...base,
          kind: "failed",
          label: "状态异常",
          title: "无法识别预览状态",
          description: "服务器返回了无法识别的预览状态，已停止显示播放器；可重试读取。",
          tone: "error",
          showPlayer: false,
          canRetry: true,
          errorCode,
          errorMessage,
          actionLabel: "重试读取",
        };
      }
      return {
        ...base,
        kind: "failed",
        label: "生成失败",
        title: "预览生成失败",
        description: "预览生成失败，可重试：重试只会重新读取当前预览状态，不会自动创建生成任务；若仍失败，可回到对话继续调整后重新生成这一版。",
        tone: "error",
        showPlayer: false,
        canRetry: true,
        errorCode,
        errorMessage,
        actionLabel: "重试检查状态",
      };
    }
  }
}

export function previewView(store: PreviewStore, key: string | null | undefined): PreviewUiState {
  return describePreviewEntry(previewEntry(store, key));
}
