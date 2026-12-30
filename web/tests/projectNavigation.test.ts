import test from "node:test";
import assert from "node:assert/strict";
import type { Entry } from "../src/api.ts";
import { findProjects, sidebarLayout } from "../src/projectNavigation.ts";

test("first use shows recent projects until the preview needs room", () => {
  assert.deepEqual(sidebarLayout(true, true, false, null, false), { drawer: false, open: true });
  assert.deepEqual(sidebarLayout(true, true, true, null, false), { drawer: false, open: false });
  assert.deepEqual(sidebarLayout(true, false, false, "invalid", false), { drawer: false, open: true });
});

test("a desktop choice overrides automatic layout across preview changes", () => {
  for (const preview of [true, false]) {
    assert.equal(sidebarLayout(true, true, preview, "open", false).open, true);
    assert.equal(sidebarLayout(true, true, preview, "closed", true).open, false);
  }
});

test("the project drawer is temporary on small screens and in two-pane windows", () => {
  for (const [desktop, preview] of [[false, false], [false, true], [true, true]]) {
    assert.deepEqual(sidebarLayout(desktop, false, preview, "open", false), { drawer: true, open: false });
    assert.deepEqual(sidebarLayout(desktop, false, preview, "closed", true), { drawer: true, open: true });
  }
});

const projects: Entry[] = ["山海之间", "Vlog 片尾", "Vlog 开场"].map((name, i) => ({
  id: String(i), name, workspace_dir: [null, "C:\\Media\\海边\\", "/Users/demo/春游/"][i],
  created_at: 3 - i, cover_id: null, cover_asset: null, asset_count: i, version_count: 0,
}));

test("switcher filters by project and visible workspace name, keeping list order", () => {
  assert.equal(findProjects(projects, "   "), projects);
  assert.deepEqual(findProjects(projects, "海"), projects.slice(0, 2));
  assert.deepEqual(findProjects(projects, " vlog "), projects.slice(1));
  assert.deepEqual(findProjects(projects, " 片尾 海边 "), [projects[1]]);
  assert.deepEqual(findProjects(projects, "春游   VLOG"), [projects[2]]);
  assert.deepEqual(findProjects(projects, "Users"), []);
  assert.deepEqual(findProjects(projects, "Media"), []);
});
