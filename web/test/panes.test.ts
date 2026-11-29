import assert from "node:assert/strict";
import { test } from "node:test";
import { App } from "../src/app.ts";
import { FileView } from "../src/fileview.ts";
import { createCommentQueuePane, createFilePane, createListPane, PaneStack } from "../src/panes.ts";
import type { FileDiff, Notice } from "../src/proto.ts";

const sampleDiff: FileDiff = {
  path: "/p/a.ts",
  rel: "a.ts",
  status: "Modified",
  added: 1,
  removed: 0,
  error: null,
  head_source: null,
  diff: [{ kind: "Hunk", text: "@@ -1 +1 @@", old: null, new: null }, { kind: "Add", text: "export const x = 1;", old: null, new: 1 }],
  full: [{ kind: "Add", text: "export const x = 1;", old: null, new: 1 }],
};

test("PaneStack pushes, replaces, finds, and pops overlay panes in LIFO order", () => {
  const stack = new PaneStack();
  assert.equal(stack.depth, 0);
  assert.equal(stack.top(), null);

  const list1 = createListPane("Changed files", "hint", [{ label: "a.ts" }], 0, () => false);
  stack.push(list1);
  assert.equal(stack.depth, 1);
  assert.strictEqual(stack.top(), list1);

  // Opening a file pushes FilePane over ListPane.
  const filePane = createFilePane(new FileView(0, "/p", sampleDiff));
  stack.pushOrReplaceTop(filePane);
  assert.equal(stack.depth, 2);
  assert.strictEqual(stack.top(), filePane);
  assert.strictEqual(stack.findTop("list"), list1);

  // Opening a second file while FilePane is on top replaces the top FilePane instead of stacking duplicates.
  const filePane2 = createFilePane(new FileView(0, "/p", { ...sampleDiff, rel: "b.ts" }));
  stack.pushOrReplaceTop(filePane2);
  assert.equal(stack.depth, 2);
  assert.strictEqual(stack.top(), filePane2);

  // Opening CommentQueuePane pushes over FilePane; popping restores FilePane, then ListPane, then Transcript (null).
  const queuePane = createCommentQueuePane();
  stack.push(queuePane);
  assert.equal(stack.depth, 3);
  assert.strictEqual(stack.top(), queuePane);

  assert.strictEqual(stack.popKind("queue"), queuePane);
  assert.strictEqual(stack.top(), filePane2);

  assert.strictEqual(stack.pop(), filePane2);
  assert.strictEqual(stack.top(), list1);

  assert.strictEqual(stack.pop(), list1);
  assert.equal(stack.top(), null);
  assert.equal(stack.pop(), null);
});

test("App delegates cursor, relayout, and hash persistence cleanly through PaneStack and Platform", () => {
  let hash = "";
  const copied: string[] = [];
  const app = new App(
    () => {},
    () => {},
    { get: () => "", set() {} },
    {
      readHash: () => hash,
      writeHash: (h) => { hash = h; },
      copy: async (t) => { copied.push(t); },
    },
  );
  app.hosts = [{ spec: { local: true, name: "local", dir: null }, name: "local", connected: true, version: "0.2.0", open: new Set(), recorded: [], running: new Set(), live: new Map(), filter: null }];
  app.connected = true;
  const notice = (n: Notice) => app.onNotice(0, n);
  notice({
    type: "opened",
    snapshot: {
      session_id: "s1", model: "m", cwd: "/p", turn: [], running: false,
      usage: { prompt_tokens: 0, completion_tokens: 0 },
      history: [{ role: "assistant", content: "hello transcript" }],
    },
  });
  const view = [...app.views.values()][0];
  app.show(view);
  assert.equal(hash, "#local/s1", "Platform.writeHash received the session hash");

  // Transcript base active.
  app.prepare(80, 20);
  assert.strictEqual(app.cursor(), view.cur);
  assert.ok(app.rows.some((r) => r.text.includes("hello transcript")));

  // Push ListPane -> FilePane -> CommentQueuePane, verifying cursor and rows follow the top pane.
  app.openList("Files", "hint", [{ label: "a.ts" }], 0, () => false);
  app.prepare(80, 20);
  assert.strictEqual(app.cursor(), app.listView!.cur);
  assert.match(app.rows[0].text, /Files/);

  app.openFile("a.ts");
  notice({ type: "file", file: sampleDiff });
  app.prepare(80, 20);
  assert.strictEqual(app.cursor(), app.file!.cur);
  assert.match(app.rows[0].text, /a\.ts/);

  app.openQueue();
  app.prepare(80, 20);
  assert.strictEqual(app.cursor(), app.queueView!.cur);
  assert.match(app.rows[0].text, /Comment queue/);

  // Closing each pane pops back to the layer underneath.
  app.closeQueue();
  assert.ok(app.file !== null);
  app.closeFile();
  assert.ok(app.listView !== null);
  app.closeList();
  assert.equal(app.panes.top(), null);
  assert.strictEqual(app.cursor(), view.cur);
});
