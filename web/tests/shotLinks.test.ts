import test from "node:test";
import assert from "node:assert/strict";
import {
  collectTurnSelections,
  parseShotLink,
  resolveShotLink,
  shotTimecode,
  type ShotProject,
} from "../src/shotLinks.ts";

function fixture(): ShotProject {
  return {
    rate: { num: 30, den: 1 },
    assets: [
      { id: "asset-fail", name: "第一次失败演示.mp4", frames: 300 },
      { id: "asset-second", name: "second-take-with-a-very-long-file-name.mp4", frames: 600 },
    ],
    revisions: [
      { id: "rev-1", number: 1, frames: 240, rate: { num: 30, den: 1 } },
      { id: "rev-2", number: 2, frames: 300, rate: { num: 24, den: 1 } },
    ],
  };
}

test("parseShotLink accepts strict asset and revision markers", () => {
  assert.deepEqual(parseShotLink("#cutline:a1:12-36"), {
    source: "asset", index: 1, startFrame: 12, endFrame: 36,
  });
  assert.deepEqual(parseShotLink("#cutline:v2:90-120"), {
    source: "revision", number: 2, startFrame: 90, endFrame: 120,
  });
  assert.deepEqual(parseShotLink("#cutline:a2:0-600"), {
    source: "asset", index: 2, startFrame: 0, endFrame: 600,
  });
});

test("parseShotLink rejects non-strict markers, external URLs and unsafe ranges", () => {
  const invalid = [
    undefined, null, 42, "", "#cutline:a1:12-36 ",
    "https://example.com/#cutline:a1:12-36",
    "/local#cutline:a1:12-36",
    "javascript:alert(1)",
    "#cutline:A1:0-1", "#cutline:a0:0-1", "#cutline:v0:0-1",
    "#cutline:a01:0-1", "#cutline:v02:0-1",
    "#cutline:a1:01-02", "#cutline:a1:0-0", "#cutline:a1:5-3",
    "#cutline:a1:-1-5", "#cutline:a1:0", "#cutline:a1:0-1-2",
    "#cutline:a1:0-9007199254740992",
  ];
  for (const value of invalid) assert.equal(parseShotLink(value), null, String(value));
});

test("resolveShotLink builds an asset Selection at project.assets[index - 1]", () => {
  const link = resolveShotLink(fixture(), "#cutline:a2:0-600");
  assert.ok(link);
  assert.equal(link.source, "asset");
  assert.equal(link.identifier, "a2");
  assert.equal(link.label, "second-take-with-a-very-long-file-name.mp4");
  assert.equal(link.timecode, "00:00.000–00:20.000");
  assert.match(link.title, /second-take-with-a-very-long-file-name\.mp4/);
  assert.match(link.title, /a2/);
  assert.match(link.title, /00:00\.000–00:20\.000/);
  assert.deepEqual(link.selection, {
    asset_id: "asset-second",
    start_frame: 0,
    end_frame: 600,
  });
});

test("resolveShotLink builds a revision Selection using number and clip_id null", () => {
  const link = resolveShotLink(fixture(), "#cutline:v2:90-120");
  assert.ok(link);
  assert.equal(link.source, "revision");
  assert.equal(link.identifier, "v2");
  assert.equal(link.label, "第 2 版");
  assert.equal(link.timecode, "00:03.750–00:05.000");
  assert.match(link.title, /第 2 版/);
  assert.match(link.title, /v2/);
  assert.match(link.title, /00:03\.750–00:05\.000/);
  assert.deepEqual(link.selection, {
    revision_id: "rev-2",
    clip_id: null,
    start_frame: 90,
    end_frame: 120,
  });
});

test("resolveShotLink rejects missing targets and out-of-bounds frame ranges", () => {
  const project = fixture();
  assert.equal(resolveShotLink(project, "#cutline:a3:0-1"), null);
  assert.equal(resolveShotLink(project, "#cutline:a1:0-301"), null);
  assert.equal(resolveShotLink(project, "#cutline:a1:300-301"), null);
  assert.equal(resolveShotLink(project, "#cutline:a1:12-12"), null);
  assert.equal(resolveShotLink(project, "#cutline:a1:36-12"), null);
  assert.equal(resolveShotLink(project, "#cutline:v3:0-1"), null);
  assert.equal(resolveShotLink(project, "#cutline:v1:0-241"), null);
  assert.equal(resolveShotLink(project, "#cutline:v1:240-241"), null);
  assert.equal(resolveShotLink(project, "#cutline:v2:300-301"), null);
  assert.equal(resolveShotLink(project, "#cutline:v2:1-1"), null);
  assert.equal(resolveShotLink(project, "https://example.com"), null);
  assert.ok(resolveShotLink(project, "#cutline:a1:0-300"));
  assert.ok(resolveShotLink(project, "#cutline:v2:299-300"));
});

test("resolveShotLink respects a missing project rate with a frame fallback", () => {
  const project = { ...fixture(), rate: null };
  const link = resolveShotLink(project, "#cutline:a1:12-36");
  assert.ok(link);
  assert.equal(link.timecode, "第 12–36 帧");
  assert.match(link.title, /a1/);
  assert.match(link.title, /第 12–36 帧/);
  assert.deepEqual(link.selection, {
    asset_id: "asset-fail",
    start_frame: 12,
    end_frame: 36,
  });
});

test("shotTimecode formats precise minutes, seconds and milliseconds", () => {
  assert.equal(shotTimecode(12, 36, { num: 30, den: 1 }), "00:00.400–00:01.200");
  assert.equal(shotTimecode(1800, 1830, { num: 30, den: 1 }), "01:00.000–01:01.000");
  assert.equal(shotTimecode(10, 20, null), "第 10–20 帧");
  assert.equal(shotTimecode(10, 20, { num: 0, den: 1 }), "第 10–20 帧");
});

test("collectTurnSelections keeps primary then additional selections in order", () => {
  const a = { id: "a" };
  const b = { id: "b" };
  const c = { id: "c" };
  assert.deepEqual(collectTurnSelections(a, [b, c]), [a, b, c]);
  assert.deepEqual(collectTurnSelections(null, [b, c]), [b, c]);
  assert.deepEqual(collectTurnSelections(a), [a]);
  assert.deepEqual(collectTurnSelections(a, undefined), [a]);
  assert.deepEqual(collectTurnSelections(a, [null, b, undefined, c]), [a, b, c]);
  assert.deepEqual(collectTurnSelections(null, []), []);
});
