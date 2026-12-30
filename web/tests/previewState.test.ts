import test from "node:test";
import assert from "node:assert/strict";
import {
  PREVIEW_POLL_INTERVAL_MS,
  adaptPreviewStatus,
  createPreviewStore,
  describePreviewEntry,
  parsePreviewStatus,
  playbackFailure,
  previewMediaPath,
  previewPollInterval,
  previewReducer,
  previewView,
  sanitizePreviewMessage,
  shouldPollEntry,
  shouldPollPreview,
  truncateCodePoints,
  type PreviewAction,
  type PreviewState,
  type PreviewStatus,
  type PreviewStore,
} from "../src/previewState.ts";
import {
  summarizeRevisionChanges,
  type RevisionSummaryInput,
} from "../src/revisionSummary.ts";

function apply(store: PreviewStore, ...actions: PreviewAction[]): PreviewStore {
  return actions.reduce((current, action) => previewReducer(current, action), store);
}

function readyStore(key: string, status: PreviewStatus, requestId = 1): PreviewStore {
  return apply(
    createPreviewStore(),
    { type: "select", key },
    { type: "request", key, requestId },
    { type: "resolve", key, requestId, status },
  );
}

function baseRevision(overrides: Partial<RevisionSummaryInput> = {}): RevisionSummaryInput {
  return {
    id: "rev-1",
    number: 1,
    parent: null,
    frames: 75,
    width: 1920,
    height: 1080,
    rate: { num: 25, den: 1 },
    clips: [
      { id: "c1", speed: 1, gain_db: 0, scale: 1, focus_x: 50, focus_y: 50 },
      { id: "c2", speed: 1, gain_db: 0 },
    ],
    mix: { source_gain_db: 0, duck_music: false, cues: [] },
    overlays: [],
    captions: [],
    ...overrides,
  };
}

test("PreviewStatus adapter validates JSON and normalizes errors without throwing", () => {
  for (const state of ["saved", "pending", "generating", "playable"] as const) {
    assert.deepEqual(parsePreviewStatus({ state, extra: true }), { state });
    assert.deepEqual(adaptPreviewStatus({ state }), { state });
  }

  const failure = adaptPreviewStatus({
    state: "failed",
    error: { code: "ffmpeg_exit", message: "FFmpeg 编码失败" },
  });
  assert.deepEqual(failure, {
    state: "failed",
    error: { code: "ffmpeg_exit", message: "FFmpeg 编码失败" },
  });

  // error: null / missing error on Failed falls back to the structured default.
  for (const error of [null, undefined]) {
    const parsed = adaptPreviewStatus({ state: "failed", error });
    assert.equal(parsed.state, "failed");
    assert.deepEqual(parsed.error, { code: "preview_failed", message: "预览生成失败" });
  }
  assert.deepEqual(
    adaptPreviewStatus({ state: "failed", error: { code: "preview_missing" } }).error,
    { code: "preview_missing", message: "预览文件不存在" },
  );

  // Non-failed states never keep an error payload, matching Rust normalization.
  assert.deepEqual(
    parsePreviewStatus({ state: "playable", error: { code: "x", message: "y" } }),
    { state: "playable" },
  );
  // Legacy payloads without error and with unknown extra fields are compatible.
  assert.deepEqual(parsePreviewStatus({ state: "saved" }), { state: "saved" });

  // Missing/unknown states are rejected by the parser and adapted to a retryable failure.
  for (const malformed of [null, undefined, [], "saved", {}, { state: "queued" }, { state: 3 }]) {
    assert.equal(parsePreviewStatus(malformed), null);
    const adapted = adaptPreviewStatus(malformed);
    assert.equal(adapted.state, "failed");
    assert.equal(adapted.error?.code, "invalid_status");
  }
});

function hasLoneSurrogate(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code >= 0xd800 && code <= 0xdbff) {
      const next = value.charCodeAt(index + 1);
      if (!(next >= 0xdc00 && next <= 0xdfff)) return true;
      index += 1;
    } else if (code >= 0xdc00 && code <= 0xdfff) {
      return true;
    }
  }
  return false;
}

test("error messages redact tokens, stay bounded and preserve Chinese text", () => {
  const sanitized = sanitizePreviewMessage(
    "渲染失败：Bearer sk-secret12345678 token=abc123 api_key: hidden-value；请重试",
  );
  assert.match(sanitized, /渲染失败/);
  assert.match(sanitized, /请重试/);
  assert.match(sanitized, /\[已隐藏\]/);
  assert.doesNotMatch(sanitized, /sk-secret12345678|abc123|hidden-value/);
  const long = sanitizePreviewMessage("长".repeat(400));
  assert.equal(long.length, 240);
  assert.ok(long.endsWith("…"));
  assert.equal(sanitizePreviewMessage("  ", "回退"), "回退");
});

test("error sanitizer covers query/JSON credentials, auth schemes and token prefixes", () => {
  const cases: { input: string; secrets: string[]; keeps?: string[] }[] = [
    {
      input: "access_token=abc12345&refresh_token=ref98765&id_token=id123456",
      secrets: ["abc12345", "ref98765", "id123456"],
    },
    {
      input: "Bearer%20abc",
      secrets: ["abc"],
      keeps: ["Bearer"],
    },
    {
      input: "token=Bearer%20abc",
      secrets: ["abc"],
    },
    {
      input: "Authorization: Basic dXNlcjpwYXNz",
      secrets: ["Basic", "dXNlcjpwYXNz"],
      keeps: ["Authorization"],
    },
    {
      input: "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
      secrets: ["Bearer", "eyJhbGciOiJIUzI1NiJ9"],
      keeps: ["Authorization"],
    },
    {
      input: "Authorization: CustomScheme cred-12345",
      secrets: ["CustomScheme", "cred-12345"],
      keeps: ["Authorization"],
    },
    {
      input: 'Authorization: Basic "dXNlcjpwYXNz"',
      secrets: ["Basic", "dXNlcjpwYXNz"],
      keeps: ["Authorization"],
    },
    {
      input: '{"Authorization":"Bearer abc12345"}',
      secrets: ["Bearer", "abc12345"],
      keeps: ["Authorization"],
    },
    {
      input: "token=Bearer%20abc123",
      secrets: ["abc123"],
      keeps: ["token"],
    },
    {
      input: '{"access_token":"json12345","auth":"qwerty123","password":"pass1234"}',
      secrets: ["json12345", "qwerty123", "pass1234"],
    },
    {
      input: "https://example.test/cb?auth=abc12345&key=key98765&api_key=api12345",
      secrets: ["abc12345", "key98765", "api12345"],
      keeps: ["https://example.test/cb"],
    },
    {
      input: "ghp_1234567890abcdef github_pat_11ABCDEF234567 xoxb-1234567890-abc sk-abcdef123456",
      secrets: ["ghp_1234567890abcdef", "github_pat_11ABCDEF234567", "xoxb-1234567890-abc", "sk-abcdef123456"],
    },
    {
      input: "无法打开 /Users/alice/Movies/private.mp4：请重试",
      secrets: ["alice", "private.mp4", "/Users/"],
      keeps: ["无法打开", "请重试"],
    },
    {
      input: "读取 C:\\Users\\alice\\Videos\\secret.mp4 失败",
      secrets: ["alice", "secret.mp4", "C:\\Users"],
      keeps: ["读取", "失败"],
    },
    {
      input: "文件在 ~/Movies/private.mp4 中",
      secrets: ["private.mp4", "~/Movies"],
      keeps: ["文件在", "中"],
    },
  ];
  for (const item of cases) {
    const output = sanitizePreviewMessage(item.input);
    for (const secret of item.secrets) {
      assert.ok(!output.includes(secret), `${secret} leaked in ${output}`);
    }
    for (const keep of item.keeps ?? []) {
      assert.ok(output.includes(keep), `${keep} missing from ${output}`);
    }
  }
  // Normal Chinese diagnostics after key labels must not be swallowed.
  for (const diagnostic of [
    "token: 获取失败",
    "password: 请重试",
    "access_token: 读取失败",
    "Authorization: 获取失败",
    "Bearer 失败",
    "key: 不存在",
  ]) {
    assert.equal(sanitizePreviewMessage(diagnostic), diagnostic);
  }
});

test("sanitizer hides spaced absolute paths completely while preserving diagnostics", () => {
  assert.equal(
    sanitizePreviewMessage("/Volumes/SANDISK ELE/cutline/preview.mp4"),
    "[本地路径]",
  );

  const posix = sanitizePreviewMessage("无法读取 /Users/alice/My Movies/private clip.mp4 请重试");
  assert.match(posix, /无法读取/);
  assert.match(posix, /请重试/);
  assert.match(posix, /\[本地路径\]/);
  for (const leaked of ["alice", "My Movies", "private clip.mp4"]) {
    assert.ok(!posix.includes(leaked), `${leaked} leaked in ${posix}`);
  }

  const windows = sanitizePreviewMessage("读取 C:\\Users\\Alice Smith\\Videos\\a.mp4 请重试");
  assert.match(windows, /读取/);
  assert.match(windows, /请重试/);
  assert.ok(!windows.includes("Alice Smith") && !windows.includes("Videos"));
  assert.ok(!windows.includes("a.mp4"));

  const chineseDir = sanitizePreviewMessage("打开 /Users/alice/我的 视频/片段.mp4 请重试");
  assert.match(chineseDir, /打开/);
  assert.match(chineseDir, /请重试/);
  assert.ok(!chineseDir.includes("我的") && !chineseDir.includes("片段.mp4"));

  assert.equal(
    sanitizePreviewMessage("无法读取 \"/Users/alice/My Movies/private clip.mp4\" 请重试"),
    "无法读取 \"[本地路径]\" 请重试",
  );
  assert.equal(
    sanitizePreviewMessage("file \"C:\\Users\\Alice Smith\\Videos\\a.mp4\" missing"),
    "file \"[本地路径]\" missing",
  );
  assert.equal(
    sanitizePreviewMessage("无法读取 “/Users/alice/My Movies/private clip.mp4” 请重试"),
    "无法读取 “[本地路径]” 请重试",
  );

  // Relative paths are not absolute user paths and must stay legible.
  assert.equal(
    sanitizePreviewMessage("relative/media path/sk-abcdef123456.mp4 无法读取"),
    "relative/media path/sk-abcdef123456.mp4 无法读取",
  );
  assert.equal(
    sanitizePreviewMessage("media/My Movies/private clip.mp4 无法读取"),
    "media/My Movies/private clip.mp4 无法读取",
  );
});

test("sanitizer replaces full Authorization values and nested JSON credentials", () => {
  const digest = sanitizePreviewMessage(
    "Authorization: Digest username=\"Mufasa\", realm=\"test\", nonce=\"abc123nonce\", response=\"deadbeef\"",
  );
  assert.equal(digest, "Authorization: [已隐藏]");
  for (const leaked of ["Mufasa", "realm", "nonce", "abc123nonce", "response", "deadbeef"]) {
    assert.ok(!digest.includes(leaked), `${leaked} leaked in ${digest}`);
  }

  const aws = sanitizePreviewMessage(
    "Authorization: AWS4-HMAC-SHA256 Credential=AKIA1234567890ABCDEF, SignedHeaders=host, Signature=deadbeef",
  );
  assert.equal(aws, "Authorization: [已隐藏]");
  assert.ok(!aws.includes("AKIA1234567890ABCDEF") && !aws.includes("deadbeef"));

  const quoted = sanitizePreviewMessage('Authorization: MyScheme "quoted cred-value"');
  assert.match(quoted, /\[已隐藏\]/);
  assert.ok(!quoted.includes("MyScheme") && !quoted.includes("quoted cred-value"));

  const unbalanced = sanitizePreviewMessage('Authorization: MyScheme "quoted cred-value');
  assert.match(unbalanced, /\[已隐藏\]/);
  assert.ok(!unbalanced.includes("MyScheme") && !unbalanced.includes("quoted cred-value"));

  assert.equal(
    sanitizePreviewMessage("Authorization: Basic dXNlcjpwYXNz；请重试"),
    "Authorization: [已隐藏]；请重试",
  );

  const nested = sanitizePreviewMessage('{"authorization":{"scheme":"Bearer","credentials":"abc12345"}}');
  assert.equal(nested, '{"authorization":"[已隐藏]"}');
  assert.ok(!nested.includes("abc12345") && !nested.includes("Bearer") && !nested.includes("credentials"));
  const parsed = JSON.parse(nested) as { authorization: string };
  assert.equal(parsed.authorization, "[已隐藏]");

  const singular = sanitizePreviewMessage('{"credential":"abc12345","note":"获取失败"}');
  assert.ok(!singular.includes("abc12345"));
  assert.match(singular, /获取失败/);
  assert.equal(JSON.parse(singular).credential, "[已隐藏]");

  const plural = sanitizePreviewMessage('{"credentials":"abc12345"}');
  assert.equal(JSON.parse(plural).credentials, "[已隐藏]");

  // Ordinary diagnostics without credential syntax stay untouched.
  assert.equal(sanitizePreviewMessage("Authorization: denied access"), "Authorization: denied access");
  assert.equal(sanitizePreviewMessage("authorization: denied access"), "authorization: denied access");
  assert.equal(sanitizePreviewMessage("Authorization: 获取失败"), "Authorization: 获取失败");
});

test("Authorization scanning is quote-aware and hides SigV4, lowercase schemes and trailing prose", () => {
  const sigv4 = sanitizePreviewMessage(
    "Authorization: AWS4-HMAC-SHA256 Credential=AKIA1234567890ABCDEF, SignedHeaders=host;x-amz-date, Signature=deadbeef",
  );
  assert.equal(sigv4, "Authorization: [已隐藏]");
  assert.ok(!sigv4.includes("AKIA1234567890ABCDEF") && !sigv4.includes("host;x-amz-date") && !sigv4.includes("deadbeef"));

  const digestSemicolon = sanitizePreviewMessage(
    "Authorization: Digest username=\"Mufasa;secret\", realm=\"test;realm\", nonce=\"abc;def\", response=\"deadbeef\"",
  );
  assert.equal(digestSemicolon, "Authorization: [已隐藏]");
  for (const leaked of ["Mufasa", "secret", "test;realm", "nonce", "deadbeef"]) {
    assert.ok(!digestSemicolon.includes(leaked), `${leaked} leaked in ${digestSemicolon}`);
  }

  assert.equal(
    sanitizePreviewMessage('Authorization: MyScheme "quoted; cred-value"'),
    "Authorization: [已隐藏]",
  );
  assert.equal(sanitizePreviewMessage("Authorization: foo secretvalue"), "Authorization: [已隐藏]");
  assert.equal(
    sanitizePreviewMessage("Authorization: Basic abc12345 failed prose"),
    "Authorization: [已隐藏]",
  );
  assert.equal(sanitizePreviewMessage("Authorization: denied access2"), "Authorization: [已隐藏]");
  assert.equal(
    sanitizePreviewMessage("Authorization: Basic abc12345 failed prose 请重试"),
    "Authorization: [已隐藏] 请重试",
  );
  assert.equal(sanitizePreviewMessage('Authorization: Basic "dXNlcjpwYXNz"'), "Authorization: [已隐藏]");
  assert.equal(sanitizePreviewMessage("Authorization: Bearer 失败"), "Authorization: Bearer 失败");
  assert.equal(sanitizePreviewMessage("Authorization: denied access"), "Authorization: denied access");
  assert.equal(sanitizePreviewMessage("Authorization: 获取失败"), "Authorization: 获取失败");
  assert.equal(sanitizePreviewMessage("Bearer 失败"), "Bearer 失败");
});

test("JSON sanitizer hides sensitive keys of every type and blocks prototype pollution", () => {
  const raw = JSON.stringify({
    access_token: ["a", "b"],
    password: { nested: "x" },
    passwd: [1, 2],
    api_key: { deep: "abc" },
    secret: 12345,
    auth: false,
    token: null,
    normal: { keep: true },
    note: "获取失败",
  });
  const out = sanitizePreviewMessage(raw);
  const parsed = JSON.parse(out) as Record<string, unknown>;
  for (const key of [
    "access_token", "password", "passwd", "api_key", "secret", "auth", "token",
  ]) {
    assert.equal(parsed[key], "[已隐藏]", key);
  }
  assert.deepEqual(parsed.normal, { keep: true });
  assert.equal(parsed.note, "获取失败");

  const scalarRaw = sanitizePreviewMessage('{"password":[1,2],"passwd":42}');
  assert.equal(JSON.parse(scalarRaw).password, "[已隐藏]");
  assert.equal(JSON.parse(scalarRaw).passwd, "[已隐藏]");

  const authRaw = JSON.stringify({
    authorization: ['Digest username="Mufasa"', "Bearer abc12345"],
    refresh_token: true,
    id_token: { x: "y" },
    credentials: { user: "a" },
    normal: [1, true, null, { label: "片段" }],
  });
  const authOut = sanitizePreviewMessage(authRaw);
  const authParsed = JSON.parse(authOut) as Record<string, unknown>;
  for (const key of ["authorization", "refresh_token", "id_token", "credentials"]) {
    assert.equal(authParsed[key], "[已隐藏]", key);
  }
  assert.deepEqual(authParsed.normal, [1, true, null, { label: "片段" }]);
  assert.ok(!authOut.includes("Mufasa") && !authOut.includes("Bearer") && !authOut.includes("abc12345"));

  const hostile = '{"__proto__":{"polluted":true},"constructor":{"prototype":{"hacked":true}},"prototype":{"x":1},"safe":{"ok":true}}';
  const cleaned = sanitizePreviewMessage(hostile);
  const cleanedParsed = JSON.parse(cleaned) as Record<string, unknown>;
  assert.equal(({} as Record<string, unknown>).polluted, undefined);
  assert.equal(({} as Record<string, unknown>).hacked, undefined);
  assert.equal(Object.prototype.hasOwnProperty.call(cleanedParsed, "__proto__"), false);
  assert.deepEqual(cleanedParsed.safe, { ok: true });
});

test("deep JSON sanitization never overflows and the adapter never throws", () => {
  const deepArray = `${"[".repeat(3000)}0${"]".repeat(3000)}`;
  const arrayOut = sanitizePreviewMessage(deepArray);
  assert.equal(typeof arrayOut, "string");
  assert.ok(arrayOut.includes("嵌套过深"));
  assert.ok(Array.from(arrayOut).length <= 240);
  assert.doesNotThrow(() => JSON.parse(arrayOut));

  const deepObject = `${'{"a":'.repeat(5000)}0${"}".repeat(5000)}`;
  const objectOut = sanitizePreviewMessage(deepObject);
  assert.equal(typeof objectOut, "string");
  assert.ok(objectOut.includes("嵌套过深"));
  assert.ok(Array.from(objectOut).length <= 240);
  assert.doesNotThrow(() => JSON.parse(objectOut));

  const status = adaptPreviewStatus({
    state: "failed",
    error: { code: "deep_failure", message: deepArray },
  });
  assert.equal(status.state, "failed");
  assert.equal(status.error?.code, "deep_failure");
  assert.ok((status.error?.message ?? "").includes("嵌套过深"));
  assert.equal(adaptPreviewStatus(deepArray).error?.code, "invalid_status");

  // A long JSON message is truncated as UI text and may no longer be parseable;
  // callers only render it as plain text.
  const longJson = JSON.stringify({ token: "abc12345", note: "长".repeat(300) });
  const truncated = sanitizePreviewMessage(longJson);
  assert.equal(Array.from(truncated).length, 240);
  assert.ok(truncated.endsWith("…"));
  assert.ok(!truncated.includes("abc12345"));
});

test("path sanitizer handles escaped quotes and lowercase/Chinese spaced path components", () => {
  assert.equal(sanitizePreviewMessage("/Users/alice/my disk"), "[本地路径]");
  assert.equal(sanitizePreviewMessage("/Users/alice/我的 视频"), "[本地路径]");
  assert.equal(
    sanitizePreviewMessage("无法读取 /Users/alice/my disk 请重试"),
    "无法读取 [本地路径] 请重试",
  );
  assert.equal(
    sanitizePreviewMessage("无法读取 /Users/alice/我的 视频 请重试"),
    "无法读取 [本地路径] 请重试",
  );
  assert.equal(
    sanitizePreviewMessage("打开 /Users/alice/file.mp4失败"),
    "打开 [本地路径]失败",
  );
  assert.equal(
    sanitizePreviewMessage("打开 /Users/alice/file.mp4，请重试"),
    "打开 [本地路径]，请重试",
  );
  // Escaped quotes inside a quoted path must not end the path early.
  assert.equal(
    sanitizePreviewMessage('无法读取 "/Users/a b/file \\"x\\" y.mp4" 请重试'),
    '无法读取 "[本地路径]" 请重试',
  );
  // Even backslashes do not escape the closing quote.
  assert.equal(
    sanitizePreviewMessage('"/Users/a b/end\\\\" tail'),
    '"[本地路径]" tail',
  );
  assert.equal(sanitizePreviewMessage("文件在 ~/Movies/private.mp4 中"), "文件在 [本地路径] 中");
});

test("nested JSON sensitive keys stay hidden under non-sensitive parents", () => {
  const raw = JSON.stringify({
    outer: { token: ["x", "y"], safe: "ok" },
    list: [{ password: 123 }, { api_key: null }],
    authorization: { credentials: { nested: true } },
  });
  const out = sanitizePreviewMessage(raw);
  const parsed = JSON.parse(out) as {
    outer: { token: string; safe: string };
    list: Array<{ password?: string; api_key?: string }>;
    authorization: string;
  };
  assert.equal(parsed.outer.token, "[已隐藏]");
  assert.equal(parsed.outer.safe, "ok");
  assert.equal(parsed.list[0].password, "[已隐藏]");
  assert.equal(parsed.list[1].api_key, "[已隐藏]");
  assert.equal(parsed.authorization, "[已隐藏]");
  assert.ok(!out.includes("nested") && !out.includes("credentials"));
});

test("sanitizer and adapter never throw on hostile or non-string inputs", () => {
  const throwing = new Proxy({}, {
    get() { throw new Error("getter boom"); },
    ownKeys() { throw new Error("keys boom"); },
  });
  assert.doesNotThrow(() => sanitizePreviewMessage(throwing));
  assert.equal(sanitizePreviewMessage(throwing), "预览生成失败");
  assert.doesNotThrow(() => adaptPreviewStatus(throwing));
  const adapted = adaptPreviewStatus(throwing);
  assert.equal(adapted.state, "failed");
  assert.equal(adapted.error?.code, "invalid_status");
  const throwingError = new Proxy({}, { get() { throw new Error("error boom"); } });
  const failed = adaptPreviewStatus({ state: "failed", error: throwingError });
  assert.equal(failed.state, "failed");
  assert.equal(failed.error?.code, "invalid_status");
  assert.equal(sanitizePreviewMessage(123, "回退信息"), "回退信息");
});

test("path scanner preserves varied Chinese diagnostics after spaced directory paths", () => {
  assert.equal(
    sanitizePreviewMessage("无法读取 /Users/alice/my disk 请检查权限"),
    "无法读取 [本地路径] 请检查权限",
  );
  assert.equal(
    sanitizePreviewMessage("无法读取 /Users/alice/我的 视频 失败"),
    "无法读取 [本地路径] 失败",
  );
  assert.equal(
    sanitizePreviewMessage("错误 /Users/alice/my disk 不存在"),
    "错误 [本地路径] 不存在",
  );
  assert.equal(
    sanitizePreviewMessage("打开 /Users/alice/my disk\n请重试"),
    "打开 [本地路径] 请重试",
  );
  assert.equal(
    sanitizePreviewMessage("/Users/alice/my disk失败"),
    "[本地路径]失败",
  );
});

test("long JSON output is explicitly UI text and safely truncated", () => {
  const longJson = JSON.stringify({
    token: "abc12345",
    message: "很长的中文说明".repeat(80),
  });
  const out = sanitizePreviewMessage(longJson);
  assert.equal(Array.from(out).length, 240);
  assert.ok(out.endsWith("…"));
  assert.ok(!out.includes("abc12345"));
  // Truncated JSON is not required to remain parseable; callers only render it.
  assert.equal(typeof out, "string");
});

test("token prefix redaction does not damage media filenames", () => {
  for (const filename of [
    "clip-sk-abcdef123456.mp4 无法读取",
    "relative/sk-abcdef123456.mp4",
    "sk-abcdef123456.mp4",
    "media/clip-sk-abcdef123456.mp4",
  ]) {
    assert.equal(sanitizePreviewMessage(filename), filename);
  }
  assert.equal(sanitizePreviewMessage("clip-sk-abcdef123456.mp4 无法读取"), "clip-sk-abcdef123456.mp4 无法读取");
  assert.equal(sanitizePreviewMessage("令牌 sk-abcdef123456"), "令牌 [已隐藏]");
  assert.equal(sanitizePreviewMessage("sk-abcdef123456"), "[已隐藏]");
  assert.equal(sanitizePreviewMessage("clip-sk-abcdef123456.mp4"), "clip-sk-abcdef123456.mp4");
});

test("truncation is code-point safe and never splits surrogate pairs", () => {
  const emoji = "😀".repeat(400);
  const truncated = sanitizePreviewMessage(emoji);
  assert.equal(Array.from(truncated).length, 240);
  assert.ok(truncated.endsWith("…"));
  assert.equal(hasLoneSurrogate(truncated), false);
  assert.equal(hasLoneSurrogate(truncateCodePoints("😀😀😀", 2)), false);
  assert.equal(truncateCodePoints("😀😀😀", 2), "😀…");
  assert.equal(truncateCodePoints("短文本", 10), "短文本");
});

test("Saved/Pending/Generating/Playable/Failed map to explicit Chinese UI states", () => {
  const saved = previewView(readyStore("v1", { state: "saved" }), "v1");
  assert.equal(saved.kind, "saved");
  assert.equal(saved.label, "待生成");
  assert.match(saved.title, /已保存/);
  assert.match(saved.title, /尚未生成预览/);
  assert.equal(saved.showPlayer, false);
  assert.equal(saved.canRefresh, true);
  assert.equal(saved.canRetry, false);
  assert.equal(saved.autoPoll, false);

  const pending = previewView(readyStore("v1", { state: "pending" }), "v1");
  assert.equal(pending.kind, "pending");
  assert.equal(pending.label, "待生成");
  assert.equal(pending.autoPoll, true);
  assert.equal(pending.canRefresh, true);
  assert.equal(pending.showPlayer, false);

  const generating = previewView(readyStore("v1", { state: "generating" }), "v1");
  assert.equal(generating.kind, "generating");
  assert.equal(generating.label, "生成中");
  assert.equal(generating.autoPoll, true);
  assert.equal(generating.showPlayer, false);

  const playable = previewView(readyStore("v1", { state: "playable" }), "v1");
  assert.equal(playable.kind, "playable");
  assert.equal(playable.label, "可播放");
  assert.equal(playable.showPlayer, true);
  assert.equal(playable.autoPoll, false);
  assert.equal(playable.canRetry, false);

  const failedStore = readyStore("v1", {
    state: "failed",
    error: { code: "render_failed", message: "合成失败" },
  });
  const failed = previewView(failedStore, "v1");
  assert.equal(failed.kind, "failed");
  assert.equal(failed.label, "生成失败");
  assert.equal(failed.title, "预览生成失败");
  assert.equal(failed.errorCode, "render_failed");
  assert.equal(failed.errorMessage, "合成失败");
  assert.equal(failed.canRetry, true);
  assert.equal(failed.showPlayer, false);
  assert.equal(failed.autoPoll, false);
  assert.match(failed.description, /重试/);
  assert.match(failed.description, /不会自动创建生成任务/);

  const missing = previewView(readyStore("v1", {
    state: "failed",
    error: { code: "preview_missing", message: "预览文件不存在" },
  }), "v1");
  assert.equal(missing.kind, "failed");
  assert.equal(missing.title, "预览文件缺失");
  assert.equal(missing.errorCode, "preview_missing");
  assert.equal(missing.canRetry, true);

  const loading = previewView(createPreviewStore(), "v1");
  assert.equal(loading.kind, "loading");
  assert.equal(loading.busy, true);
  assert.equal(loading.showPlayer, false);
});

test("invalid_status has a full retryable UI state and recovers after retry", () => {
  const adapted = adaptPreviewStatus({ state: "bogus" });
  assert.equal(adapted.state, "failed");
  assert.equal(adapted.error?.code, "invalid_status");

  let store = readyStore("v1", adapted);
  let view = previewView(store, "v1");
  assert.equal(view.kind, "failed");
  assert.equal(view.label, "状态异常");
  assert.equal(view.title, "无法识别预览状态");
  assert.equal(view.errorCode, "invalid_status");
  assert.match(view.errorMessage ?? "", /无法识别/);
  assert.equal(view.showPlayer, false);
  assert.equal(view.canRetry, true);
  assert.equal(view.autoPoll, false);
  assert.equal(view.actionLabel, "重试读取");
  assert.match(view.description, /重试/);

  store = apply(store, { type: "request", key: "v1", requestId: 2 });
  view = previewView(store, "v1");
  assert.equal(view.busy, true);
  assert.equal(view.errorCode, "invalid_status");
  assert.equal(view.canRetry, true);

  store = apply(store, {
    type: "resolve",
    key: "v1",
    requestId: 2,
    status: { state: "playable" },
  });
  view = previewView(store, "v1");
  assert.equal(view.kind, "playable");
  assert.equal(view.showPlayer, true);
});

test("reducer transitions Saved -> Pending -> Generating -> Playable and Failed retry", () => {
  let store = apply(createPreviewStore(), { type: "select", key: "v1" });
  store = apply(store, { type: "request", key: "v1", requestId: 1 });
  assert.equal(describePreviewEntry(store.entries.v1).kind, "loading");
  store = apply(store, { type: "resolve", key: "v1", requestId: 1, status: { state: "saved" } });
  assert.equal(previewView(store, "v1").kind, "saved");

  store = apply(store,
    { type: "request", key: "v1", requestId: 2 },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "pending" } });
  assert.equal(previewView(store, "v1").kind, "pending");
  assert.equal(previewView(store, "v1").autoPoll, true);

  store = apply(store,
    { type: "request", key: "v1", requestId: 3 },
    { type: "resolve", key: "v1", requestId: 3, status: { state: "generating" } });
  assert.equal(previewView(store, "v1").kind, "generating");

  store = apply(store,
    { type: "request", key: "v1", requestId: 4 },
    { type: "resolve", key: "v1", requestId: 4, status: { state: "playable" } });
  assert.equal(previewView(store, "v1").showPlayer, true);

  store = apply(store,
    { type: "request", key: "v1", requestId: 5 },
    { type: "resolve", key: "v1", requestId: 5, status: { state: "failed", error: { code: "ffmpeg_exit", message: "编码失败" } } });
  assert.equal(previewView(store, "v1").kind, "failed");
  assert.equal(previewView(store, "v1").canRetry, true);

  // Retry keeps the failed status visible while busy, then accepts a newer state.
  store = apply(store, { type: "request", key: "v1", requestId: 6 });
  assert.equal(store.entries.v1.status?.state, "failed");
  assert.equal(store.entries.v1.loading, true);
  store = apply(store, { type: "resolve", key: "v1", requestId: 6, status: { state: "pending" } });
  assert.equal(previewView(store, "v1").kind, "pending");
  assert.equal(store.entries.v1.loading, false);

  // A malformed resolve payload is adapted to a retryable invalid_status failure.
  store = apply(store,
    { type: "request", key: "v1", requestId: 7 },
    { type: "resolve", key: "v1", requestId: 7, status: { state: "unknown" } as unknown as PreviewStatus });
  assert.equal(store.entries.v1.status?.state, "failed");
  assert.equal(previewView(store, "v1").errorCode, "invalid_status");
});

test("late v1 response or error after switching to v2 never pollutes v2", () => {
  let store = apply(createPreviewStore(),
    { type: "select", key: "v1" },
    { type: "request", key: "v1", requestId: 1 },
    { type: "select", key: "v2" },
    { type: "request", key: "v2", requestId: 2 },
    { type: "resolve", key: "v2", requestId: 2, status: { state: "playable" } });
  assert.equal(store.activeKey, "v2");
  assert.equal(previewView(store, store.activeKey).kind, "playable");
  const v2Before = store.entries.v2;

  // v1 finishes late with a failure and then a late error; v2 stays Playable.
  store = apply(store,
    { type: "resolve", key: "v1", requestId: 1, status: { state: "failed", error: { code: "v1_late", message: "v1 晚到" } } },
    { type: "reject", key: "v1", requestId: 1, message: "late error" });
  assert.equal(store.activeKey, "v2");
  assert.equal(previewView(store, "v2").kind, "playable");
  assert.equal(previewView(store, "v2").showPlayer, true);
  assert.deepEqual(store.entries.v2, v2Before);
  assert.equal(store.entries.v2.fetchError, null);
  assert.equal(store.entries.v2.status?.state, "playable");

  // Switching back to v1 shows v1's own state (not v2's), then refetches cleanly.
  store = apply(store, { type: "select", key: "v1" });
  assert.equal(previewView(store, store.activeKey).kind, "failed");
  assert.equal(previewView(store, "v1").errorCode, "v1_late");
  store = apply(store,
    { type: "request", key: "v1", requestId: 3 },
    { type: "resolve", key: "v1", requestId: 3, status: { state: "playable" } });
  assert.equal(previewView(store, "v1").kind, "playable");
  assert.equal(previewView(store, "v2").kind, "playable");

  // A late v1 success cannot overwrite v2's Failed state either.
  let second = apply(createPreviewStore(),
    { type: "select", key: "v1" },
    { type: "request", key: "v1", requestId: 1 },
    { type: "select", key: "v2" },
    { type: "request", key: "v2", requestId: 2 },
    { type: "resolve", key: "v2", requestId: 2, status: { state: "failed", error: { code: "render_failed", message: "v2 失败" } } });
  second = apply(second,
    { type: "resolve", key: "v1", requestId: 1, status: { state: "playable" } });
  assert.equal(second.activeKey, "v2");
  assert.equal(previewView(second, "v2").kind, "failed");
  assert.equal(previewView(second, "v2").errorCode, "render_failed");
});

test("same-key out-of-order responses and stale requests are ignored", () => {
  let store = apply(createPreviewStore(),
    { type: "select", key: "v1" },
    { type: "request", key: "v1", requestId: 1 },
    { type: "request", key: "v1", requestId: 2 });
  assert.equal(store.entries.v1.requestId, 2);

  // Newer response (Failed) arrives before the older request (Playable).
  store = apply(store,
    { type: "resolve", key: "v1", requestId: 2, status: { state: "failed", error: { code: "render_failed", message: "失败" } } },
    { type: "resolve", key: "v1", requestId: 1, status: { state: "playable" } },
    { type: "reject", key: "v1", requestId: 1, message: "late error" });
  assert.equal(previewView(store, "v1").kind, "failed");
  assert.equal(previewView(store, "v1").errorCode, "render_failed");
  assert.equal(store.entries.v1.loading, false);
  assert.equal(store.entries.v1.fetchError, null);

  // A newer success wins; late older failure/error cannot overwrite it.
  store = apply(store,
    { type: "request", key: "v1", requestId: 3 },
    { type: "resolve", key: "v1", requestId: 3, status: { state: "playable" } },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "generating" } },
    { type: "reject", key: "v1", requestId: 2, message: "password=secret" });
  assert.equal(previewView(store, "v1").kind, "playable");
  assert.equal(store.entries.v1.requestId, 3);
  assert.equal(store.entries.v1.fetchError, null);

  // Starting an older request id after a newer one is a no-op.
  store = apply(store, { type: "request", key: "v1", requestId: 2 });
  assert.equal(store.entries.v1.requestId, 3);
  assert.equal(store.entries.v1.loading, false);
});

test("load errors are retryable and sanitized; polling stops on errors", () => {
  let store = apply(createPreviewStore(),
    { type: "select", key: "v1" },
    { type: "request", key: "v1", requestId: 1 },
    { type: "reject", key: "v1", requestId: 1, message: "Bearer sk-hidden12345678 无法连接" });
  const view = previewView(store, "v1");
  assert.equal(view.kind, "load_error");
  assert.equal(view.canRetry, true);
  assert.equal(view.showPlayer, false);
  assert.match(view.fetchError ?? "", /\[已隐藏\]/);
  assert.doesNotMatch(view.fetchError ?? "", /sk-hidden12345678/);
  assert.equal(shouldPollEntry(store.entries.v1), false);

  store = apply(store,
    { type: "request", key: "v1", requestId: 2 },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "generating" } },
    { type: "reject", key: "v1", requestId: 2, message: "timeout" });
  const pendingWithError = previewView(store, "v1");
  assert.equal(pendingWithError.kind, "generating");
  assert.equal(pendingWithError.fetchError, "timeout");
  assert.equal(pendingWithError.canRetry, true);
  assert.equal(pendingWithError.autoPoll, false);
  assert.equal(shouldPollEntry(store.entries.v1), false);
});

test("playback hints distinguish Linux WebKit decoder errors and interrupted transfers", () => {
  const webkit = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 Safari/605.1.15";
  assert.match(playbackFailure(4, webkit), /GStreamer/);
  assert.match(playbackFailure(3, webkit), /libav/);
  assert.match(playbackFailure(2, webkit), /连接中断/);
  assert.doesNotMatch(playbackFailure(4, webkit + " Chrome/140"), /GStreamer/);
  assert.doesNotMatch(playbackFailure(4, "Macintosh AppleWebKit"), /GStreamer/);
});

test("video load failure offers a retry without assuming a missing file", () => {
  let store = readyStore("v1", { state: "playable" });
  store = apply(store, { type: "video_error", key: "v1", token: 0, message: "404" });
  let view = previewView(store, "v1");
  assert.equal(view.kind, "video_error");
  assert.equal(view.label, "播放失败");
  assert.equal(view.showPlayer, false);
  assert.equal(view.canRetry, true);
  assert.equal(view.errorCode, "video_load_failed");
  assert.equal(view.autoPoll, false);

  // A stale token or an error for another key cannot change v1.
  store = apply(store, { type: "video_error", key: "v1", token: 9, message: "old" });
  assert.equal(store.entries.v1.videoError, "404");
  store = apply(store, { type: "video_error", key: "v2", token: 0, message: "other" });
  assert.equal(previewView(store, "v2").kind, "loading");

  // Retry re-checks status; a fresh Playable clears the error and bumps reloadToken.
  store = apply(store,
    { type: "request", key: "v1", requestId: 2 },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "playable" } });
  view = previewView(store, "v1");
  assert.equal(view.kind, "playable");
  assert.equal(store.entries.v1.videoError, null);
  assert.equal(store.entries.v1.reloadToken, 1);

  // If the re-check returns Failed, it replaces Playable; old video errors are ignored.
  let failed = readyStore("v1", { state: "playable" });
  failed = apply(failed,
    { type: "video_error", key: "v1", token: 0, message: "404" },
    { type: "request", key: "v1", requestId: 2 },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "failed", error: { code: "preview_missing", message: "预览文件不存在" } } },
    { type: "video_error", key: "v1", token: 0, message: "late video error" });
  assert.equal(previewView(failed, "v1").kind, "failed");
  assert.equal(previewView(failed, "v1").errorCode, "preview_missing");
  assert.equal(failed.entries.v1.videoError, null);
});

test("recovered Playable bumps reloadToken and monitor media URL cache-busts", () => {
  assert.equal(previewMediaPath("/api/projects/p/versions/v/video", 0), "/api/projects/p/versions/v/video");
  assert.equal(previewMediaPath("/api/projects/p/versions/v/video", 2), "/api/projects/p/versions/v/video?reload=2");
  assert.equal(previewMediaPath("/api/projects/p/versions/v/video?download=true", 1), "/api/projects/p/versions/v/video?download=true&reload=1");
  assert.equal(previewMediaPath("/api/projects/p/versions/v/video", -1), "/api/projects/p/versions/v/video");
  assert.equal(previewMediaPath("/api/projects/p/versions/v/video", Number.NaN), "/api/projects/p/versions/v/video");

  let store = readyStore("v1", { state: "playable" });
  assert.equal(store.entries.v1.reloadToken, 0);
  store = apply(store,
    { type: "request", key: "v1", requestId: 2 },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "failed", error: { code: "preview_missing", message: "预览文件不存在" } } },
    { type: "request", key: "v1", requestId: 3 },
    { type: "resolve", key: "v1", requestId: 3, status: { state: "playable" } });
  assert.equal(previewView(store, "v1").kind, "playable");
  assert.equal(store.entries.v1.reloadToken, 1);
  assert.equal(previewMediaPath("/video", store.entries.v1.reloadToken), "/video?reload=1");

  // A repeated Playable refresh keeps the URL stable and avoids remount churn.
  store = apply(store,
    { type: "request", key: "v1", requestId: 4 },
    { type: "resolve", key: "v1", requestId: 4, status: { state: "playable" } });
  assert.equal(store.entries.v1.reloadToken, 1);

  // Pending/Generating -> Playable also gets a fresh token for the first playback.
  let generated = readyStore("v1", { state: "generating" }, 1);
  assert.equal(generated.entries.v1.reloadToken, 0);
  generated = apply(generated,
    { type: "request", key: "v1", requestId: 2 },
    { type: "resolve", key: "v1", requestId: 2, status: { state: "playable" } });
  assert.equal(generated.entries.v1.reloadToken, 1);
});

test("polling runs only for Pending/Generating entries without in-flight or failed requests", () => {
  for (const state of ["saved", "playable", "failed"] as PreviewState[]) {
    assert.equal(previewPollInterval({ state }), null);
    assert.equal(shouldPollPreview({ state }), false);
  }
  for (const state of ["pending", "generating"] as PreviewState[]) {
    assert.equal(previewPollInterval({ state }), PREVIEW_POLL_INTERVAL_MS);
    assert.equal(shouldPollPreview({ state }), true);
  }
  assert.equal(previewPollInterval(null), null);
  assert.equal(
    previewPollInterval({ state: "pending" }, { loading: true, fetchError: null }),
    null,
  );
  assert.equal(
    previewPollInterval({ state: "generating" }, { loading: false, fetchError: "offline" }),
    null,
  );

  const pending = readyStore("v1", { state: "pending" });
  assert.equal(shouldPollEntry(pending.entries.v1), true);
  assert.equal(describePreviewEntry(pending.entries.v1).autoPoll, true);
  const loading = previewReducer(pending, { type: "request", key: "v1", requestId: 2 });
  assert.equal(shouldPollEntry(loading.entries.v1), false);
  assert.equal(describePreviewEntry(loading.entries.v1).autoPoll, false);
});

test("revision summary handles empty, first version, unchanged and changed cases", () => {
  const empty = summarizeRevisionChanges([], undefined);
  assert.equal(empty.status, "empty");
  assert.match(empty.note, /尚无剪辑版本/);
  assert.deepEqual(empty.items, []);

  const first = summarizeRevisionChanges([baseRevision()], baseRevision());
  assert.equal(first.status, "first");
  assert.equal(first.heading, "第 1 版");
  assert.match(first.note, /首个版本/);
  assert.match(first.note, /暂无上一版/);
  assert.match(first.items[0], /当前版本：75 帧（3\.00 秒）/);

  const parent = baseRevision();
  const same = summarizeRevisionChanges([parent, { ...parent, id: "rev-2", number: 2, parent: "rev-1" }],
    { ...parent, id: "rev-2", number: 2, parent: "rev-1" });
  assert.equal(same.status, "unchanged");
  assert.equal(same.heading, "第 2 版相对第 1 版");
  assert.match(same.note, /与上一版一致/);
  assert.match(same.note, /未检测到/);
  assert.deepEqual(same.items, []);

  const current: RevisionSummaryInput = {
    ...parent,
    id: "rev-2",
    number: 2,
    parent: "rev-1",
    frames: 50,
    width: 1080,
    height: 1920,
    clips: [{ id: "c1", speed: 2, gain_db: -3, scale: 1.2, focus_x: 50, focus_y: 50 }],
    captions: [
      { id: "cap1", text: "改过的字幕" },
      { id: "cap2", text: "新增字幕" },
    ],
    overlays: [{ id: "o1" }],
    mix: { source_gain_db: -6, duck_music: true, cues: [{ role: "music" }] },
  };
  const parentWithCaption: RevisionSummaryInput = {
    ...parent,
    captions: [{ id: "cap1", text: "旧字幕" }],
  };
  const changed = summarizeRevisionChanges(
    [parentWithCaption, current],
    current,
    "把开头删短一点",
  );
  assert.equal(changed.status, "changed");
  assert.equal(changed.heading, "第 2 版相对第 1 版");
  assert.equal(changed.instruction, "把开头删短一点");
  const text = changed.items.join("\n");
  assert.match(text, /时长：75 → 50 帧（3\.00 秒 → 2\.00 秒，缩短 1\.00 秒）/);
  assert.match(text, /画幅：1920×1080 → 1080×1920/);
  assert.match(text, /片段：2 → 1（减少 1 个）/);
  assert.match(text, /片段速度：1 处调整/);
  assert.match(text, /片段音量：1 处调整/);
  assert.match(text, /画面构图\/转场：1 处调整/);
  assert.match(text, /字幕：1 → 2（新增 1 条）/);
  assert.match(text, /字幕内容：1 条调整/);
  assert.match(text, /叠画：0 → 1（新增 1 个）/);
  assert.match(text, /混音片段：0 → 1（新增 1 段）/);
  assert.match(text, /原声音量：0 dB → -6 dB/);
  assert.match(text, /自动压低音乐：关闭 → 开启/);

  const missing = summarizeRevisionChanges([], { ...current, parent: "missing" });
  assert.equal(missing.status, "missing_parent");
  assert.match(missing.note, /未找到上一版记录/);
});

test("revision summary fallback parent, long Chinese text, escaping and sparse data", () => {
  const previous = baseRevision({ id: "rev-1", number: 1 });
  const current = baseRevision({ id: "rev-2", number: 2, parent: null, frames: 50 });
  const fallback = summarizeRevisionChanges([previous, current], current);
  assert.equal(fallback.status, "changed");
  assert.equal(fallback.parentNumber, 1);
  assert.match(fallback.heading, /第 2 版相对第 1 版/);

  const longChinese = "请保留这一段完整的中文旁白并且只缩短开头停顿".repeat(20);
  const malicious = `${longChinese}<img src=x onerror=alert(1)>`;
  const longSummary = summarizeRevisionChanges([previous, current], current, malicious);
  assert.ok(longSummary.instruction);
  assert.equal(longSummary.instruction.length, 160);
  assert.ok(longSummary.instruction.endsWith("…"));
  assert.match(longSummary.instruction, /请保留这一段完整的中文旁白/);
  assert.ok(longSummary.items.every((item) => !item.includes("<img")));
  assert.deepEqual(
    summarizeRevisionChanges([previous, current], current, malicious),
    longSummary,
  );

  const shortMalicious = summarizeRevisionChanges([previous], previous, "<script>alert(1)</script>");
  assert.equal(shortMalicious.instruction, "<script>alert(1)</script>");

  const longVideo = baseRevision({ frames: 7500 });
  const longVideoSummary = summarizeRevisionChanges([longVideo], longVideo);
  assert.match(longVideoSummary.items[0], /5 分 0\.0 秒/);

  const sparseParent: RevisionSummaryInput = { id: "a", number: 1, frames: 25 };
  const sparseCurrent: RevisionSummaryInput = { id: "b", number: 2, parent: "a", frames: 25 };
  const sparse = summarizeRevisionChanges([sparseParent, sparseCurrent], sparseCurrent);
  assert.equal(sparse.status, "unchanged");
});

test("revision summary detects clip/overlay/cue edits even when counts stay equal", () => {
  const parent: RevisionSummaryInput = {
    ...baseRevision(),
    clips: [{ id: "c1", asset_id: "a1", in_frame: 0, out_frame: 50, start_frame: 0 }],
    overlays: [{ id: "o1", start_frame: 0, end_frame: 25, mode: "full" }],
    captions: [{ id: "cap1", text: "旧字幕" }],
    mix: { source_gain_db: 0, duck_music: false, cues: [{ role: "music", sound_id: "s1", at_ms: 0, duration_ms: 1000, gain_db: 0 }] },
  };
  const current: RevisionSummaryInput = {
    ...parent,
    id: "rev-2",
    number: 2,
    parent: "rev-1",
    clips: [{ id: "c1", asset_id: "a1", in_frame: 5, out_frame: 50, start_frame: 0 }],
    overlays: [{ id: "o1", start_frame: 0, end_frame: 25, mode: "pip" }],
    captions: [{ id: "cap1", text: "新字幕" }],
    mix: { source_gain_db: 0, duck_music: false, cues: [{ role: "music", sound_id: "s1", at_ms: 0, duration_ms: 1000, gain_db: -3 }] },
  };
  const summary = summarizeRevisionChanges([parent, current], current);
  assert.equal(summary.status, "changed");
  const text = summary.items.join("\n");
  assert.match(text, /片段编排：1 处调整/);
  assert.match(text, /叠画参数：1 处调整/);
  assert.match(text, /混音参数：1 段调整/);
  assert.match(text, /字幕内容：1 条调整/);
});

test("revision summary detects caption start, end, both and transcript_asset changes", () => {
  const parent = baseRevision({
    clips: [],
    captions: [{
      id: "cap1",
      start_frame: 0,
      end_frame: 25,
      text: "同一句字幕",
      transcript_asset: "asset-1",
    }],
  });
  const withCaption = (caption: RevisionSummaryInput["captions"]): RevisionSummaryInput => ({
    ...parent,
    id: "rev-2",
    number: 2,
    parent: "rev-1",
    captions: caption,
  });

  const startOnly = summarizeRevisionChanges(
    [parent, withCaption([{ id: "cap1", start_frame: 5, end_frame: 25, text: "同一句字幕", transcript_asset: "asset-1" }])],
    withCaption([{ id: "cap1", start_frame: 5, end_frame: 25, text: "同一句字幕", transcript_asset: "asset-1" }]),
  );
  assert.equal(startOnly.status, "changed");
  assert.match(startOnly.items.join("\n"), /字幕时间：1 条调整/);
  assert.doesNotMatch(startOnly.items.join("\n"), /字幕内容|字幕来源/);

  const endOnlyCaption = [{ id: "cap1", start_frame: 0, end_frame: 30, text: "同一句字幕", transcript_asset: "asset-1" }];
  const endOnly = summarizeRevisionChanges([parent, withCaption(endOnlyCaption)], withCaption(endOnlyCaption));
  assert.equal(endOnly.status, "changed");
  assert.match(endOnly.items.join("\n"), /字幕时间：1 条调整/);
  assert.doesNotMatch(endOnly.items.join("\n"), /字幕内容|字幕来源/);

  const bothCaption = [{ id: "cap1", start_frame: 5, end_frame: 30, text: "同一句字幕", transcript_asset: "asset-1" }];
  const both = summarizeRevisionChanges([parent, withCaption(bothCaption)], withCaption(bothCaption));
  assert.equal(both.status, "changed");
  assert.match(both.items.join("\n"), /字幕时间：1 条调整/);

  const sourceCaption = [{ id: "cap1", start_frame: 0, end_frame: 25, text: "同一句字幕", transcript_asset: "asset-2" }];
  const source = summarizeRevisionChanges([parent, withCaption(sourceCaption)], withCaption(sourceCaption));
  assert.equal(source.status, "changed");
  assert.match(source.items.join("\n"), /字幕来源：1 条调整/);
  assert.doesNotMatch(source.items.join("\n"), /字幕时间|字幕内容/);

  const unchangedCaption = [{ id: "cap1", start_frame: 0, end_frame: 25, text: "同一句字幕", transcript_asset: "asset-1" }];
  const unchanged = summarizeRevisionChanges([parent, withCaption(unchangedCaption)], withCaption(unchangedCaption));
  assert.equal(unchanged.status, "unchanged");

  // Without ids, equal-length caption lists still compare by index.
  const legacyParent = { ...parent, captions: [{ start_frame: 0, end_frame: 25, text: "旧" }] };
  const legacyCurrent = { ...parent, id: "rev-2", number: 2, parent: "rev-1", captions: [{ start_frame: 2, end_frame: 25, text: "旧" }] };
  const legacy = summarizeRevisionChanges([legacyParent, legacyCurrent], legacyCurrent);
  assert.equal(legacy.status, "changed");
  assert.match(legacy.items.join("\n"), /字幕时间：1 条调整/);
});

test("revision summary tolerates malformed array elements and self-referencing parents", () => {
  const parent = baseRevision();
  const malformed = {
    ...parent,
    id: "rev-2",
    number: 2,
    parent: "rev-1",
    clips: [null, "bad", 42, { id: "c1", speed: 1, gain_db: 0 }, { id: "c2" }],
    captions: [null, undefined, "x", { id: "cap1", text: "ok", start_frame: 0, end_frame: 25 }],
    overlays: [null, [], "x", { id: "o1" }],
    mix: { source_gain_db: 0, duck_music: false, cues: [null, 123, { role: "music" }] },
  } as unknown as RevisionSummaryInput;
  const summary = summarizeRevisionChanges([parent, malformed], malformed);
  assert.equal(summary.status, "changed");

  const first = summarizeRevisionChanges(
    [malformed],
    { ...malformed, id: "first", number: 1, parent: null },
  );
  assert.equal(first.status, "first");
  assert.match(first.items[0], /2 个片段/);
  assert.match(first.items[0], /1 条字幕/);
  assert.match(first.items[0], /1 个叠画/);
  assert.match(first.items[0], /1 段混音/);

  const self = { ...baseRevision(), id: "rev-2", number: 2, parent: "rev-2", frames: 50 };
  const fallback = summarizeRevisionChanges([parent, self], self);
  assert.equal(fallback.status, "changed");
  assert.equal(fallback.heading, "第 2 版相对第 1 版");
  assert.equal(fallback.parentNumber, 1);
  assert.match(fallback.items.join("\n"), /缩短 1\.00 秒/);

  const orphan = summarizeRevisionChanges([self], self);
  assert.equal(orphan.status, "missing_parent");
  assert.equal(orphan.heading, "第 2 版");
  assert.match(orphan.note, /未找到上一版/);
  assert.ok(!orphan.heading.includes("相对第 2 版"));
});

test("revision summary truncates long emoji instructions without lone surrogates", () => {
  const parent = baseRevision();
  const instruction = "😀".repeat(300);
  const summary = summarizeRevisionChanges([parent], parent, instruction);
  assert.ok(summary.instruction);
  assert.equal(Array.from(summary.instruction).length, 160);
  assert.ok(summary.instruction.endsWith("…"));
  assert.equal(hasLoneSurrogate(summary.instruction), false);
});

test("revision summary reports mix role composition changes with equal cue counts", () => {
  const parent = baseRevision({ mix: { cues: [{ role: "music" }] } });
  const current = baseRevision({
    id: "rev-2",
    number: 2,
    parent: "rev-1",
    mix: { cues: [{ role: "effect" }] },
  });
  const summary = summarizeRevisionChanges([parent, current], current);
  assert.equal(summary.status, "changed");
  assert.match(summary.items.join("\n"), /混音构成：音乐 1 → 0、音效 0 → 1/);
});
