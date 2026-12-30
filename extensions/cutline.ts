import { StringEnum } from "@earendil-works/pi-ai";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type } from "typebox";

type ContentBlock =
	| { type: "text"; text: string }
	| { type: "image"; data: string; mimeType: string };

interface ToolResponse {
	ok: boolean;
	summary?: string;
	content?: ContentBlock[];
	error?: string;
	code?: string;
	retryable?: boolean;
	details?: Record<string, unknown>;
	commit?: Record<string, unknown>;
}

const idRef = (description = "Short alias (a1, c1, ov1, cap1, s1, img1, v1, current) or UUID.") =>
	Type.String({ description });
const frame = (description?: string) => Type.Integer({ minimum: 0, ...(description ? { description } : {}) });
const posFrame = (description?: string) => Type.Integer({ minimum: 1, ...(description ? { description } : {}) });
const spanSchema = Type.Object({ start_frame: frame(), end_frame: posFrame() }, { additionalProperties: false });
const transitionSchema = Type.Object(
	{
		kind: StringEnum(["fade", "dissolve", "wipe_left", "wipe_right", "slide_up"] as const),
		duration_frames: Type.Integer({ minimum: 1, maximum: 240 }),
	},
	{ additionalProperties: false },
);

const overlaySourceSchema = Type.Union([
	Type.Object({ kind: StringEnum(["asset"] as const), id: idRef("Video asset alias e.g. a2"), in_frame: Type.Optional(frame()) }, { additionalProperties: false }),
	Type.Object({ kind: StringEnum(["image"] as const), id: idRef("Artwork alias e.g. img1") }, { additionalProperties: false }),
]);

const operationSchema = Type.Union([
	Type.Object({
		op: StringEnum(["append"] as const),
		asset_id: idRef("a1..aN"),
		in_frame: frame(),
		out_frame: posFrame(),
		scale: Type.Optional(Type.Number({ minimum: 1, maximum: 3 })),
		focus_x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		focus_y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		speed: Type.Optional(Type.Number({ minimum: 0.25, maximum: 4 })),
		gain_db: Type.Optional(Type.Number({ minimum: -96, maximum: 18 })),
		transition_in: Type.Optional(transitionSchema),
	}, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["trim_start", "trim_end"] as const), clip_id: idRef("c1..cN"), frames: posFrame() }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["move"] as const), clip_id: idRef("c1..cN"), after_clip_id: Type.Union([idRef(), Type.Null()]) }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["remove"] as const), clip_id: idRef("c1..cN") }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["remove_range", "keep_range"] as const), start_frame: frame(), end_frame: posFrame() }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["remove_ranges", "keep_ranges"] as const), ranges: Type.Array(spanSchema, { minItems: 1 }) }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["split"] as const), frame: posFrame() }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["splits"] as const), frames: Type.Array(posFrame(), { minItems: 1 }) }, { additionalProperties: false }),
	Type.Object({
		op: StringEnum(["set_clip"] as const),
		clip_id: idRef("c1..cN"),
		scale: Type.Optional(Type.Number({ minimum: 1, maximum: 3 })),
		focus_x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		focus_y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		speed: Type.Optional(Type.Number({ minimum: 0.25, maximum: 4 })),
		gain_db: Type.Optional(Type.Number({ minimum: -96, maximum: 18 })),
		transition_in: Type.Optional(transitionSchema),
		clear_transition: Type.Optional(Type.Boolean()),
	}, { additionalProperties: false }),
]);

const overlayOpSchema = Type.Union([
	Type.Object({
		op: StringEnum(["add"] as const),
		track: Type.Optional(Type.Integer({ minimum: 1, maximum: 32, description: "Upper track index (1=Track 2, 2=Track 3...)." })),
		source: overlaySourceSchema,
		start_frame: frame(),
		end_frame: posFrame(),
		mode: Type.Optional(StringEnum(["full", "pip", "split_left", "split_right", "split_top", "split_bottom"] as const)),
		x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		width_pct: Type.Optional(Type.Integer({ minimum: 5, maximum: 100 })),
		opacity: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		fade_frames: Type.Optional(frame()),
		scale: Type.Optional(Type.Number({ minimum: 1, maximum: 3 })),
		focus_x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		focus_y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		speed: Type.Optional(Type.Number({ minimum: 0.25, maximum: 4 })),
		gain_db: Type.Optional(Type.Number({ minimum: -96, maximum: 18, description: "Default -96 (muted); set 0 or -6 to mix upper-track audio." })),
	}, { additionalProperties: false }),
	Type.Object({
		op: StringEnum(["patch"] as const),
		id: idRef("ov1..ovN"),
		track: Type.Optional(Type.Integer({ minimum: 1, maximum: 32 })),
		source: Type.Optional(overlaySourceSchema),
		start_frame: Type.Optional(frame()),
		end_frame: Type.Optional(posFrame()),
		mode: Type.Optional(StringEnum(["full", "pip", "split_left", "split_right", "split_top", "split_bottom"] as const)),
		x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		width_pct: Type.Optional(Type.Integer({ minimum: 5, maximum: 100 })),
		opacity: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		fade_frames: Type.Optional(frame()),
		scale: Type.Optional(Type.Number({ minimum: 1, maximum: 3 })),
		focus_x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		focus_y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100 })),
		speed: Type.Optional(Type.Number({ minimum: 0.25, maximum: 4 })),
		gain_db: Type.Optional(Type.Number({ minimum: -96, maximum: 18 })),
	}, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["remove"] as const), id: idRef("ov1..ovN") }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["clear"] as const) }, { additionalProperties: false }),
]);

const captionOpSchema = Type.Union([
	Type.Object({
		op: StringEnum(["add"] as const),
		start_frame: frame(),
		end_frame: posFrame(),
		text: Type.String({ minLength: 1, maxLength: 160 }),
		style: Type.Optional(StringEnum(["subtitle", "title", "callout"] as const)),
		position: Type.Optional(StringEnum(["top", "center", "bottom"] as const)),
		color: Type.Optional(StringEnum(["white", "yellow", "cream", "black"] as const)),
		size: Type.Optional(Type.Integer({ minimum: 60, maximum: 160 })),
		highlight: Type.Optional(Type.String({ maxLength: 40 })),
	}, { additionalProperties: false }),
	Type.Object({
		op: StringEnum(["patch"] as const),
		id: idRef("cap1..capN"),
		start_frame: Type.Optional(frame()),
		end_frame: Type.Optional(posFrame()),
		text: Type.Optional(Type.String({ minLength: 1, maxLength: 160 })),
		style: Type.Optional(StringEnum(["subtitle", "title", "callout"] as const)),
		position: Type.Optional(StringEnum(["top", "center", "bottom"] as const)),
		color: Type.Optional(StringEnum(["white", "yellow", "cream", "black"] as const)),
		size: Type.Optional(Type.Integer({ minimum: 60, maximum: 160 })),
		highlight: Type.Optional(Type.String({ maxLength: 40 })),
		clear_highlight: Type.Optional(Type.Boolean()),
	}, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["remove"] as const), id: idRef("cap1..capN") }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["clear"] as const) }, { additionalProperties: false }),
]);

const cueOpSchema = Type.Union([
	Type.Object({
		op: StringEnum(["add"] as const),
		sound_id: idRef("s1..sN"),
		role: StringEnum(["music", "ambience", "effect"] as const),
		at_ms: frame(),
		in_ms: Type.Optional(frame()),
		sync_ms: Type.Optional(frame()),
		duration_ms: posFrame(),
		gain_db: Type.Number({ minimum: -96, maximum: 18 }),
		fade_in_ms: Type.Optional(frame()),
		fade_out_ms: Type.Optional(frame()),
	}, { additionalProperties: false }),
	Type.Object({
		op: StringEnum(["patch"] as const),
		index: Type.Integer({ minimum: 1 }),
		at_ms: Type.Optional(frame()),
		duration_ms: Type.Optional(posFrame()),
		gain_db: Type.Optional(Type.Number({ minimum: -96, maximum: 18 })),
	}, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["remove"] as const), index: Type.Integer({ minimum: 1 }) }, { additionalProperties: false }),
	Type.Object({ op: StringEnum(["clear"] as const) }, { additionalProperties: false }),
]);

const speechEditSchema = Type.Union([
	Type.Object({
		op: StringEnum(["remove_words"] as const),
		clip: Type.String({ description: "Clip instance short ID from the speech index, e.g. c1" }),
		first: Type.String({ description: "First word short ID from the speech index" }),
		last_inclusive: Type.String({ description: "Last included word short ID from the speech index" }),
	}, { additionalProperties: false }),
	Type.Object({
		op: StringEnum(["restore_pause"] as const),
		join: Type.String({ description: "Recoverable join short ID from the speech index" }),
		amount: StringEnum(["one_breath"] as const),
	}, { additionalProperties: false }),
	Type.Object({
		op: StringEnum(["cover_speech"] as const),
		clip: Type.String(),
		sentence: Type.String(),
		shot: Type.String(),
	}, { additionalProperties: false }),
]);

const speechQuerySchema = Type.Union([
	Type.Object({
		action: StringEnum(["speech_index"] as const),
		input: Type.Optional(Type.Object({
			index_snapshot: Type.String(),
			offset: Type.Optional(frame()),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
			clip_id: Type.Optional(Type.String()),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
	Type.Object({
		action: StringEnum(["speech_candidates"] as const),
		input: Type.Optional(Type.Object({
			project_id: Type.Optional(Type.String()),
			index_snapshot: Type.String(),
			analysis_id: Type.Optional(Type.String()),
			kind: Type.Optional(StringEnum(["word", "pause", "all"] as const)),
			offset: Type.Optional(frame()),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
	Type.Object({
		action: StringEnum(["speech_review"] as const),
		input: Type.Optional(Type.Object({
			version: Type.String(),
			project_id: Type.Optional(Type.String()),
			seam_id: Type.Optional(Type.String()),
			offset: Type.Optional(frame()),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 100 })),
			prior_review: Type.Optional(Type.Unknown()),
			prior_review_fingerprint: Type.Optional(Type.String()),
			audio: Type.Optional(Type.Unknown()),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
	Type.Object({
		action: StringEnum(["speech_audition"] as const),
		input: Type.Optional(Type.Object({
			version: Type.String(),
			project_id: Type.Optional(Type.String()),
			seam_id: Type.String(),
			context_ms: Type.Optional(Type.Integer({ minimum: 100, maximum: 30000 })),
			side: Type.Optional(StringEnum(["a", "b"] as const)),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
]);

const speechMutationSchema = Type.Union([
	Type.Object({
		action: StringEnum(["speech_index_build"] as const),
		input: Type.Optional(Type.Object({
			project_id: Type.Optional(Type.String()),
			expected_revision: Type.Union([Type.String(), Type.Null()]),
			snapshot_id: Type.Optional(Type.String()),
			language: Type.Optional(Type.String({ maxLength: 64 })),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
	Type.Object({
		action: StringEnum(["speech_analyze"] as const),
		input: Type.Optional(Type.Object({
			project_id: Type.Optional(Type.String()),
			expected_revision: Type.String(),
			index_snapshot: Type.String(),
			mode: Type.Optional(StringEnum(["natural", "tight", "preserve_original"] as const)),
			audio_windows: Type.Optional(Type.Array(Type.Unknown())),
			recording_demo_ranges: Type.Optional(Type.Array(Type.Unknown())),
			protected_ranges: Type.Optional(Type.Array(Type.Unknown())),
			speaker_profiles: Type.Optional(Type.Array(Type.Unknown())),
			pause_contexts: Type.Optional(Type.Array(Type.Unknown())),
			policy: Type.Optional(Type.Unknown()),
			auto_audio: Type.Optional(Type.Boolean()),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
	Type.Object({
		action: StringEnum(["apply_pause_candidate"] as const),
		input: Type.Optional(Type.Object({
			project_id: Type.String(),
			expected_revision: Type.String(),
			index_snapshot: Type.String(),
			request_id: Type.String({ minLength: 1, maxLength: 256 }),
			candidate_id: Type.String(),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
	Type.Object({
		action: StringEnum(["speech_preview_retry"] as const),
		input: Type.Optional(Type.Object({
			version: Type.String(),
			project_id: Type.Optional(Type.String()),
			compact: Type.Optional(Type.Boolean()),
		}, { additionalProperties: false })),
	}, { additionalProperties: false }),
]);

async function callCutline(tool: string, args: Record<string, unknown>, signal?: AbortSignal) {
	const baseUrl = process.env.CUTLINE_URL;
	const projectId = process.env.CUTLINE_PROJECT_ID;
	const token = process.env.CUTLINE_INTERNAL_TOKEN;
	if (!baseUrl || !projectId || !token) throw new Error("Cutline internal bridge not configured.");
	const response = await fetch(`${baseUrl}/api/projects/${projectId}/internal/tool`, {
		method: "POST",
		headers: {
			"Content-Type": "application/json",
			"X-Cutline-Client": "local",
			"X-Cutline-Internal-Token": token,
		},
		body: JSON.stringify({ tool, arguments: { compact: true, ...args } }),
		signal,
	});
	const payload = (await response.json().catch(() => null)) as ToolResponse | null;
	if (!response.ok || !payload?.ok) {
		const msg = payload?.error || `Cutline tool failed (HTTP ${response.status})`;
		const structured = payload && (payload.code || payload.details || payload.commit)
			? JSON.stringify({
				code: payload.code,
				retryable: payload.retryable,
				details: payload.details,
				commit: payload.commit,
			})
			: "";
		const text = structured ? `Error: ${msg}\n${structured}` : `Error: ${msg}`;
		return {
			content: [{ type: "text" as const, text }],
			details: { summary: msg, code: payload?.code, retryable: payload?.retryable, details: payload?.details, commit: payload?.commit },
			isError: true,
		};
	}
	return {
		content: payload.content ?? [{ type: "text" as const, text: "ok" }],
		details: { summary: payload.summary ?? "完成" },
	};
}

export default function (pi: ExtensionAPI) {
	// The host waits for session_start before forwarding the first user prompt.
	const editingTools = ["inspect_project", "view_frames", "transcribe_audio", "apply_edit"];
	const localTools = ["bash", "powershell", "write", "edit"];
	pi.on("tool_call", async (event, ctx) => {
		if (["read", "grep", "find", "ls"].includes(event.toolName) || editingTools.includes(event.toolName)) return;
		if (localTools.includes(event.toolName) && ctx.hasUI) {
			try {
				const approved = await ctx.ui.confirm(
					`cutline:approve:${event.toolCallId}`,
					JSON.stringify(event.input, null, 2),
				);
				if (approved === true) return;
			} catch {
				// Closing the host or losing the approval channel never grants permission.
			}
		}
		return { block: true, reason: "Permission not granted. Do not retry or work around the denial. Offer a built-in editing alternative." };
	});
	pi.on("session_start", (_event, ctx) => {
		if (ctx.hasUI && editingTools.every(tool => pi.getActiveTools().includes(tool))) {
			ctx.ui.setStatus("cutline:approval", "ready-v1");
		}
	});

	pi.registerTool({
		name: "inspect_project",
		label: "Inspect Project",
		description: "Read compact Cutline project state (short IDs a1, c1, ov1, cap1, s1, img1, v1). Pass detail='json' only when raw file paths are needed. Optional `speech` queries the same speech service used by MCP: speech_index (short clip/sentence/word/join IDs), speech_candidates, speech_review, speech_audition (read-only).",
		parameters: Type.Object({
			detail: Type.Optional(StringEnum(["compact", "json"] as const)),
			speech: Type.Optional(speechQuerySchema),
		}, { additionalProperties: false }),
		async execute(_id, params, signal) {
			return callCutline("inspect_project", params, signal);
		},
	});

	pi.registerTool({
		name: "view_frames",
		label: "View Frames",
		description: "Inspect video frames: omit `frames` for a frame-labeled storyboard grid, or pass `frames` (1-8 exact frame numbers) for close inspection.",
		parameters: Type.Object({
			target: Type.Optional(StringEnum(["source", "timeline"] as const)),
			id: Type.Optional(idRef("a1..aN or current / v1..vN")),
			frames: Type.Optional(Type.Array(frame(), { minItems: 1, maxItems: 8 })),
			start_frame: Type.Optional(frame()),
			end_frame: Type.Optional(posFrame()),
			count: Type.Optional(Type.Integer({ minimum: 1, maximum: 25 })),
			cols: Type.Optional(Type.Integer({ minimum: 1, maximum: 5 })),
		}, { additionalProperties: false }),
		async execute(_id, params, signal) {
			return callCutline("view_frames", params, signal);
		},
	});

	pi.registerTool({
		name: "transcribe_audio",
		label: "Transcribe Audio",
		description: "Transcribe speech into compact frame-aligned lines (#1 [fStart..fEnd] text), cached per asset. Pass `words_for` only for segment IDs needing word-level frames.",
		parameters: Type.Object({
			target: Type.Optional(StringEnum(["source", "timeline"] as const)),
			id: Type.Optional(idRef("a1..aN or current")),
			language: Type.Optional(Type.String({ maxLength: 16 })),
			force: Type.Optional(Type.Boolean()),
			words_for: Type.Optional(Type.Array(Type.Integer({ minimum: 1 }))),
		}, { additionalProperties: false }),
		async execute(_id, params, signal) {
			return callCutline("transcribe_audio", params, signal);
		},
	});

	pi.registerTool({
		name: "apply_edit",
		label: "Apply Edit",
		description: "Apply non-destructive multi-track edits in one render pass. Supports transcript cuts (`keep_segments`/`cut_segments`), `trim_silences`, `auto_captions`, Track 1 `operations`, unlimited upper tracks (`overlay_ops` with `track`, `speed`, `scale`, `gain_db`), incremental `caption_ops`/`cue_ops`, and `proof` ('changed'|'overview'|'none'). Speech (K5): pass strict `schema='cutline.speech.v1'` with project_id/expected_revision/index_snapshot/request_id/edits (remove_words/restore_pause/cover_speech using short IDs, no hand-calculated frames); or pass `speech:{action,input}` for speech_index_build, speech_analyze, apply_pause_candidate, speech_preview_retry. Never mix manual and speech fields.",
		executionMode: "sequential",
		parameters: Type.Object({
			expected_revision: Type.Optional(Type.Union([idRef("null, 'current', or v1..vN"), Type.Null()])),
			schema: Type.Optional(StringEnum(["cutline.speech.v1"] as const)),
			project_id: Type.Optional(Type.String({ description: "Project UUID (required for cutline.speech.v1 requests)." })),
			request_id: Type.Optional(Type.String({ minLength: 1, maxLength: 256, description: "Stable idempotency key for one edit intent." })),
			index_snapshot: Type.Optional(Type.String({ description: "Registered speech index snapshot ID." })),
			edits: Type.Optional(Type.Array(speechEditSchema, { minItems: 1, maxItems: 64 })),
			speech: Type.Optional(speechMutationSchema),
			canvas: Type.Optional(StringEnum(["native", "16:9", "9:16", "1:1", "3:4", "4:3"] as const)),
			keep_segments: Type.Optional(Type.Object({
				asset_id: Type.Optional(idRef("a1")),
				segments: Type.Array(Type.Integer({ minimum: 1 }), { minItems: 1 }),
				pad_frames: Type.Optional(frame()),
				punch_in: Type.Optional(Type.Boolean()),
			}, { additionalProperties: false })),
			cut_segments: Type.Optional(Type.Object({
				asset_id: Type.Optional(idRef("a1")),
				segments: Type.Array(Type.Integer({ minimum: 1 }), { minItems: 1 }),
				pad_frames: Type.Optional(frame()),
			}, { additionalProperties: false })),
			trim_silences: Type.Optional(Type.Object({
				asset_id: Type.Optional(idRef("a1")),
				min_quiet_ms: Type.Optional(Type.Integer({ minimum: 150 })),
				pad_ms: Type.Optional(frame()),
			}, { additionalProperties: false })),
			auto_captions: Type.Optional(Type.Object({
				mode: Type.Optional(StringEnum(["merge", "replace", "rebuild"] as const, { description: "Default merge fills gaps. Replace refreshes generated captions. Rebuild replaces all captions of that style." })),
				max_chars: Type.Optional(Type.Integer({ minimum: 6, maximum: 60 })),
				style: Type.Optional(StringEnum(["subtitle", "title", "callout"] as const)),
				position: Type.Optional(StringEnum(["top", "center", "bottom"] as const)),
				color: Type.Optional(StringEnum(["white", "yellow", "cream", "black"] as const)),
				size: Type.Optional(Type.Integer({ minimum: 60, maximum: 160 })),
				highlight_keywords: Type.Optional(Type.Array(Type.String({ maxLength: 40 }))),
			}, { additionalProperties: false })),
			operations: Type.Optional(Type.Array(operationSchema, { maxItems: 256 })),
			overlay_ops: Type.Optional(Type.Array(overlayOpSchema, { maxItems: 128 })),
			caption_ops: Type.Optional(Type.Array(captionOpSchema, { maxItems: 256 })),
			cue_ops: Type.Optional(Type.Array(cueOpSchema, { maxItems: 64 })),
			source_gain_db: Type.Optional(Type.Number({ minimum: -96, maximum: 18 })),
			duck_music: Type.Optional(Type.Boolean()),
			proof: Type.Optional(StringEnum(["changed", "overview", "none"] as const)),
		}, { additionalProperties: false }),
		async execute(_id, params, signal) {
			return callCutline("apply_edit", params, signal);
		},
	});
}
