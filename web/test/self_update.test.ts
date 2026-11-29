import assert from "node:assert/strict";
import { test } from "node:test";
import { App } from "../src/app.ts";
import type { ClientMsg, HostSpec, Snapshot } from "../src/proto.ts";

const LOCAL: HostSpec = { name: "local", local: true, dir: null };
const REMOTE: HostSpec = { name: "box", local: false, dir: "/srv" };

function makeSnapshot(session_id: string, cwd = "/p"): Snapshot {
  return {
    session_id,
    model: "deepseek-flash",
    cwd,
    history: [],
    turn: [],
    running: false,
    usage: { prompt_tokens: 0, completion_tokens: 0 },
  };
}

function createHarness(storage = new Map<string, string>(), initialHash = "") {
  const sent: ClientMsg[] = [];
  let promptText = "";
  let reloads = 0;
  let hash = initialHash;

  const app = new App(
    (m) => sent.push(m),
    () => {},
    { get: () => promptText, set: (s) => { promptText = s; } },
    {
      readHash: () => hash,
      writeHash: (h) => { hash = h; },
      reload: () => { reloads++; },
      stashDraft: (k, text) => {
        if (text) storage.set(k, text);
        else storage.delete(k);
      },
      takeDraft: (k) => {
        const v = storage.get(k) ?? null;
        storage.delete(k);
        return v;
      },
    },
  );

  return {
    app,
    sent,
    storage,
    get prompt() { return promptText; },
    set prompt(v: string) { promptText = v; },
    get reloads() { return reloads; },
    get hash() { return hash; },
  };
}

test("Welcome with changed asset_hash stashes draft and reloads; restored on reopen", () => {
  const storage = new Map<string, string>();
  const h1 = createHarness(storage);

  // Initial connect establishes asset_hash and opens session s1.
  h1.app.onServer({
    type: "welcome",
    version: "0.2.0",
    build_id: "0.2.0-aaa-1",
    asset_hash: "hash-v1",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL],
  });
  h1.app.onServer({ type: "notice", host: 0, notice: { type: "hello", version: "0.2.0", build_id: "0.2.0-aaa-1" } });
  h1.app.onServer({ type: "notice", host: 0, notice: { type: "opened", snapshot: makeSnapshot("s1") } });
  assert.equal(h1.reloads, 0);
  assert.equal(h1.hash, "#local/s1");

  h1.prompt = "unsent work in progress";

  // Reconnect with the SAME asset_hash must not reload.
  h1.app.onSocketClosed();
  h1.app.onServer({
    type: "welcome",
    version: "0.2.0",
    build_id: "0.2.0-aaa-1",
    asset_hash: "hash-v1",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL],
  });
  assert.equal(h1.reloads, 0, "same asset_hash does not reload");

  // Reconnect with a CHANGED asset_hash stashes the prompt draft and calls platform.reload().
  h1.app.onSocketClosed();
  h1.app.onServer({
    type: "welcome",
    version: "0.2.0",
    build_id: "0.2.0-bbb-2",
    asset_hash: "hash-v2",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL],
  });
  assert.equal(h1.reloads, 1);
  assert.equal(storage.get("local/s1"), "unsent work in progress");

  // Fresh page after reload reads location hash, opens s1, and restores the stashed draft once.
  const h2 = createHarness(storage, h1.hash);
  h2.app.onServer({
    type: "welcome",
    version: "0.2.0",
    build_id: "0.2.0-bbb-2",
    asset_hash: "hash-v2",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL],
  });
  h2.app.onServer({ type: "notice", host: 0, notice: { type: "hello", version: "0.2.0", build_id: "0.2.0-bbb-2" } });
  h2.app.onServer({ type: "notice", host: 0, notice: { type: "opened", snapshot: makeSnapshot("s1") } });
  assert.equal(h2.prompt, "unsent work in progress", "stashed draft restored on reopen");
  assert.equal(storage.size, 0, "stashed draft consumed once");
});

test("ReloadAssets stashes draft and triggers platform.reload()", () => {
  const storage = new Map<string, string>();
  const h = createHarness(storage);

  h.app.onServer({
    type: "welcome",
    version: "0.2.0",
    asset_hash: "live-1",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL],
  });
  h.app.onServer({ type: "notice", host: 0, notice: { type: "hello", version: "0.2.0" } });
  h.app.onServer({ type: "notice", host: 0, notice: { type: "opened", snapshot: makeSnapshot("s9") } });
  h.prompt = "live reload draft";

  // Duplicate hash is ignored.
  h.app.onServer({ type: "reload_assets", asset_hash: "live-1" });
  assert.equal(h.reloads, 0);

  // Changed hash stashes draft and reloads.
  h.app.onServer({ type: "reload_assets", asset_hash: "live-2" });
  assert.equal(h.reloads, 1);
  assert.equal(storage.get("local/s9"), "live reload draft");
});

test(":restart, :restart all, and :restart web emit the expected ClientMsg values", () => {
  const storage = new Map<string, string>();
  const h = createHarness(storage);

  h.app.onServer({
    type: "welcome",
    version: "0.2.0",
    asset_hash: "h1",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL, REMOTE],
  });
  h.app.onServer({ type: "notice", host: 0, notice: { type: "hello", version: "0.2.0" } });
  h.app.onServer({ type: "notice", host: 1, notice: { type: "hello", version: "0.2.0" } });
  h.app.onServer({ type: "notice", host: 0, notice: { type: "opened", snapshot: makeSnapshot("s-local") } });
  h.sent.splice(0);

  // On local host: `:restart` restarts local hub + rdsh web.
  h.app.runCommand("restart");
  assert.deepEqual(h.sent.splice(0), [{ type: "restart", scope: "local" }]);

  // `:restart all` restarts all hubs + rdsh web.
  h.app.runCommand("restart all");
  assert.deepEqual(h.sent.splice(0), [{ type: "restart", scope: "all" }]);

  // `:restart web` restarts only rdsh web.
  h.app.runCommand("restart web");
  assert.deepEqual(h.sent.splice(0), [{ type: "restart", scope: "web" }]);

  // Invalid argument reports usage without sending anything.
  h.app.runCommand("restart bogus");
  assert.deepEqual(h.sent, []);
  assert.equal(h.app.flashErr, true);

  // Switch to a session on the remote host: `:restart` targets only the remote hub.
  h.app.pendingOpen = { host: 1, id: "s-remote" };
  h.app.onServer({ type: "notice", host: 1, notice: { type: "opened", snapshot: makeSnapshot("s-remote", "/srv") } });
  assert.equal(h.app.cur.host, 1);
  h.sent.splice(0);

  h.app.runCommand("restart");
  assert.deepEqual(h.sent.splice(0), [{ type: "request", host: 1, request: { type: "restart" } }]);

  // `restarting` with scope "web" reloads on the next Welcome even with unchanged asset_hash.
  h.prompt = "keep across web restart";
  h.app.onServer({ type: "restarting", scope: "web" });
  h.app.onSocketClosed();
  h.app.onServer({
    type: "welcome",
    version: "0.2.0",
    asset_hash: "h1",
    cwd: "/p",
    effort: "high",
    models: ["deepseek-flash"],
    hosts: [LOCAL, REMOTE],
  });
  assert.equal(h.reloads, 1);
  assert.equal(storage.get("box/s-remote"), "keep across web restart");
});
