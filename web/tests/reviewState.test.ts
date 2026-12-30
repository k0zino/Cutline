import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";
import {
  auditionAvailability,
  auditionEntryKey,
  auditionPlayedFor,
  auditionReducer,
  auditionWindowNote,
  beginRequest,
  buildTrialRequest,
  captionDraftAfterProject,
  captionDraftKey,
  captionDraftStatus,
  canApplyCurrentProjectRequest,
  canApplyFallbackResponse,
  canApplyRefreshResponse,
  captionDraftsStorageKey,
  classifyIncomingProject,
  clearOwnProjection,
  createAuditionStore,
  createOperationState,
  createOwnWriteState,
  createPreviewRetryStore,
  createRequestGate,
  createReviewReportState,
  defaultOpeningFrames,
  defaultTrialBudget,
  deriveReviewStatus,
  describeApiFailure,
  diffExternalPending,
  diffProjectVersions,
  externalChangeNotice,
  feedbackStorageKey,
  feedbackValidity,
  finishRequest,
  finishPreviewRetry,
  fixedRevisionValue,
  formatMs,
  formatRange,
  invalidateRequests,
  isFreshProjectSnapshot,
  lockRangeSummary,
  makeRefreshPreserve,
  isActiveRequest,
  mergePriorJudgment,
  nextAuditionToken,
  operationFinish,
  operationStart,
  parseApiFailure,
  parseAuditionManifest,
  parseCaptionDrafts,
  parseProtectionFile,
  parseReviewReport,
  parseStoredFeedback,
  previewRetryEntryKey,
  previewRetryFor,
  previewRetryPath,
  priorReviewPayload,
  projectVersionMeta,
  projectVersionSignature,
  projectVersionsCover,
  protectionForRevision,
  protectionsPath,
  pruneOwnWriteState,
  registerOwnProjection,
  registerOwnTurn,
  reviewAuditionPath,
  reviewReportReducer,
  reviewSeamPath,
  reviewSeamsPath,
  reviewSeamsQueryPath,
  reviewShortcutAction,
  reviewTrialPath,
  reviewLayoutMode,
  riskLabel,
  safeDisplayMessage,
  seamKindLabel,
  seamSubIdLabel,
  selectedSeam,
  serializeCaptionDrafts,
  serializeFeedback,
  shouldKeepTargetOnRefresh,
  stableRequestId,
  startPreviewRetry,
  trialEntryFrom,
  trialIntentKey,
  trialReducer,
  trialRequestId,
  trialErrorHint,
  trialSubmitBlockReason,
  unlockObjectForLock,
  validateTimelineRange,
  validateTrialInput,
  type IncomingProjectLike,
  type MissingItem,
  type RevisionSeamReview,
  type SafeCorrectionOutcome,
  type StoredFeedback,
} from "../src/reviewState.ts";

const projectId = "00000000-0000-4000-8000-000000000001";
const v1 = "00000000-0000-4000-8000-0000000000a1";
const v2 = "00000000-0000-4000-8000-0000000000b2";

function baseReport(overrides: Partial<RevisionSeamReview> = {}): RevisionSeamReview {
  return {
    schema_version: "cutline.review_seams.v1",
    project_id: projectId,
    revision_id: v2,
    revision_number: 2,
    content_fingerprint: "a".repeat(64),
    automatic_detection: {
      summary: {
        total_seams: 1,
        high_risk: 1,
        requires_listening: true,
        confirmed_by_human: false,
        headline: "发现 1 个高风险接缝；未试听/未确认，需人工复核",
      },
      seams: [{
        seam_id: "sr-rev1-0",
        kind: "remove_words",
        timeline_frame: 80,
        risk_level: "high",
        score: 125,
        risk_factors: [{ code: "missing_word_boundary", severity: "high", message: "缺少词边界" }],
        missing_items: [{ code: "audio_unavailable", detail: "未提供音频分析" }],
        feasible_fixes: [{ code: "provide_audio_analysis", description: "补充音频分析", requires_human: false }],
        evidence: {
          removed_source_range: { start_frame: 80, end_frame: 100 },
          recoverable_source_range: { start_frame: 80, end_frame: 100 },
          adjacent_clips_flush: true,
          protection: { seam_locked: false, seam_protected: false },
        },
        protected_or_locked: { locked: false, protected: false, preserved_as_is: false, auto_modification_allowed: true },
      }],
      top_risks: [{ rank: 1, seam_id: "sr-rev1-0", kind: "remove_words", timeline_frame: 80, risk_level: "high", score: 125 }],
      ordered_seam_ids: ["sr-rev1-0"],
    },
    missing_inputs: [{ code: "audio_unavailable", seam_id: null, detail: "未提供音频输入" }],
    automatic_fixes: [{ seam_id: "sr-rev1-0", fixes: [{ code: "provide_audio_analysis", description: "补充音频分析" }] }],
    manual_judgment: {
      revision_id: v2,
      status: "unconfirmed",
      confirmed_by_human: false,
      human_verified: false,
      listened: false,
      declared_confirmed_by_human: false,
      declared_human_verified: false,
      real_vote_count: 0,
      has_real_votes: false,
      stale: false,
      note: "未试听；未确认；没有真实投票记录",
      approval_separate_from_risk: true,
      auto_approved: false,
      content_fingerprint: "a".repeat(64),
      fingerprint_status: "no_prior_review",
      fingerprint_bound: false,
    },
    evidence_gaps: [],
    pagination: {
      offset: 0,
      limit: 3,
      total_seams: 1,
      returned: 1,
      next_offset: null,
      sort_order: "risk_desc_score_desc_timeline_asc_seam_id_asc",
      selected_seam_id: null,
    },
    text_evidence: "Cutline seam review revision=2",
    ...overrides,
  };
}

function feedback(overrides: Partial<StoredFeedback> = {}): StoredFeedback {
  return {
    project_id: projectId,
    revision_id: v2,
    reviewed_revision: v2,
    content_fingerprint: "a".repeat(64),
    confirmed_by_human: true,
    human_verified: true,
    listened: true,
    real_vote_count: 0,
    ...overrides,
  };
}

test("API failure parser handles C05/C03 envelopes, legacy errors, network and redaction", () => {
  const review = parseApiFailure(409, JSON.stringify({
    ok: false,
    error: {
      code: "locked_region",
      path: "$",
      message: "目标位于锁定或人工保护区域",
      context: { protection_code: "locked_region", reason: "locked_range_inserted", retryable: false, lock_id: "lock-1" },
      retryable: false,
    },
  }));
  assert.equal(review.code, "locked_region");
  assert.equal(review.retryable, false);
  assert.equal(review.protectionCode, "locked_region");
  assert.equal(review.reason, "locked_range_inserted");
  assert.equal(review.lockId, "lock-1");
  assert.equal(describeApiFailure(review).title, "目标位于锁定或保护区域");

  const noAudio = parseApiFailure(422, JSON.stringify({
    ok: false,
    error: { code: "audition_no_audio", path: "$", message: "目标版本没有可用音轨", context: { reason: "audition_no_audio" }, retryable: false },
  }));
  assert.equal(noAudio.code, "audition_no_audio");
  assert.match(describeApiFailure(noAudio).hint ?? "", /文本证据/);

  const restorable = parseApiFailure(400, JSON.stringify({
    ok: false,
    error: {
      code: "trial_not_restorable",
      path: "$.seam_id",
      message: "目标接缝无法按批准范围恢复",
      context: { reason: "adjacent_clips_not_flush", retryable: false },
      retryable: false,
    },
  }));
  assert.equal(restorable.reason, "adjacent_clips_not_flush");
  assert.match(describeApiFailure(restorable).hint ?? "", /移开障碍/);

  const legacy = parseApiFailure(409, JSON.stringify({ error: "保护区域拒绝：locked_source_range_removed" }));
  assert.equal(legacy.code, "conflict");
  assert.equal(legacy.message, "保护区域拒绝：locked_source_range_removed");
  assert.equal(legacy.retryable, false);

  const corrupt = parseApiFailure(409, JSON.stringify({
    ok: false,
    error: {
      code: "corrupt_protection",
      path: "protections.json",
      message: "保护记录损坏",
      context: { repairable: true, repair_action: "post_protections_repair", reason: "main_and_backup_corrupt" },
      retryable: false,
    },
  }));
  assert.equal(corrupt.repairable, true);
  assert.equal(corrupt.repairAction, "post_protections_repair");
  assert.match(describeApiFailure(corrupt).hint ?? "", /修复|人工处理/);

  const network = parseApiFailure(0, "");
  assert.equal(network.code, "network");
  assert.equal(network.retryable, true);

  const leak = parseApiFailure(500, JSON.stringify({
    ok: false,
    error: {
      code: "storage",
      path: "$",
      message: "读取 /home/alice/private/project 失败 Authorization: Bearer abcdef123456 token=supersecret",
      context: {},
      retryable: false,
    },
  }));
  assert.doesNotMatch(leak.message, /alice|abcdef123456|supersecret/);
  assert.match(safeDisplayMessage("密钥 sk-1234567890abcdef 已隐藏", "x"), /已隐藏/);
});

test("fixed revision path builders reject current/latest and keep explicit UUIDs/seam ids", () => {
  assert.equal(fixedRevisionValue(v2), v2);
  for (const bad of ["current", "latest", "CURRENT", "null", "none", "empty", " v2", "", null, undefined]) {
    assert.equal(fixedRevisionValue(bad as never), null);
  }
  assert.equal(
    reviewSeamsPath(projectId, v2, { limit: 3, offset: 0 }),
    `/api/projects/${projectId}/review/revisions/${v2}/seams?limit=3&offset=0`,
  );
  assert.equal(reviewSeamPath(projectId, v2, "sr-1-tail"), `/api/projects/${projectId}/review/revisions/${v2}/seams/sr-1-tail`);
  assert.equal(reviewSeamsQueryPath(projectId, v2), `/api/projects/${projectId}/review/revisions/${v2}/seams/query`);
  assert.equal(reviewAuditionPath(projectId, v2, "sr-1", 3000), `/api/projects/${projectId}/review/revisions/${v2}/seams/sr-1/audition?context_ms=3000`);
  assert.equal(reviewTrialPath(projectId, v2, "sr-1"), `/api/projects/${projectId}/review/revisions/${v2}/seams/sr-1/trial`);
  assert.equal(previewRetryPath(projectId, v2), `/api/projects/${projectId}/versions/${v2}/preview/retry`);
  assert.equal(protectionsPath(projectId), `/api/projects/${projectId}/protections`);
  assert.throws(() => reviewSeamsPath(projectId, "current"));
  assert.throws(() => previewRetryPath(projectId, "latest"));
  assert.match(reviewSeamPath(projectId, v2, "sr/with space"), /sr%2Fwith%20space/);
});

test("report parser validates project/revision identity and merges prior judgment only when bound", () => {
  const raw = baseReport();
  const ok = parseReviewReport(raw, projectId, v2);
  assert.ok(ok.report);
  assert.equal(ok.report?.automatic_detection.seams.length, 1);
  assert.equal(ok.report?.content_fingerprint, "a".repeat(64));

  const wrongProject = parseReviewReport(raw, "other", v2);
  assert.equal(wrongProject.report, undefined);
  assert.equal(wrongProject.failure?.code, "stale_response");

  const wrongRevision = parseReviewReport(raw, projectId, v1);
  assert.equal(wrongRevision.failure?.code, "stale_response");

  const malformed = parseReviewReport({ project_id: projectId, revision_id: v2 }, projectId, v2);
  assert.equal(malformed.failure?.code, "invalid_response");

  const badSeam = parseReviewReport({
    ...raw,
    automatic_detection: { ...raw.automatic_detection, seams: [{ nope: true }] },
  }, projectId, v2);
  assert.equal(badSeam.failure?.code, "invalid_response");

  const merged = mergePriorJudgment(raw, {
    ...raw,
    manual_judgment: { ...raw.manual_judgment, fingerprint_status: "matched", confirmed_by_human: true, listened: true },
  });
  assert.equal(merged.manual_judgment.confirmed_by_human, true);
  const notMerged = mergePriorJudgment(raw, { ...raw, revision_id: v1 });
  assert.equal(notMerged.manual_judgment.confirmed_by_human, false);
});

test("multi residual sub-seams keep exact returned IDs and labels", () => {
  assert.equal(seamSubIdLabel("sr-uuid-0"), "基础接缝");
  assert.equal(seamSubIdLabel("sr-uuid-0-tail"), "残余子缝（尾段）");
  assert.equal(seamSubIdLabel("sr-uuid-0-tail-2"), "残余子缝（尾段）");
  assert.equal(seamSubIdLabel("sr-uuid-0-mid-5"), "残余子缝（中段）");
  assert.equal(seamSubIdLabel("sr-uuid-0-mid-15-2"), "残余子缝（中段）");
  assert.equal(seamKindLabel("remove_words"), "删词");
  assert.equal(seamKindLabel("pause_trim"), "停顿剪短");
  assert.equal(riskLabel("high"), "高风险");
  assert.equal(formatRange({ start_frame: 80, end_frame: 100 }), "[80, 100) · 20 帧");
  assert.equal(formatMs(3200), "0:03.20");
  assert.equal(formatMs(null), "—");
});

test("report reducer drops late responses/errors and never flashes old revision reports", () => {
  let state = createReviewReportState();
  state = reviewReportReducer(state, { type: "target", projectId, revisionId: v2 });
  assert.equal(state.revisionId, v2);
  const seqV2 = state.requestSeq + 1;
  state = reviewReportReducer(state, {
    type: "request", seq: seqV2, projectId, revisionId: v2, query: { kind: "list", offset: 0, limit: 3 },
  });
  assert.equal(state.loading, true);
  assert.equal(state.report, null);

  // Switch to v1 and issue a request; the old v2 response must be dropped.
  state = reviewReportReducer(state, { type: "target", projectId, revisionId: v1 });
  assert.equal(state.report, null);
  const seqV1 = state.requestSeq + 1;
  state = reviewReportReducer(state, {
    type: "request", seq: seqV1, projectId, revisionId: v1, query: { kind: "list", offset: 0, limit: 3 },
  });
  const lateV2 = reviewReportReducer(state, {
    type: "resolve", seq: seqV2, projectId, revisionId: v2, report: baseReport(),
  });
  assert.equal(lateV2, state);

  // Switch v1 -> v2 -> v1 rapidly; only the latest v1 request resolves.
  state = reviewReportReducer(state, { type: "target", projectId, revisionId: v2 });
  state = reviewReportReducer(state, { type: "target", projectId, revisionId: v1 });
  const seqV1b = state.requestSeq + 1;
  state = reviewReportReducer(state, {
    type: "request", seq: seqV1b, projectId, revisionId: v1, query: { kind: "list", offset: 0, limit: 3 },
  });
  const staleError = reviewReportReducer(state, {
    type: "reject", seq: seqV1 - 1, projectId, revisionId: v1,
    failure: { code: "stale", message: "old", retryable: false },
  });
  assert.equal(staleError, state);
  const v1Report = baseReport({ revision_id: v1, revision_number: 1 });
  state = reviewReportReducer(state, {
    type: "resolve", seq: seqV1b, projectId, revisionId: v1, report: v1Report,
  });
  assert.equal(state.loading, false);
  assert.equal(state.report?.revision_id, v1);
  assert.equal(state.selectedSeamId, "sr-rev1-0");
  assert.equal(selectedSeam(state.report, state.selectedSeamId)?.seam_id, "sr-rev1-0");

  // Request for another revision is ignored even with higher seq.
  const foreign = reviewReportReducer(state, {
    type: "request", seq: state.requestSeq + 1, projectId, revisionId: v2, query: { kind: "list", offset: 0, limit: 3 },
  });
  assert.equal(foreign, state);

  // By-ID query then selecting only known seam IDs.
  const seqById = state.requestSeq + 1;
  state = reviewReportReducer(state, {
    type: "request", seq: seqById, projectId, revisionId: v1,
    query: { kind: "seam", seamId: "sr-rev1-0-tail" },
  });
  assert.equal(state.selectedSeamId, "sr-rev1-0-tail");
  const tailSeam = { ...v1Report.automatic_detection.seams[0], seam_id: "sr-rev1-0-tail", timeline_frame: 90 };
  const baseSeam = { ...v1Report.automatic_detection.seams[0], seam_id: "sr-rev1-0", timeline_frame: 80 };
  state = reviewReportReducer(state, {
    type: "resolve", seq: seqById, projectId, revisionId: v1,
    report: {
      ...v1Report,
      automatic_detection: {
        ...v1Report.automatic_detection,
        seams: [tailSeam, baseSeam],
        ordered_seam_ids: ["sr-rev1-0-tail", "sr-rev1-0"],
      },
    },
  });
  assert.equal(state.selectedSeamId, "sr-rev1-0-tail");
  state = reviewReportReducer(state, { type: "selectSeam", seamId: "unknown-id" });
  assert.equal(state.selectedSeamId, "sr-rev1-0-tail");
  state = reviewReportReducer(state, { type: "selectSeam", seamId: "sr-rev1-0" });
  assert.equal(state.selectedSeamId, "sr-rev1-0");
});

test("audition store ignores stale manifests, disables missing audio and separates played from approval", () => {
  const key = auditionEntryKey(projectId, v2, "sr-1");
  let store = createAuditionStore();
  store = auditionReducer(store, { type: "select", key });
  const token = nextAuditionToken(store);
  store = auditionReducer(store, { type: "request", key, token });
  assert.equal(auditionAvailability(store.entries[key]).canPlay, false);
  assert.match(auditionAvailability(store.entries[key]).reason ?? "", /正在读取/);

  const manifest = parseAuditionManifest({
    schema_version: "cutline.seam_audition.v1",
    project_id: projectId,
    seam_id: "sr-1",
    input_fingerprint: "f".repeat(64),
    child_revision_id: v2,
    parent_revision_id: v1,
    a: { side: "a", revision_number: 1, audio_url: "/api/a.m4a", size_bytes: 100, codec: "aac", sample_rate: 48000, channels: 2, window_start_ms: 0, window_end_ms: 6000, window_duration_ms: 6000, duration_ms: 6000, truncated_start: false, truncated_end: false },
    b: { side: "b", revision_number: 2, audio_url: "/api/b.m4a", size_bytes: 100, codec: "aac", sample_rate: 48000, channels: 2, window_start_ms: 100, window_end_ms: 3000, window_duration_ms: 2900, duration_ms: 2900, truncated_start: false, truncated_end: true },
    approval: { confirmed_by_human: false, listened: false, auto_marked: false },
  }, projectId, v2, "sr-1").manifest;
  assert.ok(manifest);
  // Stale token is dropped.
  store = auditionReducer(store, { type: "resolve", key, token: token - 1, manifest: manifest! });
  assert.equal(store.entries[key].status, "loading");
  store = auditionReducer(store, { type: "resolve", key, token, manifest: manifest! });
  assert.equal(store.entries[key].status, "ready");
  const availability = auditionAvailability(store.entries[key]);
  assert.equal(availability.canPlay, true);
  assert.equal(availability.reason, null);
  assert.match(auditionWindowNote(manifest!.b), /2\.90 秒/);
  assert.match(auditionWindowNote(manifest!.b), /尾部不足/);
  assert.match(auditionWindowNote(manifest!.a), /6\.00 秒/);

  // Simulate playback reporting; this only records played, never approval.
  store = auditionReducer(store, { type: "side", key, side: "a" });
  assert.equal(store.activeSide, "a");
  assert.equal(store.playing, true);
  store = auditionReducer(store, { type: "played", key, side: "a", fingerprint: manifest!.input_fingerprint });
  assert.equal(auditionPlayedFor(store, key, "a"), true);
  assert.equal(auditionPlayedFor(store, key, "b"), false);

  // A manifest with a new fingerprint invalidates played markers.
  store = auditionReducer(store, {
    type: "resolve", key, token,
    manifest: { ...manifest!, input_fingerprint: "e".repeat(64) },
  });
  assert.equal(auditionPlayedFor(store, key, "a"), false);
  assert.equal(store.activeSide, null);

  // Missing audio errors expose explanations and keep playback disabled.
  const noAudio = createAuditionStore();
  const noAudioEntry = {
    key, token: 1, status: "error" as const, manifest: null,
    failure: { code: "audition_no_audio", message: "目标版本没有可用音轨", retryable: false, reason: "audition_no_audio" },
    playerError: null,
  };
  const noAudioStore = auditionReducer(noAudio, { type: "request", key, token: 1 });
  assert.equal(auditionAvailability(noAudioStore.entries[key]).canPlay, false);
  const availabilityNoAudio = auditionAvailability({ ...noAudioEntry });
  assert.equal(availabilityNoAudio.canPlay, false);
  assert.match(availabilityNoAudio.reason ?? "", /文本证据/);
  const mediaMissing = auditionAvailability({
    ...noAudioEntry,
    failure: { code: "audition_media_missing", message: "缺少媒体", retryable: false },
  });
  assert.equal(mediaMissing.canPlay, false);
  assert.match(mediaMissing.reason ?? "", /重试预览/);

  // A manifest for another revision or seam is rejected by the parser.
  const wrong = parseAuditionManifest({
    ...manifest!, child_revision_id: v1,
  }, projectId, v2, "sr-1");
  assert.equal(wrong.manifest, undefined);
  assert.equal(wrong.failure?.code, "stale_response");
});

test("review status distinguishes audible/played/confirmed/stale and never promotes auto risk", () => {
  const report = baseReport();
  const initial = deriveReviewStatus(report, null, { canPlay: true, playedSides: [] });
  assert.equal(initial.audible, true);
  assert.equal(initial.played, false);
  assert.equal(initial.confirmed, false);
  assert.equal(initial.stale, false);

  const played = deriveReviewStatus(report, null, { canPlay: true, playedSides: ["a", "b"] });
  assert.equal(played.played, true);
  assert.equal(played.confirmed, false);
  assert.equal(played.listened, false);
  assert.match(played.notes.join(" "), /不等于人工认可/);

  const confirmedReport = baseReport({
    manual_judgment: {
      ...report.manual_judgment,
      fingerprint_status: "matched",
      fingerprint_bound: true,
      listened: true,
      confirmed_by_human: true,
      human_verified: true,
      status: "confirmed_by_human",
    },
  });
  const confirmed = deriveReviewStatus(confirmedReport, feedback(), { canPlay: true, playedSides: ["a"] });
  assert.equal(confirmed.confirmed, true);
  assert.equal(confirmed.stale, false);

  const staleFingerprint = deriveReviewStatus(
    confirmedReport,
    feedback({ content_fingerprint: "b".repeat(64) }),
    { canPlay: true, playedSides: ["a"] },
  );
  assert.equal(staleFingerprint.stale, true);
  assert.equal(staleFingerprint.confirmed, false);

  const staleByServer = deriveReviewStatus(baseReport({
    manual_judgment: { ...report.manual_judgment, fingerprint_status: "fingerprint_mismatch", stale: true, confirmed_by_human: false },
  }), null, { canPlay: false, playedSides: [] });
  assert.equal(staleByServer.stale, true);
  assert.equal(staleByServer.confirmed, false);
  assert.equal(staleByServer.audible, false);

  const auto = deriveReviewStatus(baseReport({
    manual_judgment: { ...report.manual_judgment, fingerprint_status: "matched", confirmed_by_human: true, auto_approved: true },
  }), null, { canPlay: true, playedSides: [] });
  assert.equal(auto.confirmed, false);
  assert.equal(auto.autoApproved, true);

  assert.equal(feedbackValidity(feedback(), report), "matched");
  assert.equal(feedbackValidity(feedback({ content_fingerprint: "c".repeat(64) }), report), "stale_fingerprint");
  assert.equal(feedbackValidity(feedback({ reviewed_revision: v1 }), report), "stale_revision");
  assert.equal(feedbackValidity(feedback({ revision_id: v1 }), report), "stale_revision");
  assert.equal(feedbackValidity(null, report), "none");
});

test("feedback persistence round-trips content_fingerprint and rejects malformed storage", () => {
  const stored = feedback({ real_vote_count: 0, reviewer: "tester", notes: "已人工复核" });
  const raw = serializeFeedback(stored);
  const parsed = parseStoredFeedback(raw);
  assert.deepEqual(parsed, stored);
  assert.equal(parseStoredFeedback("not json"), null);
  assert.equal(parseStoredFeedback(JSON.stringify({ project_id: projectId })), null);
  assert.equal(parseStoredFeedback(null), null);
  assert.match(feedbackStorageKey(projectId, v2), /cutline-review-feedback-/);

  const payload = priorReviewPayload(stored);
  assert.equal(payload.prior_review_fingerprint, "a".repeat(64));
  assert.equal(payload.prior_review.reviewed_revision, v2);
  assert.equal(payload.prior_review.confirmed_by_human, true);
  assert.equal(payload.prior_review.listened, true);
  assert.equal(payload.prior_review.real_vote_count, 0);
});

test("safe correction trial request is fixed, scoped, deterministic and one-shot", () => {
  const input = {
    projectId,
    revisionId: v2,
    seamId: "sr-rev1-0-tail",
    candidateId: "restore-1",
    maxChangedFrames: 100,
  };
  const id1 = trialRequestId(input);
  const id2 = trialRequestId({ ...input });
  assert.equal(id1, id2);
  assert.notEqual(id1, trialRequestId({ ...input, seamId: "sr-rev1-0" }));
  assert.ok(id1.length <= 256);
  assert.match(id1, /^[A-Za-z0-9._-]+$/);
  const generic1 = stableRequestId("c07-lock", ["a", "b"]);
  assert.equal(generic1, stableRequestId("c07-lock", ["a", "b"]));
  assert.notEqual(generic1, stableRequestId("c07-lock", ["a", "c"]));

  const valid = validateTrialInput({
    ...input, approved: true, allowedCandidateIds: ["restore-1"],
  });
  assert.equal(valid.ok, true);
  assert.equal(validateTrialInput({ ...input, approved: false, allowedCandidateIds: ["restore-1"] }).ok, false);
  assert.equal(validateTrialInput({ ...input, approved: true, allowedCandidateIds: ["other"] }).ok, false);
  assert.equal(validateTrialInput({ ...input, maxChangedFrames: 0, approved: true, allowedCandidateIds: ["restore-1"] }).ok, false);
  assert.equal(validateTrialInput({ ...input, candidateId: "", approved: true, allowedCandidateIds: [""] }).ok, false);

  const body = buildTrialRequest({
    ...input, approved: true, allowedCandidateIds: ["restore-1"],
  }, id1);
  assert.deepEqual(body, {
    project_id: projectId,
    expected_revision: v2,
    seam_id: "sr-rev1-0-tail",
    request_id: id1,
    candidate: { candidate_id: "restore-1", kind: "restore_removed_range" },
    scope: {
      approved: true,
      allowed_candidate_ids: ["restore-1"],
      max_attempts: 1,
      max_changed_frames: 100,
    },
  });

  // Double-click gate: second start while pending is blocked with the same request id.
  const key = trialIntentKey(input);
  let ops = createOperationState();
  const first = operationStart(ops, key, "trial", (seq) => `req-${seq}`, id1);
  assert.equal(first.allowed, true);
  assert.equal(first.requestId, id1);
  ops = first.state;
  const second = operationStart(ops, key, "trial", (seq) => `req-${seq}`, id1);
  assert.equal(second.allowed, false);
  assert.equal(second.requestId, id1);

  // Deterministic trial id stays the same after a retryable failure.
  ops = operationFinish(ops, key, { status: "error", retryable: true, code: "network" });
  const retry = operationStart(ops, key, "trial", (seq) => `req-${seq}`, id1);
  assert.equal(retry.allowed, true);
  assert.equal(retry.requestId, id1);

  // Non-trial lock-style unique ids generate a new id after success, reuse on retryable failure.
  let lockOps = createOperationState();
  const lock1 = operationStart(lockOps, "lock", "lock", (seq) => `lock-${seq}`);
  assert.equal(lock1.requestId, "lock-1");
  lockOps = operationFinish(lock1.state, "lock", { status: "error", retryable: true, code: "network" });
  const lockRetry = operationStart(lockOps, "lock", "lock", (seq) => `lock-${seq}`);
  assert.equal(lockRetry.requestId, "lock-1");
  lockOps = operationFinish(lockRetry.state, "lock", { status: "ok" });
  const lockAgain = operationStart(lockOps, "lock", "lock", (seq) => `lock-${seq}`);
  assert.equal(lockAgain.requestId, "lock-3");

  // Trial reducer records budget consumption and blocks repeat attempts.
  let store = { [key]: trialEntryFrom(input) };
  store = trialReducer(store, { type: "begin", key, requestId: id1 });
  assert.equal(store[key].phase, "pending");
  const blockedWhilePending = trialReducer(store, { type: "begin", key, requestId: id1 });
  assert.equal(blockedWhilePending, store);
  assert.match(trialSubmitBlockReason(store[key]) ?? "", /正在提交/);
  const improved: SafeCorrectionOutcome = {
    outcome: "applied_improved", committed: true, new_version: true,
    child_revision_id: "00000000-0000-4000-8000-0000000000c3", child_revision_number: 3,
    replayed: false, version_count: 3,
  };
  store = trialReducer(store, { type: "resolve", key, requestId: id1, outcome: improved });
  assert.equal(store[key].phase, "done");
  assert.equal(store[key].budgetBlocked, true);
  assert.match(trialSubmitBlockReason(store[key]) ?? "", /已成功应用一次/);
  const blockedAfter = trialReducer(store, { type: "begin", key, requestId: id1 });
  assert.equal(blockedAfter, store);

  // Rejected-no-improvement also consumes the seam budget.
  let rejectedStore = { [key]: trialEntryFrom(input) };
  rejectedStore = trialReducer(rejectedStore, { type: "begin", key, requestId: id1 });
  rejectedStore = trialReducer(rejectedStore, {
    type: "resolve", key, requestId: id1,
    outcome: { outcome: "rejected_no_improvement", committed: false, new_version: false, replayed: false },
  });
  assert.equal(rejectedStore[key].budgetBlocked, true);
  assert.match(trialSubmitBlockReason(rejectedStore[key]) ?? "", /未改善/);

  // Budget exhaustion error blocks; lock conflict keeps retry available.
  let budgetStore = { [key]: trialEntryFrom(input) };
  budgetStore = trialReducer(budgetStore, { type: "begin", key, requestId: id1 });
  budgetStore = trialReducer(budgetStore, {
    type: "reject", key, requestId: id1,
    failure: { code: "trial_budget_exhausted", message: "预算已用尽", retryable: false, reason: "restore_exceeds_budget" },
  });
  assert.equal(budgetStore[key].budgetBlocked, true);
  let lockStore = { [key]: trialEntryFrom(input) };
  lockStore = trialReducer(lockStore, { type: "begin", key, requestId: id1 });
  lockStore = trialReducer(lockStore, {
    type: "reject", key, requestId: id1,
    failure: { code: "locked_region", message: "锁冲突", retryable: false, protectionCode: "locked_region" },
  });
  assert.equal(lockStore[key].budgetBlocked, false);
  assert.equal(trialSubmitBlockReason(lockStore[key]), null);
  assert.match(trialErrorHint(lockStore[key]) ?? "", /解锁后可重试/);
  assert.equal(trialReducer(lockStore, { type: "begin", key, requestId: id1 })[key].phase, "pending");
  const reset = trialReducer(lockStore, { type: "reset", key });
  assert.equal(reset[key], undefined);
});

test("trial replay marks replayed result and does not duplicate budget entries", () => {
  const input = { projectId, revisionId: v2, seamId: "sr-1", candidateId: "restore-1", maxChangedFrames: 100 };
  const key = trialIntentKey(input);
  const id = trialRequestId(input);
  let store = { [key]: trialEntryFrom(input) };
  store = trialReducer(store, { type: "begin", key, requestId: id });
  store = trialReducer(store, {
    type: "resolve", key, requestId: id,
    outcome: { outcome: "applied_improved", replayed: true, committed: true, new_version: true },
  });
  assert.equal(store[key].replayNotice, true);
  assert.equal(store[key].budgetBlocked, true);
  assert.equal(defaultTrialBudget({ start_frame: 80, end_frame: 100 }), 20);
  assert.equal(defaultTrialBudget(null), 100);
});

test("caption draft preserves unsent text across external updates and enforces human-edit lock", () => {
  const revision = {
    id: v2,
    captions: [{ id: "cap1", text: "原字幕", start_frame: 12, end_frame: 22 }],
  };
  let draft = {
    projectId,
    revisionId: v2,
    captionId: "cap1",
    baseText: "原字幕",
    text: "未发送的中文改字",
  };
  assert.equal(captionDraftStatus(draft, revision, v2, []).status, "ok");
  assert.equal(captionDraftStatus(draft, revision, v1, []).status, "not_current");
  assert.equal(captionDraftStatus(draft, revision, v2, [{ caption_id: "cap1" }]).status, "protected");
  assert.equal(captionDraftStatus({ ...draft, text: "  " }, revision, v2, []).status, "empty");
  assert.equal(captionDraftStatus({ ...draft, text: "原字幕" }, revision, v2, []).status, "unchanged");

  // External edit changes base text: draft text is kept, conflict is surfaced.
  const externalRevision = {
    id: v2,
    captions: [{ id: "cap1", text: "外部宿主改过的字幕", start_frame: 12, end_frame: 22 }],
  };
  const conflict = captionDraftStatus(draft, externalRevision, v2, []);
  assert.equal(conflict.status, "stale_base");
  assert.equal(draft.text, "未发送的中文改字");
  assert.match(conflict.message ?? "", /不会自动覆盖/);

  // External deletion keeps draft but disables save.
  const missing = captionDraftStatus(draft, { id: v2, captions: [] }, v2, []);
  assert.equal(missing.status, "missing_caption");
  assert.match(missing.message ?? "", /已保留/);

  // Submitted draft waits for own turn and clears only after matching new revision.
  const submitted = { ...draft, submitted: true, submittedTurnId: "turn-1" };
  assert.equal(captionDraftAfterProject(submitted, {
    revisions: [{ id: v2, number: 2, turn_id: "old" }],
    turns: [{ id: "turn-1", status: "running" }],
  }).action, "keep");
  const failed = captionDraftAfterProject(submitted, {
    revisions: [{ id: v2, number: 2 }],
    turns: [{ id: "turn-1", status: "failed", notice: "保护区域拒绝" }],
  });
  assert.equal(failed.action, "failed");
  assert.match(failed.message ?? "", /草稿已保留/);
  const cleared = captionDraftAfterProject(submitted, {
    revisions: [
      { id: v2, number: 2, turn_id: "old" },
      { id: "v3", number: 3, turn_id: "turn-1", captions: [{ id: "cap1", text: "未发送的中文改字" }] },
    ],
    turns: [{ id: "turn-1", status: "done" }],
  });
  assert.equal(cleared.action, "clear");
  assert.match(cleared.message ?? "", /第 3 版/);
  assert.equal(captionDraftKey(v2, "cap1"), `${v2}:cap1`);
});

test("SSE fallback gate rejects stale, cancelled, superseded and own-advanced polls while admitting fresh external updates", () => {
  const meta = (current: string, count: number) => projectVersionMeta({
    id: projectId, current,
    revisions: Array.from({ length: count }, (_, index) => ({
      id: `fallback-${index + 1}`, number: index + 1,
      parent: index === 0 ? null : `fallback-${index}`,
    })),
  });
  const v3 = meta("fallback-3", 3);
  const v2Stale = meta("fallback-2", 2);
  const v4Own = meta("fallback-4", 4);
  const v5External = meta("fallback-5", 5);
  assert.equal(projectVersionsCover(v3, v4Own), true);
  assert.equal(projectVersionsCover(v3, v2Stale), false);
  assert.equal(isFreshProjectSnapshot(v3, v4Own), true);
  assert.equal(isFreshProjectSnapshot(v3, v5External), true);
  assert.equal(isFreshProjectSnapshot(v3, v2Stale), false);
  assert.equal(isFreshProjectSnapshot(v3, v2Stale, v4Own), false);
  assert.equal(isFreshProjectSnapshot(v3, v4Own, v4Own), true);
  assert.equal(isFreshProjectSnapshot(v3, v3, v4Own), false);
  assert.equal(isFreshProjectSnapshot(v3, { ...v4Own!, id: "other" }), false);

  const sig3 = projectVersionSignature(v3);
  const sig4 = projectVersionSignature(v4Own);
  let started = beginRequest(createRequestGate(), projectId, "sse_fallback");
  let gate = started.gate;
  assert.equal(canApplyFallbackResponse(gate, started.token, projectId, projectId, sig3, sig3, 7, 7), true);
  assert.equal(canApplyFallbackResponse(gate, started.token, projectId, projectId, sig3, sig4, 7, 7), false, "own revision supersedes fallback");
  assert.equal(canApplyFallbackResponse(gate, started.token, projectId, projectId, sig3, sig3, 7, 8), false, "newer external event supersedes fallback");
  assert.equal(canApplyFallbackResponse(gate, started.token, projectId, projectId, sig3, sig3, 7, 7, true), false);
  assert.equal(canApplyFallbackResponse(gate, started.token, projectId, "project-B", sig3, sig3, 7, 7), false);

  // A new poll supersedes the old one; stale completion cannot clear the new active token.
  const second = beginRequest(gate, projectId, "sse_fallback");
  assert.equal(second.supersededToken, started.token);
  gate = second.gate;
  assert.equal(canApplyFallbackResponse(gate, started.token, projectId, projectId, sig3, sig3, 7, 7), false);
  assert.equal(canApplyFallbackResponse(gate, second.token, projectId, projectId, sig3, sig3, 7, 7), true);
  gate = finishRequest(gate, started.token);
  assert.equal(gate.active?.token, second.token);
  gate = finishRequest(gate, second.token);
  assert.equal(gate.active, null);

  // Project switch / own write / unmount invalidation kills the in-flight poll; a later poll works.
  let invalidated = beginRequest(gate, projectId, "sse_fallback");
  invalidated = { gate: invalidateRequests(invalidated.gate), token: invalidated.token };
  assert.equal(canApplyFallbackResponse(invalidated.gate, invalidated.token, projectId, projectId, sig3, sig3, 7, 7), false);
  invalidated.gate = invalidateRequests(invalidated.gate);
  assert.equal(invalidated.gate.active, null);
  const nextPoll = beginRequest(invalidated.gate, projectId, "sse_fallback");
  assert.equal(canApplyFallbackResponse(nextPoll.gate, invalidated.token, projectId, projectId, sig3, sig3, 7, 7), false);
  assert.equal(canApplyFallbackResponse(nextPoll.gate, nextPoll.token, projectId, projectId, sig3, sig3, 7, 7), true);
});

test("external project diff reports version/current changes without mutating snapshots", () => {
  const prev = projectVersionMeta({
    id: projectId, current: v1,
    revisions: [{ id: v1, number: 1, parent: null }],
  });
  const same = diffProjectVersions(prev, projectVersionMeta({
    id: projectId, current: v1,
    revisions: [{ id: v1, number: 1, parent: null }],
  }));
  assert.equal(same.changed, false);
  assert.deepEqual(same.items, []);

  const next = projectVersionMeta({
    id: projectId, current: v2,
    revisions: [
      { id: v1, number: 1, parent: null },
      { id: v2, number: 2, parent: v1 },
    ],
  });
  const diff = diffProjectVersions(prev, next);
  assert.equal(diff.changed, true);
  assert.deepEqual(diff.addedRevisions, [2]);
  assert.match(diff.items.join(" "), /当前版本：第 1 版 → 第 2 版/);
  assert.match(diff.items.join(" "), /新增版本：第 2 版/);
  const notice = externalChangeNotice(diff);
  assert.match(notice, /已保留未发送的文字和当前查看版本/);
  assert.match(notice, /刷新项目/);

  const otherProject = diffProjectVersions(prev, { ...next!, id: "another" });
  assert.equal(otherProject.changed, false);
  assert.equal(diffProjectVersions(null, next).changed, false);

  // Switching current back to history without adding a version is still external.
  const back = diffProjectVersions(next, prev);
  assert.equal(back.changed, true);
  assert.match(back.items.join(" "), /第 2 版 → 第 1 版/);
});

test("external pending diff stays directional after own writes include or predate external branches", () => {
  const revs = ["1", "2", "3", "4", "5", "6", "7", "8"].map((name, index) => ({
    id: `rev-${name}`, number: index + 1, parent: index === 0 ? null : `rev-${["1", "2", "3", "4", "5", "6", "7"][index - 1]}`,
  }));
  const meta = (current: string | null, ids: string[]) => projectVersionMeta({
    id: projectId, current,
    revisions: ids.map((id) => revs[Number(id) - 1]),
  });
  const base5 = meta("rev-5", ["1", "2", "3", "4", "5"]);
  // External branch v6 created from v5 while server current stays v5.
  const pendingSibling6 = meta("rev-5", ["1", "2", "3", "4", "5", "6"]);
  const own7Includes6 = meta("rev-7", ["1", "2", "3", "4", "5", "6", "7"]);
  const resolved = diffExternalPending(own7Includes6, pendingSibling6, base5);
  assert.equal(resolved.changed, false);
  assert.deepEqual(resolved.items, []);
  assert.doesNotMatch(externalChangeNotice(resolved), /第 7 版 → 第 5 版|移除版本/);

  // If a pending branch is genuinely unseen, describe only the unseen external addition;
  // local own v7 is never reported as removed or as a current-version rollback.
  const own7Without6 = meta("rev-7", ["1", "2", "3", "4", "5", "7"]);
  const unseenBranch = diffExternalPending(own7Without6, pendingSibling6, base5);
  assert.equal(unseenBranch.changed, true);
  assert.deepEqual(unseenBranch.addedRevisions, [6]);
  assert.deepEqual(unseenBranch.removedRevisions, []);
  assert.match(unseenBranch.items.join(" "), /新增版本：第 6 版/);
  assert.doesNotMatch(unseenBranch.items.join(" "), /当前版本|移除版本|第 7 版/);

  // External current switch to a new revision remains visible (normal and after refresh mixed push).
  const externalCurrent6 = meta("rev-6", ["1", "2", "3", "4", "5", "6"]);
  const currentSwitch = diffExternalPending(base5, externalCurrent6, base5);
  assert.equal(currentSwitch.changed, true);
  assert.match(currentSwitch.items.join(" "), /当前版本：第 5 版 → 第 6 版/);
  assert.match(currentSwitch.items.join(" "), /新增版本：第 6 版/);
  const refreshNext3 = meta("rev-3", ["1", "2", "3"]);
  const base2 = meta("rev-2", ["1", "2"]);
  const mixed = diffExternalPending(refreshNext3, meta("rev-4", ["1", "2", "3", "4"]), base2);
  assert.equal(mixed.changed, true);
  assert.match(mixed.items.join(" "), /当前版本：第 3 版 → 第 4 版/);
  assert.match(mixed.items.join(" "), /新增版本：第 4 版/);
  assert.doesNotMatch(mixed.items.join(" "), /移除版本/);

  // External current switched to an existing historical revision while local is unchanged.
  const externalBack3 = meta("rev-3", ["1", "2", "3", "4", "5"]);
  const historicalSwitch = diffExternalPending(base5, externalBack3, base5);
  assert.equal(historicalSwitch.changed, true);
  assert.match(historicalSwitch.items.join(" "), /当前版本：第 5 版 → 第 3 版/);
  assert.deepEqual(historicalSwitch.removedRevisions, []);
  // A later own snapshot from the server supersedes that stale current switch.
  const own6FromServer = meta("rev-6", ["1", "2", "3", "4", "5", "6"]);
  assert.equal(diffExternalPending(own6FromServer, externalBack3, base5).changed, false);

  // A real external deletion of a baseline revision still warns, but local-only revisions are not reported.
  const externalRemoved5 = meta("rev-4", ["1", "2", "3", "4"]);
  const removed = diffExternalPending(base5, externalRemoved5, base5);
  assert.equal(removed.changed, true);
  assert.deepEqual(removed.removedRevisions, [5]);
  assert.match(removed.items.join(" "), /移除版本：第 5 版/);
});

test("protection parsing, unlock reconstruction and opening range validation", () => {
  const file = parseProtectionFile({
    project_id: projectId,
    protection: {
      schema_version: 1,
      project_id: projectId,
      revisions: {
        [v2]: {
          revision_id: v2,
          locks: [
            {
              lock_id: "lock-range", revision_id: v2,
              targets: [{ kind: "range", clip_id: "c1", timeline_range: { start_frame: 0, end_frame: 12 } }],
            },
            {
              lock_id: "lock-clip", revision_id: v2,
              targets: [{ kind: "clip", clip_id: "c2", timeline_range: { start_frame: 12, end_frame: 30 } }],
            },
            {
              lock_id: "lock-words", revision_id: v2,
              targets: [{ kind: "word_range", clip_id: "c3", timeline_range: { start_frame: 30, end_frame: 40 }, snapshot_id: "idx", sentence_id: "s1", word_ids: ["w1"] }],
            },
          ],
          manual_caption_edits: [{ caption_id: "cap1", revision_id: v2, text: "人工改字", timeline_range: { start_frame: 12, end_frame: 22 } }],
        },
      },
    },
  });
  assert.ok(file);
  assert.equal(parseProtectionFile({ project_id: projectId, protection: null }), null);
  const state = protectionForRevision(file, v2);
  assert.equal(state.locks.length, 3);
  assert.equal(state.manualCaptionEdits.length, 1);
  assert.deepEqual(unlockObjectForLock(state.locks[0]), { kind: "timeline_range", start_frame: 0, end_frame: 12 });
  assert.deepEqual(unlockObjectForLock(state.locks[1]), { kind: "clip", clip: "c2" });
  assert.equal(unlockObjectForLock(state.locks[2]), null);
  assert.equal(lockRangeSummary(state.locks[0]), "时间线 0–12 帧");
  assert.equal(protectionForRevision(file, v1).locks.length, 0);

  assert.equal(defaultOpeningFrames(200, { num: 25, den: 1 }), 25);
  assert.equal(defaultOpeningFrames(10, { num: 25, den: 1 }), 10);
  assert.equal(defaultOpeningFrames(0, { num: 25, den: 1 }), 0);
  assert.equal(validateTimelineRange(0, 25, 200), null);
  assert.match(validateTimelineRange(0, 0, 200) ?? "", /结束帧/);
  assert.match(validateTimelineRange(-1, 5, 200) ?? "", /0–200/);
  assert.match(validateTimelineRange(0, 201, 200) ?? "", /0–200/);
  assert.match(validateTimelineRange(0.5, 5, 200) ?? "", /整数/);
});

test("narrow layout and keyboard mapping stay deterministic and do not hijack inputs", () => {
  assert.equal(reviewLayoutMode(734), "wide");
  assert.equal(reviewLayoutMode(640), "wide");
  assert.equal(reviewLayoutMode(639), "compact");
  assert.equal(reviewLayoutMode(489), "compact");
  assert.equal(reviewLayoutMode(Number.NaN), "compact");

  assert.equal(reviewShortcutAction("a", { canPlay: true }), "play_a");
  assert.equal(reviewShortcutAction("B", { canPlay: true }), "play_b");
  assert.equal(reviewShortcutAction(" ", { canPlay: true, activeSide: "a" }), "pause");
  assert.equal(reviewShortcutAction(" ", { canPlay: true, activeSide: "a", targetTag: "BUTTON" }), null);
  assert.equal(reviewShortcutAction(" ", { canPlay: true, activeSide: "a", targetTag: "A" }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, targetTag: "BUTTON" }), "play_a");
  assert.equal(reviewShortcutAction("a", { canPlay: false }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, ctrlKey: true }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, targetTag: "INPUT" }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, targetTag: "TEXTAREA" }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, targetTag: "SELECT" }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, targetEditable: true }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, dialogOpen: true }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, menuOpen: true }), null);
  assert.equal(reviewShortcutAction("a", { canPlay: true, defaultPrevented: true }), null);
});

test("track ruler and every track row keep the shared grid columns (LESSONS alignment)", () => {
  const here = dirname(fileURLToPath(import.meta.url));
  const css = readFileSync(join(here, "../src/preview.css"), "utf8");
  const timeline = readFileSync(join(here, "../src/Timeline.tsx"), "utf8");
  const match = css.match(/\.track-row,\s*\.subtrack-row\s*\{[^}]*grid-template-columns:\s*([^;]+);/s);
  assert.ok(match, "shared track-row grid definition must exist");
  assert.equal(match![1].trim(), "48px minmax(0, 1fr)");
  assert.match(css, /\.track-stack\s*\{[^}]*display:\s*flex/s);
  assert.match(timeline, /className="track-row ruler-row"/);
  assert.match(timeline, /className="track-row primary-row"/);
  assert.match(timeline, /className="subtrack-label primary-label"/);
});

function incomingSnapshot(
  current: string | null,
  revisions: IncomingProjectLike["revisions"],
  turns: NonNullable<IncomingProjectLike["turns"]> = [],
): IncomingProjectLike {
  return { id: projectId, current, revisions, turns };
}

test("pending approval changes are live progress for the matching turn", () => {
  const turn = { id: "same", status: "running" };
  const state = registerOwnTurn(createOwnWriteState(), turn.id, "chat", null);
  const before = incomingSnapshot(null, [], [turn]);
  const waiting = incomingSnapshot(null, [], [{ ...turn, approval: { id: "once" } }]);
  assert.equal(classifyIncomingProject(state, before, waiting).apply, true);
  assert.equal(classifyIncomingProject(state, waiting, before).apply, true);
  assert.equal(classifyIncomingProject(createOwnWriteState(), before, waiting).apply, false);
});

test("own-write classifier consumes exact pending turn/revision once and never matches history", () => {
  const r1 = { id: "rev-1", number: 1, parent: null, turn_id: "t-old" };
  const r2 = { id: "rev-2", number: 2, parent: "rev-1" };
  const r3 = { id: "rev-3", number: 3, parent: "rev-2" };
  const r4 = { id: "rev-4", number: 4, parent: "rev-3", turn_id: "t1" };
  const r5 = { id: "rev-5", number: 5, parent: "rev-4", turn_id: "t-ext" };
  const oldTurn = { id: "t-old", status: "done" };
  const base = incomingSnapshot("rev-3", [r1, r2, r3], [oldTurn]);

  let state = registerOwnTurn(createOwnWriteState(), "t1", "caption", "rev-3");
  const progress = incomingSnapshot("rev-3", [r1, r2, r3], [oldTurn, { id: "t1", status: "running", reply: "已" }]);
  let result = classifyIncomingProject(state, base, progress);
  assert.equal(result.kind, "own");
  assert.equal(result.apply, true);
  assert.equal(result.diff.changed, false);
  assert.ok(result.state.turns.t1);
  state = result.state;

  const publish = incomingSnapshot("rev-4", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "running", reply: "已提交" }]);
  result = classifyIncomingProject(state, progress, publish);
  assert.equal(result.kind, "own");
  assert.equal(result.apply, true);
  assert.equal(result.diff.currentAfter, "rev-4");
  assert.deepEqual(result.diff.addedRevisions, [4]);
  assert.ok(result.state.turns.t1, "turn still running is kept until terminal snapshot");
  state = result.state;

  const duplicatePublish = incomingSnapshot("rev-4", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "running", reply: "已提交" }]);
  result = classifyIncomingProject(state, publish, duplicatePublish);
  assert.equal(result.kind, "none");
  assert.equal(result.apply, false);
  assert.ok(result.state.turns.t1);
  state = result.state;

  const terminal = incomingSnapshot("rev-4", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "done", reply: "已提交" }]);
  result = classifyIncomingProject(state, publish, terminal);
  assert.equal(result.kind, "own");
  assert.equal(result.apply, true);
  assert.deepEqual(result.matchedTurnIds, ["t1"]);
  assert.deepEqual(result.state.turns, {});
  state = result.state;

  // External commit after our own write: historical own turn t1 is still in the project,
  // but must NOT classify as own anymore.
  const external = incomingSnapshot("rev-5", [r1, r2, r3, r4, r5], [oldTurn, { id: "t1", status: "done", reply: "已提交" }, { id: "t-ext", status: "done" }]);
  result = classifyIncomingProject(state, terminal, external);
  assert.equal(result.kind, "external");
  assert.equal(result.apply, false);
  assert.equal(result.diff.currentBefore, "rev-4");
  assert.equal(result.diff.currentAfter, "rev-5");
  assert.deepEqual(result.diff.addedRevisions, [5]);
  assert.deepEqual(result.state.turns, {});
  state = result.state;

  // Repeated external snapshot remains external and never applies.
  const duplicateExternal = classifyIncomingProject(state, terminal, external);
  assert.equal(duplicateExternal.kind, "external");
  assert.equal(duplicateExternal.apply, false);

  // Continuous external commits accumulate the diff relative to the still-unapplied UI snapshot.
  const r6 = { id: "rev-6", number: 6, parent: "rev-5", turn_id: "t-ext2" };
  const external2 = incomingSnapshot("rev-6", [r1, r2, r3, r4, r5, r6], [
    oldTurn, { id: "t1", status: "done", reply: "已提交" }, { id: "t-ext", status: "done" }, { id: "t-ext2", status: "done" },
  ]);
  const secondExternal = classifyIncomingProject(state, terminal, external2);
  assert.equal(secondExternal.kind, "external");
  assert.equal(secondExternal.apply, false);
  assert.equal(secondExternal.diff.currentBefore, "rev-4");
  assert.equal(secondExternal.diff.currentAfter, "rev-6");
  assert.deepEqual(secondExternal.diff.addedRevisions, [5, 6]);
  assert.deepEqual(secondExternal.state.turns, {});

  // Duplicate current snapshot after our own finished write is inert.
  const duplicateCurrent = classifyIncomingProject(state, terminal, terminal);
  assert.equal(duplicateCurrent.kind, "none");
  assert.equal(duplicateCurrent.apply, false);

  // External turn begin without version change is ignored, not applied as own.
  const externalTurnBegin = incomingSnapshot("rev-4", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "done" }, { id: "t-ext", status: "running" }]);
  const ignoredTurn = classifyIncomingProject(state, terminal, externalTurnBegin);
  assert.equal(ignoredTurn.kind, "none");
  assert.equal(ignoredTurn.apply, false);
  assert.equal(ignoredTurn.reason, "external-turn-ignored");

  // Mixed snapshot while own turn pending: external version makes it external; terminal own turn is pruned.
  const pendingState = registerOwnTurn(createOwnWriteState(), "t2", "manual_edit", "rev-4");
  const mixedRunning = incomingSnapshot("rev-5", [r1, r2, r3, r4, r5], [oldTurn, { id: "t1", status: "done" }, { id: "t2", status: "running" }, { id: "t-ext", status: "running" }]);
  const mixed1 = classifyIncomingProject(pendingState, terminal, mixedRunning);
  assert.equal(mixed1.kind, "external");
  assert.equal(mixed1.apply, false);
  assert.ok(mixed1.state.turns.t2, "running own turn is kept for later resolution");
  const mixedTerminal = incomingSnapshot("rev-5", [r1, r2, r3, r4, r5], [oldTurn, { id: "t1", status: "done" }, { id: "t2", status: "failed", notice: "父版本已变化" }, { id: "t-ext", status: "done" }]);
  const mixed2 = classifyIncomingProject(mixed1.state, terminal, mixedTerminal);
  assert.equal(mixed2.kind, "external");
  assert.equal(mixed2.apply, false);
  assert.deepEqual(mixed2.state.turns, {}, "terminal mixed own turn is pruned");

  // Chat turn streaming progress and terminal failure consume cleanly without version change.
  let chatState = registerOwnTurn(createOwnWriteState(), "t3", "chat", "rev-4");
  const chatRunning = incomingSnapshot("rev-4", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "done", reply: "已提交" }, { id: "t3", status: "running", reply: "hi" }]);
  let chatResult = classifyIncomingProject(chatState, terminal, chatRunning);
  assert.equal(chatResult.kind, "own");
  assert.equal(chatResult.apply, true);
  assert.ok(chatResult.state.turns.t3);
  chatState = chatResult.state;
  const chatFailed = incomingSnapshot("rev-4", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "done", reply: "已提交" }, { id: "t3", status: "failed", notice: "失败" }]);
  chatResult = classifyIncomingProject(chatState, chatRunning, chatFailed);
  assert.equal(chatResult.kind, "own");
  assert.equal(chatResult.apply, true);
  assert.deepEqual(chatResult.matchedTurnIds, ["t3"]);
  assert.deepEqual(chatResult.state.turns, {});

  // Wrong parent or deleted revision is never accepted as own.
  const wrongParentState = registerOwnTurn(createOwnWriteState(), "t4", "manual_edit", "rev-4");
  const wrongParent = incomingSnapshot("rev-5", [r1, r2, r3, r4, { id: "rev-5", number: 5, parent: "rev-3", turn_id: "t4" }], [oldTurn, { id: "t4", status: "running" }]);
  const wrongParentResult = classifyIncomingProject(wrongParentState, terminal, wrongParent);
  assert.equal(wrongParentResult.kind, "external");
  assert.equal(wrongParentResult.apply, false);
  const deletedRevision = incomingSnapshot("rev-4", [r1, r3, r4], [oldTurn, { id: "t1", status: "done" }]);
  const deletedResult = classifyIncomingProject(createOwnWriteState(), terminal, deletedRevision);
  assert.equal(deletedResult.kind, "external");
  assert.equal(deletedResult.apply, false);

  // External current switch to an existing revision (no new revision) is external.
  const switched = incomingSnapshot("rev-2", [r1, r2, r3, r4], [oldTurn, { id: "t1", status: "done" }]);
  const switchedResult = classifyIncomingProject(createOwnWriteState(), terminal, switched);
  assert.equal(switchedResult.kind, "external");
  assert.equal(switchedResult.apply, false);
});

test("own projections (activate/trial refresh) consume only the exact expected result", () => {
  const r1 = { id: "rev-1", number: 1, parent: null };
  const r2 = { id: "rev-2", number: 2, parent: "rev-1" };
  const r3 = { id: "rev-3", number: 3, parent: "rev-2" };
  const base = incomingSnapshot("rev-3", [r1, r2, r3], [{ id: "t0", status: "done" }]);

  let registered = registerOwnProjection(createOwnWriteState(), "activate", "rev-3", "rev-2");
  let result = classifyIncomingProject(registered.state, base, incomingSnapshot("rev-2", [r1, r2, r3], [{ id: "t0", status: "done" }]));
  assert.equal(result.kind, "own");
  assert.equal(result.apply, true);
  assert.equal(result.matchedProjection, registered.token);
  assert.deepEqual(result.state.projections, []);

  // Wrong result while projection pending is external; clear then cannot match.
  registered = registerOwnProjection(createOwnWriteState(), "activate", "rev-3", "rev-2");
  const wrong = classifyIncomingProject(registered.state, base, incomingSnapshot("rev-1", [r1, r2, r3], [{ id: "t0", status: "done" }]));
  assert.equal(wrong.kind, "external");
  assert.equal(wrong.state.projections.length, 1);
  const cleared = createOwnWriteState();
  const afterClear = classifyIncomingProject(cleared, base, incomingSnapshot("rev-2", [r1, r2, r3], [{ id: "t0", status: "done" }]));
  assert.equal(afterClear.kind, "external");

  // Trial child refresh: expected new child with expected parent; extra/unknown revisions reject.
  registered = registerOwnProjection(createOwnWriteState(), "refresh", "rev-3", "rev-4");
  const child = { id: "rev-4", number: 4, parent: "rev-3", turn_id: "trial-turn" };
  const childProject = incomingSnapshot("rev-4", [r1, r2, r3, child], [{ id: "t0", status: "done" }, { id: "trial-turn", status: "done" }]);
  result = classifyIncomingProject(registered.state, base, childProject);
  assert.equal(result.kind, "own");
  assert.equal(result.apply, true);
  assert.equal(result.matchedProjection, registered.token);
  assert.deepEqual(result.state.projections, []);

  registered = registerOwnProjection(createOwnWriteState(), "refresh", "rev-3", "rev-4");
  const childWrongParent = { ...child, parent: "rev-2" };
  const wrongParentProject = incomingSnapshot("rev-4", [r1, r2, r3, childWrongParent], [{ id: "t0", status: "done" }]);
  const wrongParentResult = classifyIncomingProject(registered.state, base, wrongParentProject);
  assert.equal(wrongParentResult.kind, "external");
  assert.equal(wrongParentResult.apply, false);

  // Clearing projection (request failed) drops it.
  const clearedProjection = clearOwnProjection(registered.state, registered.token);
  assert.deepEqual(clearedProjection.projections, []);

  // pruneOwnWriteState removes terminal/missing pending turns but keeps live running own turns.
  const baseWithTurns = incomingSnapshot("rev-3", [r1, r2, r3], [{ id: "t0", status: "done" }]);
  let state = registerOwnTurn(createOwnWriteState(), "live", "chat", "rev-3");
  state = registerOwnTurn(state, "done-turn", "manual_edit", "rev-3");
  state = registerOwnTurn(state, "missing-turn", "caption", "rev-3");
  const refreshed = incomingSnapshot("rev-3", [r1, r2, r3], [{ id: "t0", status: "done" }, { id: "live", status: "running" }, { id: "done-turn", status: "done" }]);
  const pruned = pruneOwnWriteState(state, refreshed);
  assert.deepEqual(Object.keys(pruned.turns), ["live"]);
  // Explicit refresh drops pending turns that are absent from the refreshed snapshot.
  assert.deepEqual(Object.keys(pruneOwnWriteState(state, baseWithTurns).turns), []);
});

test("preview retry state is isolated per project/revision and blocks double clicks", () => {
  let store = createPreviewRetryStore();
  const first = startPreviewRetry(store, projectId, v1, (seq) => `req-${seq}`);
  assert.equal(first.allowed, true);
  assert.equal(first.requestId, "req-1");
  store = first.state;
  assert.equal(previewRetryFor(store, projectId, v1)?.phase, "pending");
  assert.equal(previewRetryFor(store, projectId, v2), null);

  const duplicate = startPreviewRetry(store, projectId, v1, (seq) => `req-${seq}`);
  assert.equal(duplicate.allowed, false);
  assert.equal(duplicate.requestId, "req-1");
  assert.equal(duplicate.state, store);

  const secondVersion = startPreviewRetry(store, projectId, v2, (seq) => `req-${seq}`);
  assert.equal(secondVersion.allowed, true);
  assert.equal(secondVersion.requestId, "req-2");
  store = secondVersion.state;
  assert.equal(previewRetryFor(store, projectId, v2)?.phase, "pending");

  const otherProject = startPreviewRetry(store, "other-project", v1, (seq) => `req-${seq}`);
  assert.equal(otherProject.allowed, true);
  assert.equal(otherProject.requestId, "req-3");
  store = otherProject.state;

  // Stale/wrong request id does nothing.
  const stale = finishPreviewRetry(store, previewRetryEntryKey(projectId, v1), "req-999", { outcome: { state: "failed" } });
  assert.equal(stale, store);

  // Resolving v1 only affects v1; v2 and other project stay pending.
  const keyV1 = previewRetryEntryKey(projectId, v1);
  store = finishPreviewRetry(store, keyV1, "req-1", { outcome: { state: "playable", outcome: "observed", new_version: false } });
  assert.equal(previewRetryFor(store, projectId, v1)?.phase, "success");
  assert.equal(previewRetryFor(store, projectId, v1)?.outcome?.state, "playable");
  assert.equal(previewRetryFor(store, projectId, v2)?.phase, "pending");
  assert.equal(previewRetryFor(store, "other-project", v1)?.phase, "pending");

  // Resolving v2 with error keeps v1 outcome intact.
  store = finishPreviewRetry(store, previewRetryEntryKey(projectId, v2), "req-2", {
    failure: { code: "preview_failed", message: "预览生成失败", retryable: true },
  });
  assert.equal(previewRetryFor(store, projectId, v2)?.phase, "error");
  assert.equal(previewRetryFor(store, projectId, v2)?.failure?.code, "preview_failed");
  assert.equal(previewRetryFor(store, projectId, v1)?.outcome?.state, "playable");
  assert.equal(previewRetryFor(store, "other-project", v1)?.phase, "pending");

  // A new attempt on an errored/success version is allowed and replaces its own outcome.
  const retryV1 = startPreviewRetry(store, projectId, v1, (seq) => `req-${seq}`);
  assert.equal(retryV1.allowed, true);
  assert.equal(retryV1.requestId, "req-4");
  store = retryV1.state;
  assert.equal(previewRetryFor(store, projectId, v1)?.phase, "pending");
  assert.equal(previewRetryFor(store, projectId, v1)?.outcome, undefined);

  const retryV2 = startPreviewRetry(store, projectId, v2, (seq) => `req-${seq}`);
  assert.equal(retryV2.allowed, true);
  assert.equal(retryV2.requestId, "req-5");
  assert.equal(previewRetryFor(retryV2.state, projectId, v1)?.phase, "pending");
});

test("caption drafts persist per project/revision/caption and reject malformed storage", () => {
  const keyA = captionDraftKey(v1, "cap1");
  const keyB = captionDraftKey(v2, "cap2");
  const drafts = {
    [keyA]: {
      projectId,
      revisionId: v1,
      captionId: "cap1",
      baseText: "原字幕",
      text: "未发送的中文改字",
    },
    [keyB]: {
      projectId,
      revisionId: v2,
      captionId: "cap2",
      baseText: "第二行",
      text: "已提交草稿",
      submitted: true,
      submittedTurnId: "turn-9",
    },
  };
  const raw = serializeCaptionDrafts(drafts);
  const parsed = parseCaptionDrafts(raw, projectId);
  assert.deepEqual(parsed, drafts);
  assert.deepEqual(parseCaptionDrafts(raw, "other"), {});
  assert.match(captionDraftsStorageKey(projectId), new RegExp(projectId));
  assert.notEqual(captionDraftsStorageKey(projectId), captionDraftsStorageKey("other"));

  assert.deepEqual(parseCaptionDrafts(null, projectId), {});
  assert.deepEqual(parseCaptionDrafts("", projectId), {});
  assert.deepEqual(parseCaptionDrafts("not-json", projectId), {});
  assert.deepEqual(parseCaptionDrafts(JSON.stringify({ version: 2, drafts }), projectId), {});
  const malformed = JSON.stringify({
    version: 1,
    drafts: {
      [keyA]: { projectId, revisionId: v1, captionId: "cap1", baseText: "x", text: "ok" },
      "wrong-key": { projectId, revisionId: v1, captionId: "cap1", baseText: "x", text: "wrong key" },
      [keyB]: { projectId: "other", revisionId: v2, captionId: "cap2", baseText: "x", text: "foreign" },
      "bad:key": { projectId, revisionId: v2, captionId: "cap3", baseText: 1, text: "bad" },
    },
  });
  const filtered = parseCaptionDrafts(malformed, projectId);
  assert.deepEqual(Object.keys(filtered), [keyA]);
  assert.equal(filtered[keyA].text, "ok");

  assert.deepEqual(parseCaptionDrafts(serializeCaptionDrafts({}), projectId), {});
});

test("refresh target preserve is one-shot and bound to exact project signature/target", () => {
  const meta = projectVersionMeta({
    id: projectId,
    current: v2,
    revisions: [
      { id: v1, number: 1, parent: null },
      { id: v2, number: 2, parent: v1 },
    ],
  });
  assert.ok(meta);
  const preserve = makeRefreshPreserve(meta!, v1);
  assert.equal(shouldKeepTargetOnRefresh(preserve, meta, v1), true);
  assert.equal(shouldKeepTargetOnRefresh(preserve, meta, v2), false);
  assert.equal(shouldKeepTargetOnRefresh(preserve, meta, null), false);
  assert.equal(shouldKeepTargetOnRefresh(preserve, meta, "missing"), false);
  const added = projectVersionMeta({
    id: projectId,
    current: v2,
    revisions: [
      { id: v1, number: 1, parent: null },
      { id: v2, number: 2, parent: v1 },
      { id: "rev-3", number: 3, parent: v2 },
    ],
  });
  assert.equal(shouldKeepTargetOnRefresh(preserve, added, v1), false);
  const moved = projectVersionMeta({
    id: projectId,
    current: v1,
    revisions: [
      { id: v1, number: 1, parent: null },
      { id: v2, number: 2, parent: v1 },
    ],
  });
  assert.equal(shouldKeepTargetOnRefresh(preserve, moved, v1), false);
  assert.equal(shouldKeepTargetOnRefresh(null, meta, v1), false);
  // One-shot consumer clears the ref after the first project update; the same stale ref must not work later.
  let pending: ReturnType<typeof makeRefreshPreserve> | null = preserve;
  const firstKeep = shouldKeepTargetOnRefresh(pending, meta, v1);
  pending = null;
  assert.equal(firstKeep, true);
  assert.equal(shouldKeepTargetOnRefresh(pending, meta, v1), false);
  assert.notEqual(projectVersionSignature(meta), projectVersionSignature(added));
  assert.equal(projectVersionSignature(meta), projectVersionSignature(projectVersionMeta({
    id: projectId,
    current: v2,
    revisions: [
      { id: v1, number: 1, parent: null },
      { id: v2, number: 2, parent: v1 },
    ],
  })));
});

test("report loading does not flash stale for local feedback before fingerprint is checked", () => {
  const confirmedReport = baseReport({
    manual_judgment: {
      ...baseReport().manual_judgment,
      fingerprint_status: "matched",
      fingerprint_bound: true,
      listened: true,
      confirmed_by_human: true,
      human_verified: true,
      status: "confirmed_by_human",
    },
  });
  const loading = deriveReviewStatus(null, feedback(), { canPlay: false, playedSides: [] }, { loading: true });
  assert.equal(loading.stale, false);
  assert.equal(loading.confirmed, false);
  assert.equal(loading.loading, true);
  assert.equal(loading.labels.stale, "检查中");
  assert.match(loading.notes.join(" "), /正在读取审片报告/);
  assert.doesNotMatch(loading.labels.stale, /失效/);

  const beforeReady = deriveReviewStatus(null, feedback(), { canPlay: false, playedSides: [] }, { loading: false });
  assert.equal(beforeReady.stale, false);
  assert.equal(beforeReady.labels.stale, "待核对");

  const mismatched = deriveReviewStatus(confirmedReport, feedback({ content_fingerprint: "b".repeat(64) }), { canPlay: true, playedSides: ["a"] }, { loading: false });
  assert.equal(mismatched.stale, true);
  assert.equal(mismatched.labels.stale, "已失效");
});

test("project/refresh request gate drops stale, superseded, aborted and project-switched responses", () => {
  const gate0 = createRequestGate();
  const first = beginRequest(gate0, "project-A", "refresh_project");
  assert.equal(first.token, 1);
  assert.equal(first.supersededToken, null);
  let gate = first.gate;
  assert.equal(canApplyCurrentProjectRequest(gate, first.token, "project-A", "project-A"), true);
  assert.equal(canApplyCurrentProjectRequest(gate, first.token, "project-A", "project-B"), false);
  assert.equal(canApplyCurrentProjectRequest(gate, first.token, "project-A", "project-A", true), false);

  // Continuous refresh: latest token wins; stale token cannot apply or clear active gate.
  const second = beginRequest(gate, "project-A", "refresh_project");
  assert.equal(second.token, 2);
  assert.equal(second.supersededToken, first.token);
  gate = second.gate;
  assert.equal(canApplyCurrentProjectRequest(gate, first.token, "project-A", "project-A"), false);
  assert.equal(canApplyCurrentProjectRequest(gate, second.token, "project-A", "project-A"), true);
  gate = finishRequest(gate, first.token);
  assert.equal(gate.active?.token, second.token);
  assert.equal(canApplyCurrentProjectRequest(gate, second.token, "project-A", "project-A"), true);
  gate = finishRequest(gate, second.token);
  assert.equal(gate.active, null);
  assert.equal(canApplyCurrentProjectRequest(gate, second.token, "project-A", "project-A"), false);

  // Same project can start a new refresh after completion with a newer token.
  const third = beginRequest(gate, "project-A", "refresh_project");
  assert.equal(third.token, 3);
  gate = third.gate;
  assert.equal(canApplyCurrentProjectRequest(gate, third.token, "project-A", "project-A"), true);

  // Switching project invalidates in-flight refresh; old response is dead even if current project id later matches?
  gate = invalidateRequests(gate);
  assert.equal(isActiveRequest(gate, third.token, "project-A"), false);
  assert.equal(canApplyCurrentProjectRequest(gate, third.token, "project-A", "project-A"), false);
  const bLoad = beginRequest(gate, "project-B", "open_project");
  assert.equal(isActiveRequest(bLoad.gate, bLoad.token, "project-B", false), true);
  assert.equal(isActiveRequest(bLoad.gate, bLoad.token, "project-B", true), false);
  assert.equal(isActiveRequest(bLoad.gate, bLoad.token, "project-A", false), false);
  // Project load is active while UI projectRef still points at A; opening a target does not require current==target.
  assert.equal(isActiveRequest(bLoad.gate, bLoad.token, "project-B", false), true);
  gate = finishRequest(bLoad.gate, bLoad.token);
  assert.equal(isActiveRequest(gate, bLoad.token, "project-B"), false);

  // Refresh response also checks snapshot signature so own/external state changes during the wait are not overwritten.
  let sigGate = beginRequest(createRequestGate(), "project-A", "refresh_project").gate;
  const startedSig = projectVersionSignature(projectVersionMeta({
    id: "project-A", current: "rev-1", revisions: [{ id: "rev-1", number: 1, parent: null }],
  }));
  const changedSig = projectVersionSignature(projectVersionMeta({
    id: "project-A", current: "rev-2", revisions: [
      { id: "rev-1", number: 1, parent: null }, { id: "rev-2", number: 2, parent: "rev-1" },
    ],
  }));
  assert.equal(canApplyRefreshResponse(sigGate, 1, "project-A", "project-A", startedSig, startedSig), true);
  assert.equal(canApplyRefreshResponse(sigGate, 1, "project-A", "project-A", startedSig, changedSig), false);
  assert.equal(canApplyRefreshResponse(sigGate, 1, "project-A", "project-B", startedSig, startedSig), false);
  assert.equal(canApplyRefreshResponse(sigGate, 1, "project-A", "project-A", startedSig, startedSig, true), false);
  assert.equal(canApplyRefreshResponse(sigGate, 99, "project-A", "project-A", startedSig, startedSig), false);

  // Switching A -> B -> A cannot resurrect an A request from before the switch.
  let roundTrip = createRequestGate();
  const oldA = beginRequest(roundTrip, "project-A", "refresh_project");
  roundTrip = invalidateRequests(oldA.gate);
  const toB = beginRequest(roundTrip, "project-B", "open_project");
  roundTrip = finishRequest(toB.gate, toB.token);
  const backToA = beginRequest(roundTrip, "project-A", "open_project");
  roundTrip = finishRequest(backToA.gate, backToA.token);
  const freshA = beginRequest(roundTrip, "project-A", "refresh_project");
  roundTrip = freshA.gate;
  assert.equal(canApplyCurrentProjectRequest(roundTrip, oldA.token, "project-A", "project-A"), false);
  assert.equal(canApplyCurrentProjectRequest(roundTrip, freshA.token, "project-A", "project-A"), true);

  // StrictMode/unmount duplicate cleanup is idempotent, and old finishes cannot clear a newer gate.
  let cleanup = invalidateRequests(roundTrip);
  const afterFirstCleanup = cleanup.seq;
  cleanup = invalidateRequests(cleanup);
  assert.equal(cleanup.active, null);
  assert.equal(cleanup.seq, afterFirstCleanup + 1);
  assert.equal(canApplyCurrentProjectRequest(cleanup, freshA.token, "project-A", "project-A"), false);
  const remounted = beginRequest(cleanup, "project-A", "refresh_project");
  const staleFinish = finishRequest(remounted.gate, freshA.token);
  assert.equal(staleFinish.active?.token, remounted.token);
  assert.equal(canApplyCurrentProjectRequest(staleFinish, remounted.token, "project-A", "project-A"), true);
  assert.equal(canApplyCurrentProjectRequest(staleFinish, remounted.token, "project-A", "project-A", true), false);
});
