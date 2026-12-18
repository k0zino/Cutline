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

const uuid = (description = "Exact UUID from the Cutline project or attached selection.") =>
	Type.String({ description });
const frame = (description?: string) => Type.Integer({ minimum: 0, ...(description ? { description } : {}) });
const positiveFrames = (description?: string) =>
	Type.Integer({ minimum: 1, ...(description ? { description } : {}) });
const ratio = StringEnum(["16:9", "9:16", "1:1", "3:4"] as const);
const canvasRatio = StringEnum(["native", "16:9", "9:16", "1:1", "3:4", "4:3"] as const);
const focus = Type.Integer({
	minimum: 0,
	maximum: 100,
	description: "Crop offset percent, default 50 (center).",
});
const db = Type.Number({ minimum: -96, maximum: 18 });

const transitionSchema = Type.Object(
	{
		kind: StringEnum(["fade", "dissolve", "wipe_left", "wipe_right", "slide_up"] as const),
		duration_frames: Type.Integer({ minimum: 1, maximum: 240 }),
	},
	{ additionalProperties: false },
);

const cueSchema = Type.Object(
	{
		sound_id: uuid(),
		role: StringEnum(["music", "ambience", "effect"] as const),
		sync_ms: Type.Optional(
			Type.Integer({
				minimum: 0,
				description:
					"For effects: picture sync point relative to cue start, less than duration_ms. Defaults to 0. Example: peak at 630 ms on a 5 s cut -> at_ms=4370, sync_ms=630.",
			}),
		),
		at_ms: frame("Timeline start in milliseconds."),
		in_ms: Type.Optional(frame("Sound source offset in milliseconds.")),
		duration_ms: positiveFrames("Cue duration in milliseconds."),
		gain_db: db,
		fade_in_ms: Type.Optional(frame()),
		fade_out_ms: Type.Optional(frame()),
	},
	{ additionalProperties: false },
);

const mixSchema = Type.Object(
	{
		source_gain_db: Type.Optional(db),
		duck_music: Type.Optional(
			Type.Boolean({ description: "Reduce music under active original audio." }),
		),
		cues: Type.Array(cueSchema, {
			maxItems: 64,
			description:
				"Complete replacement mix. at_ms is timeline start, in_ms is sound offset. Overlaps allowed. Keep within both durations.",
		}),
	},
	{ additionalProperties: false },
);

const overlaySchema = Type.Object(
	{
		id: Type.Optional(uuid()),
		source: Type.Union([
			Type.Object(
				{
					kind: StringEnum(["asset"] as const),
					id: uuid("Source video asset UUID"),
					in_frame: Type.Optional(frame("Starting frame in the B-roll asset (default 0)")),
				},
				{ additionalProperties: false },
			),
			Type.Object(
				{
					kind: StringEnum(["image"] as const),
					id: uuid("Project artwork image UUID"),
				},
				{ additionalProperties: false },
			),
		]),
		start_frame: frame("Timeline start frame (inclusive)"),
		end_frame: positiveFrames("Timeline end frame (exclusive)"),
		mode: Type.Optional(
			StringEnum(["full", "pip", "split_left", "split_right", "split_top"] as const),
		),
		x: Type.Optional(Type.Integer({ minimum: 0, maximum: 100, description: "PiP horizontal placement % (default 72)" })),
		y: Type.Optional(Type.Integer({ minimum: 0, maximum: 100, description: "PiP vertical placement % (default 8)" })),
		width_pct: Type.Optional(Type.Integer({ minimum: 5, maximum: 100, description: "PiP width % of canvas (default 24)" })),
		opacity: Type.Optional(Type.Integer({ minimum: 0, maximum: 100, description: "Opacity % (default 100)" })),
		fade_frames: Type.Optional(frame("Alpha fade-in and fade-out duration in frames")),
	},
	{ additionalProperties: false },
);

const captionSchema = Type.Object(
	{
		id: Type.Optional(uuid()),
		start_frame: frame("Timeline start frame (inclusive)"),
		end_frame: positiveFrames("Timeline end frame (exclusive)"),
		text: Type.String({ minLength: 1, maxLength: 160, description: "Caption text (up to 3 lines)." }),
		style: Type.Optional(StringEnum(["subtitle", "title", "callout"] as const)),
		position: Type.Optional(StringEnum(["top", "center", "bottom"] as const)),
		color: Type.Optional(StringEnum(["white", "yellow", "cream", "black"] as const)),
		size: Type.Optional(Type.Integer({ minimum: 60, maximum: 160, description: "Size percent, default 100." })),
		highlight: Type.Optional(Type.String({ maxLength: 40, description: "Optional keyword substring to highlight in accent color." })),
	},
	{ additionalProperties: false },
);

const layerSchema = Type.Object(
	{
		wave: StringEnum(["sine", "triangle", "noise"] as const),
		at_ms: frame(),
		duration_ms: positiveFrames(),
		attack_ms: frame(),
		start_hz: Type.Number({ minimum: 15, maximum: 18000 }),
		end_hz: Type.Number({ minimum: 15, maximum: 18000 }),
		gain_db: Type.Number({ minimum: -80, maximum: 0 }),
	},
	{ additionalProperties: false },
);

const operationSchema = Type.Union([
	Type.Object(
		{
			op: StringEnum(["append"] as const),
			asset_id: uuid(),
			in_frame: frame(),
			out_frame: positiveFrames(),
			scale: Type.Optional(Type.Number({ minimum: 1, maximum: 3, description: "Zoom multiplier (default 1.0, e.g. 1.15 for jump-cut punch-in)." })),
			focus_x: Type.Optional(focus),
			focus_y: Type.Optional(focus),
			speed: Type.Optional(Type.Number({ minimum: 0.25, maximum: 4, description: "Playback speed multiplier (default 1.0)." })),
			transition_in: Type.Optional(transitionSchema),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			op: StringEnum(["trim_start", "trim_end"] as const),
			clip_id: uuid(),
			frames: positiveFrames(),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			op: StringEnum(["move"] as const),
			clip_id: uuid(),
			after_clip_id: Type.Union([uuid(), Type.Null()]),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			op: StringEnum(["remove"] as const),
			clip_id: uuid(),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			op: StringEnum(["remove_range", "keep_range"] as const),
			start_frame: frame(),
			end_frame: positiveFrames(),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			op: StringEnum(["split"] as const),
			frame: positiveFrames("Timeline frame inside a clip where it should be split into two clips."),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			op: StringEnum(["set_clip"] as const),
			clip_id: uuid(),
			scale: Type.Optional(Type.Number({ minimum: 1, maximum: 3 })),
			focus_x: Type.Optional(focus),
			focus_y: Type.Optional(focus),
			speed: Type.Optional(Type.Number({ minimum: 0.25, maximum: 4 })),
			transition_in: Type.Optional(transitionSchema),
			clear_transition: Type.Optional(Type.Boolean()),
		},
		{ additionalProperties: false },
	),
]);

const designSchema = Type.Object(
	{
		background: Type.Union([
			Type.Object(
				{
					kind: StringEnum(["source", "timeline"] as const),
					id: uuid(),
					frame: frame(),
				},
				{ additionalProperties: false },
			),
			Type.Object(
				{
					kind: StringEnum(["image"] as const),
					id: uuid(),
				},
				{ additionalProperties: false },
			),
		]),
		ratio,
		title: Type.String({ maxLength: 40, description: "At most two lines. Empty string for a clean still." }),
		subtitle: Type.Optional(Type.String({ maxLength: 64 })),
		font: Type.Optional(StringEnum(["sans", "serif"] as const)),
		color: Type.Optional(StringEnum(["white", "cream", "black"] as const)),
		position: Type.Optional(
			Type.Integer({
				minimum: 0,
				maximum: 8,
				description: "3x3 grid in reading order: 0 top-left, 4 center, 6 bottom-left (default), 8 bottom-right.",
			}),
		),
		size: Type.Optional(Type.Integer({ minimum: 60, maximum: 140, description: "Title size percent, default 100." })),
		zoom: Type.Optional(Type.Integer({ minimum: 100, maximum: 200 })),
		focus_x: Type.Optional(focus),
		focus_y: Type.Optional(focus),
	},
	{ additionalProperties: false },
);

async function callCutline(
	tool: string,
	args: Record<string, unknown>,
	signal?: AbortSignal,
): Promise<{ content: ContentBlock[]; details: { summary: string }; isError?: boolean }> {
	const baseUrl = process.env.CUTLINE_URL;
	const projectId = process.env.CUTLINE_PROJECT_ID;
	const token = process.env.CUTLINE_INTERNAL_TOKEN;
	if (!baseUrl || !projectId || !token) {
		throw new Error("Cutline internal bridge environment is not configured.");
	}
	const response = await fetch(`${baseUrl}/api/projects/${projectId}/internal/tool`, {
		method: "POST",
		headers: {
			"Content-Type": "application/json",
			"X-Cutline-Client": "local",
			"X-Cutline-Internal-Token": token,
		},
		body: JSON.stringify({ tool, arguments: args }),
		signal,
	});
	const payload = (await response.json().catch(() => null)) as ToolResponse | null;
	if (!response.ok || !payload?.ok) {
		const message = payload?.error || `Cutline tool failed (HTTP ${response.status})`;
		return {
			content: [{ type: "text", text: JSON.stringify({ ok: false, error: message }) }],
			details: { summary: message },
			isError: true,
		};
	}
	return {
		content: payload.content ?? [{ type: "text", text: JSON.stringify({ ok: true }) }],
		details: { summary: payload.summary ?? "完成" },
	};
}

export default function (pi: ExtensionAPI) {
	pi.registerTool({
		name: "inspect_project",
		label: "Inspect Project",
		description:
			"Read the current Cutline timeline (clips, overlays, captions, mix), source metadata, transcript status, exact clip IDs, and local file paths for media/revisions/work.",
		promptSnippet: "Inspect current Cutline timeline, clip IDs, and local media file paths",
		promptGuidelines: [
			"Use inspect_project when you need fresh timeline clip IDs, current revision ID, or local media file paths.",
		],
		parameters: Type.Object({}, { additionalProperties: false }),
		async execute(_id, params, signal) {
			return callCutline("inspect_project", params, signal);
		},
	});

	pi.registerTool({
		name: "view_storyboard",
		label: "View Storyboard",
		description:
			"Generate a single contact-sheet JPEG grid (up to 25 tiles) covering any frame range of a source asset or rendered timeline, with exact frame numbers and timestamps burned onto every tile. Ideal for understanding a full clip's visual story in one image call.",
		promptSnippet: "Inspect a full clip or range at a glance via a frame-labeled storyboard grid",
		promptGuidelines: [
			"Use view_storyboard first to scan the visual arc and shot pacing of a clip or revision in one image, then use look_at_frames for exact cut-point verification.",
		],
		parameters: Type.Object(
			{
				target: StringEnum(["source", "timeline"] as const),
				id: uuid(),
				start_frame: Type.Optional(frame("Optional range start frame (inclusive, default 0).")),
				end_frame: Type.Optional(positiveFrames("Optional range end frame (exclusive, default end of media).")),
				count: Type.Optional(Type.Integer({ minimum: 1, maximum: 25, description: "Number of tiles (default 16)." })),
				cols: Type.Optional(Type.Integer({ minimum: 1, maximum: 5, description: "Grid columns (default 4)." })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("view_storyboard", params, signal);
		},
	});

	pi.registerTool({
		name: "transcribe_audio",
		label: "Transcribe Audio",
		description:
			"Transcribe spoken dialogue in a source asset or rendered timeline with segment- and word-level timestamps already aligned to exact project frames. Cached per asset for instant reuse.",
		promptSnippet: "Transcribe spoken dialogue with frame-exact timestamps (cached per asset)",
		promptGuidelines: [
			"Use transcribe_audio whenever editing speech, talking-head, vlog, tutorial, or subtitle content so you cut accurately by words and pauses.",
		],
		parameters: Type.Object(
			{
				target: StringEnum(["source", "timeline"] as const),
				id: uuid(),
				language: Type.Optional(Type.String({ maxLength: 16, description: "Optional ISO language hint like 'zh' or 'en'." })),
				force: Type.Optional(Type.Boolean({ description: "Force re-transcription even if cached." })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("transcribe_audio", params, signal);
		},
	});

	pi.registerTool({
		name: "look_at_frames",
		label: "Look At Frames",
		description:
			"View up to 8 exact-frame JPEGs aligned to the project frame clock. For source use an asset ID and source frame indexes; for timeline use a revision ID and timeline frame indexes.",
		promptSnippet: "Inspect up to 8 exact video frames as images on the project frame clock",
		promptGuidelines: [
			"Use look_at_frames to inspect exact source or timeline frames directly as images before finalizing cut points or cover framing.",
		],
		parameters: Type.Object(
			{
				target: StringEnum(["source", "timeline"] as const),
				id: uuid(),
				frames: Type.Array(frame(), { minItems: 1, maxItems: 8 }),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("look_at_frames", params, signal);
		},
	});

	pi.registerTool({
		name: "import_media",
		label: "Import Media",
		description:
			"Import a local video (MP4/MOV/MKV/WebM, auto-normalized if rotated/VFR), audio (MP3/M4A/AAC/WAV/OGG/FLAC), or image (JPG/PNG) file created or processed via shell into the Cutline project so it can be used in edits, overlays, mixes, or covers. Relative paths resolve inside work/.",
		promptSnippet: "Import a local video, audio, or image file from work/ into the Cutline project",
		promptGuidelines: [
			"Use import_media to register files produced or preprocessed in the shell (e.g. voiceovers, denoised stems, Manim/Python graphics, extra clips) into the Cutline project before referencing them in apply_edit or create_cover.",
		],
		executionMode: "sequential",
		parameters: Type.Object(
			{
				kind: StringEnum(["video", "sound", "artwork"] as const),
				path: Type.String({ description: "Path to the local file (relative to work/ or absolute)." }),
				name: Type.Optional(Type.String({ maxLength: 120, description: "Optional display name in Cutline." })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("import_media", params, signal);
		},
	});

	pi.registerTool({
		name: "apply_edit",
		label: "Apply Edit",
		description:
			"Apply a non-destructive edit batch to the current Cutline revision, render a verified H.264/AAC preview, and receive an automatic cut-boundary proof strip image. Supports V1 clip ops (append/trim/move/remove/remove_range/keep_range/split/set_clip with zoom/focus/speed/transitions), canvas ratio ('16:9','9:16','1:1','3:4','4:3','native'), V2 overlays (full B-roll, PiP, split-screen video/images), native timed CJK captions (subtitle/title/callout with highlights), and multi-cue audio mix. Up to 256 clips, 30 min.",
		promptSnippet: "Apply multi-track timeline edits, overlays, captions, canvas, or audio mix and get visual proof",
		promptGuidelines: [
			"Use apply_edit for all timeline, zoom/reframe, speed, transition, B-roll overlay, caption, and mix changes; never directly edit project.json or revisions/. Visually inspect the returned proof strip to confirm there are no flash frames or misframed captions.",
		],
		executionMode: "sequential",
		parameters: Type.Object(
			{
				expected_revision: Type.Union([uuid(), Type.Null()]),
				operations: Type.Array(operationSchema, { maxItems: 256 }),
				canvas: Type.Optional(canvasRatio),
				overlays: Type.Optional(
					Type.Array(overlaySchema, {
						maxItems: 64,
						description: "Complete replacement V2 overlay/B-roll list. Omit to keep existing overlays clamped to timeline.",
					}),
				),
				captions: Type.Optional(
					Type.Array(captionSchema, {
						maxItems: 256,
						description: "Complete replacement timed caption/title list. Omit to keep existing captions clamped to timeline.",
					}),
				),
				mix: Type.Optional(mixSchema),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("apply_edit", params, signal);
		},
	});

	pi.registerTool({
		name: "preview_cover",
		label: "Preview Cover",
		description:
			"Inspect an editable cover design as a JPEG without saving. Use an empty title to inspect a background. Review composition, cropping, and readability.",
		promptSnippet: "Preview an editable cover composition as a JPEG without saving",
		parameters: designSchema,
		async execute(_id, params, signal) {
			return callCutline("preview_cover", params, signal);
		},
	});

	pi.registerTool({
		name: "create_cover",
		label: "Create Cover",
		description:
			"Save a new editable JPG cover, independent of video edits. Returns a visual proof. Use a source asset, rendered timeline, or existing artwork image ID.",
		promptSnippet: "Save an editable JPG cover design to the project",
		executionMode: "sequential",
		parameters: designSchema,
		async execute(_id, params, signal) {
			return callCutline("create_cover", params, signal);
		},
	});

	pi.registerTool({
		name: "generate_background",
		label: "Generate Background",
		description:
			"Only if explicitly asked to use AI image generation. Generate one text-free image from a prompt and add it as project artwork.",
		promptSnippet: "Generate a text-free cover background image when explicitly asked",
		executionMode: "sequential",
		parameters: Type.Object(
			{
				prompt: Type.String({ maxLength: 1500 }),
				ratio,
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("generate_background", params, signal);
		},
	});

	pi.registerTool({
		name: "search_audio",
		label: "Search Audio",
		description:
			"Find music, foley, ambience, and sound effects via Openverse. CC0 by default; set include_by=true to also allow CC BY with attribution.",
		promptSnippet: "Search Openverse for CC0/CC-BY music, ambience, and SFX",
		parameters: Type.Object(
			{
				query: Type.String({ maxLength: 120 }),
				page: Type.Optional(Type.Integer({ minimum: 1, maximum: 20 })),
				include_by: Type.Optional(Type.Boolean()),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("search_audio", params, signal);
		},
	});

	pi.registerTool({
		name: "collect_audio",
		label: "Collect Audio",
		description:
			"Download an Openverse search result (credit.id) into the project and measure it. Returns local sound_id, credits, and analysis.",
		promptSnippet: "Download an Openverse audio hit into the project sound library",
		executionMode: "sequential",
		parameters: Type.Object({ id: uuid("credit.id from search_audio") }, { additionalProperties: false }),
		async execute(_id, params, signal) {
			return callCutline("collect_audio", params, signal);
		},
	});

	pi.registerTool({
		name: "synthesize_audio",
		label: "Synthesize Audio",
		description:
			"Design a local sound from overlapping oscillators (sine, triangle) or filtered noise (up to 64 layers, 30 s). Returns sound_id and analysis.",
		promptSnippet: "Synthesize procedural SFX/tones into the project sound library",
		executionMode: "sequential",
		parameters: Type.Object(
			{
				name: Type.String({ maxLength: 64 }),
				layers: Type.Array(layerSchema, { minItems: 1, maxItems: 64 }),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("synthesize_audio", params, signal);
		},
	});

	pi.registerTool({
		name: "analyze_audio",
		label: "Analyze Audio",
		description:
			"Measure loudness (LUFS), true peak, 10 ms energy peaks, likely attacks, and quiet spans for a source asset, rendered timeline, dry original stem, local sound, or Openverse candidate.",
		promptSnippet: "Measure LUFS, true peak, attacks, and quiet spans of audio",
		parameters: Type.Object(
			{
				target: StringEnum(["source", "timeline", "original", "sound", "candidate"] as const),
				id: uuid(),
				start_ms: Type.Optional(frame()),
				duration_ms: Type.Optional(positiveFrames()),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("analyze_audio", params, signal);
		},
	});

	pi.registerTool({
		name: "audition_mix",
		label: "Audition Mix",
		description:
			"Render and measure a proposed mix against the dry stem without publishing a revision. Optional start_ms/duration_ms focus measurement on a specific window.",
		promptSnippet: "Render and measure a trial audio mix without publishing",
		parameters: Type.Object(
			{
				revision_id: uuid(),
				mix: mixSchema,
				start_ms: Type.Optional(frame()),
				duration_ms: Type.Optional(positiveFrames()),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal) {
			return callCutline("audition_mix", params, signal);
		},
	});
}
