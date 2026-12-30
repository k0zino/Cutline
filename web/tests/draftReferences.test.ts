import test from "node:test";
import assert from "node:assert/strict";
import type { Project, Selection } from "../src/api.ts";
import {
  MAX_REFERENCES, referenceKey, referencePayload, restoreReferences, withSelection,
} from "../src/draftReferences.ts";

const source: Selection = { asset_id: "a", start_frame: 0, end_frame: 25 };
const frameRange = { revision_id: "v", start_frame: 25, end_frame: 50 };
const clip = { ...frameRange, clip_id: "shot" };
const caption = { ...frameRange, caption_id: "text" };
const overlay = { ...frameRange, overlay_id: "image" };
const project = {
  assets: [{ id: "a", frames: 25 }],
  revisions: [{
    id: "v", frames: 50, clips: [{ id: "shot", start_frame: 25, in_frame: 10, out_frame: 60, speed: 2 }],
    captions: [{ ...frameRange, id: "text" }], overlays: [{ ...frameRange, id: "image" }],
  }],
} as unknown as Project;

test("the active range follows trims without mutating previously attached ranges", () => {
  const attached = [source, caption];
  assert.deepEqual(withSelection(attached, clip), [source, caption, clip]);
  assert.deepEqual(withSelection(attached, overlay), [source, caption, overlay]);
  assert.equal(withSelection(attached, null), attached);
  assert.equal(withSelection(attached, { end_frame: 25, start_frame: 0, asset_id: "a" }), attached);
  assert.deepEqual(attached, [source, caption]);
});

test("the same frames can refer to distinct sources, versions and layers", () => {
  const ranges = [clip, caption, overlay, { ...clip, revision_id: "older" }, source, { ...source, asset_id: "b" }];
  assert.equal(new Set(ranges.map(referenceKey)).size, ranges.length);
});

test("wire format stays compatible for zero or one selection and preserves reference numbers", () => {
  const payload = (ranges: Selection[]) => JSON.parse(JSON.stringify(referencePayload(ranges)));
  assert.deepEqual(payload([]), { selection: null });
  assert.deepEqual(payload([source]), { selection: source });
  assert.deepEqual(payload([caption, source, overlay]), { selection: caption, additional_selections: [source, overlay] });
  const full = Array.from({ length: MAX_REFERENCES }, (_, i) => ({ ...source, start_frame: i }));
  assert.equal(payload(full).additional_selections.length, 7);
  assert.throws(() => payload([...full, caption]), /最多引用/);
});

test("restoring an unsent draft never silently renumbers missing or stale references", () => {
  const valid = [caption, source, overlay, clip];
  assert.deepEqual(restoreReferences(project, JSON.stringify(valid)), valid);
  for (const invalid of [
    null, "{}", "{", "[null]", JSON.stringify([caption, caption]),
    JSON.stringify([source, { ...caption, start_frame: 2 }, clip]),
    JSON.stringify([source, { ...overlay, revision_id: "other" }]),
    JSON.stringify([source, { ...clip, clip_id: "unknown" }]),
    JSON.stringify([source, { ...clip, start_frame: 24 }]),
    JSON.stringify([{ ...source, end_frame: 26 }]),
    JSON.stringify([{ ...source, start_frame: 25 }]),
    JSON.stringify(Array.from({ length: MAX_REFERENCES + 1 }, (_, i) => ({ ...source, start_frame: i }))),
  ]) assert.deepEqual(restoreReferences(project, invalid), []);
});
