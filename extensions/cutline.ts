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
		return { content: [{ type: "text" as const, text: `Error: ${msg}` }], details: { summary: msg }, isError: true };
	}
	return {
		content: payload.content ?? [{ type: "text" as const, text: "ok" }],
		details: { summary: payload.summary ?? "完成" },
	};
}

export default function (pi: ExtensionAPI) {
	pi.registerTool({
		name: "inspect_project",
		label: "Inspect Project",
		description: "Read compact Cutline project state (short IDs a1, c1, ov1, cap1, s1, img1, v1). Pass detail='json' only when raw file paths are needed.",
		parameters: Type.Object({ detail: Type.Optional(StringEnum(["compact", "json"] as const)) }, { additionalProperties: false }),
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
		description: "Apply non-destructive multi-track edits in one render pass. Supports transcript cuts (`keep_segments`/`cut_segments`), `trim_silences`, `auto_captions`, Track 1 `operations`, unlimited upper tracks (`overlay_ops` with `track`, `speed`, `scale`, `gain_db`), incremental `caption_ops`/`cue_ops`, and `proof` ('changed'|'overview'|'none').",
		executionMode: "sequential",
		parameters: Type.Object({
			expected_revision: Type.Optional(Type.Union([idRef("null, 'current', or v1..vN"), Type.Null()])),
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
