import assert from "node:assert/strict";
import { test } from "node:test";
import { App } from "../src/app.ts";
import { Keys } from "../src/keys.ts";
import type { HostSpec, Notice, ProviderSummary, Request, SessionInfo } from "../src/proto.ts";
import { rail, type HostRail } from "../src/rail.ts";
import {
  buildWorkspaceItems,
  hasRemoteProviders,
  isRemoteWorkspace,
  isRunningState,
  parseWorkspaceSpec,
  workspaceBadge,
} from "../src/workspace.ts";

const LOCAL_PROVIDER: ProviderSummary = {
  name: "local",
  kind: "local",
  caps: { can_list: false, can_create: false, can_fork: false, can_park: false, can_remove: false },
  workspaces: [],
};

const FULL_REMOTE: ProviderSummary = {
  name: "niwo",
  kind: "vm",
  caps: { can_list: true, can_create: true, can_fork: true, can_park: true, can_remove: true },
  default_cwd: "/workspace",
  workspaces: [
    { provider: "niwo", id: "mcp-work", state: "running", detail: "2 vcpu" },
    { provider: "niwo", id: "sandbox", state: "parked", parent: "mcp-work" },
  ],
};

const READONLY_REMOTE: ProviderSummary = {
  name: "lab",
  kind: "container",
  caps: { can_list: true, can_create: false, can_fork: false, can_park: false, can_remove: false },
  workspaces: [{ provider: "lab", id: "shared", state: "running" }],
};

function setup(hosts: HostSpec[] = [{ local: true, name: "local", dir: "/p" }]) {
  const requests: { host: number; request: Request }[] = [];
  const app = new App(
    (m) => {
      if (m.type === "request") requests.push({ host: m.host, request: m.request });
    },
    () => {},
    { get: () => "", set() {} },
  );
  app.onServer({
    type: "welcome",
    version: "0.2.0",
    cwd: "/p",
    effort: "high",
    models: ["m1"],
    hosts,
  });
  hosts.forEach((_, i) => app.onNotice(i, { type: "hello", version: "0.2.0" }));
  app.onNotice(0, {
    type: "opened",
    snapshot: {
      session_id: "s1",
      model: "m1",
      cwd: "/p",
      history: [],
      turn: [],
      running: false,
      usage: { prompt_tokens: 0, completion_tokens: 0 },
    },
  });
  requests.splice(0);
  const keys = new Keys(app, { visibleRows: () => 24, form: { open: false } } as never, null!);
  const press = (k: string) => keys.handle({ key: k, ctrlKey: false, shiftKey: false, altKey: false });
  const type = (s: string) => {
    for (const ch of s) press(ch);
  };
  const notice = (n: Notice, host = 0) => app.onNotice(host, n);
  return { app, requests, notice, press, type };
}

test("workspace helpers format badges, detect remote providers, and parse specs", () => {
  assert.equal(workspaceBadge(undefined), null);
  assert.equal(workspaceBadge({ provider: "local", id: "default" }), null);
  assert.equal(workspaceBadge({ provider: "local", id: "default" }, true), "local");
  assert.equal(workspaceBadge({ provider: "niwo", id: "mcp-work", cwd: "/workspace" }), "niwo:mcp-work");

  assert.equal(isRemoteWorkspace(undefined), false);
  assert.equal(isRemoteWorkspace({ provider: "local", id: "default" }), false);
  assert.equal(isRemoteWorkspace({ provider: "niwo", id: "mcp-work" }), true);

  assert.equal(isRunningState("running"), true);
  assert.equal(isRunningState("Running"), true);
  assert.equal(isRunningState("parked"), false);

  assert.equal(hasRemoteProviders([LOCAL_PROVIDER]), false);
  assert.equal(hasRemoteProviders([LOCAL_PROVIDER, FULL_REMOTE]), true);

  assert.deepEqual(parseWorkspaceSpec("niwo:mcp-work"), { provider: "niwo", id: "mcp-work" });
  assert.equal(parseWorkspaceSpec("local"), null);
  assert.equal(parseWorkspaceSpec(":bad"), null);
  assert.equal(parseWorkspaceSpec("bad:"), null);

  const items = buildWorkspaceItems([LOCAL_PROVIDER, FULL_REMOTE, READONLY_REMOTE]);
  assert.deepEqual(
    items.map((it) => (it.kind === "local" ? "local" : it.kind === "attach" ? `${it.provider.name}:${it.workspace.id}` : `+${it.provider.name}`)),
    ["local", "niwo:mcp-work", "niwo:sandbox", "+niwo", "lab:shared"],
  );
});

test("workspaces state is stored per host, refreshed on reconnect, and tracked on sessions & traces", () => {
  const { app, requests, notice } = setup([
    { local: true, name: "local", dir: "/p" },
    { local: false, name: "box", dir: null },
  ]);

  notice({ type: "workspaces", providers: [LOCAL_PROVIDER, FULL_REMOTE] }, 0);
  notice({ type: "workspaces", providers: [LOCAL_PROVIDER] }, 1);
  assert.equal(app.hasRemoteProviders(0), true);
  assert.equal(app.hasRemoteProviders(1), false);

  // Reconnecting host 1 refreshes workspaces via list_workspaces.
  app.onServer({ type: "disconnected", host: 1, reason: "drop" });
  requests.splice(0);
  notice({ type: "hello", version: "0.2.0" }, 1);
  assert.ok(requests.some((r) => r.host === 1 && r.request.type === "list_workspaces"));

  // Opened snapshot carries workspace ref.
  const ws = { provider: "niwo", id: "mcp-work", cwd: "/workspace" };
  app.pendingOpen = { host: 0, id: "s2" };
  notice({
    type: "opened",
    snapshot: {
      session_id: "s2",
      model: "m1",
      cwd: "/workspace",
      workspace: ws,
      history: [],
      turn: [],
      running: false,
      usage: { prompt_tokens: 0, completion_tokens: 0 },
    },
  });
  assert.deepEqual(app.cur.workspace, ws);

  // Trace notice inherits workspace ref from recorded SessionInfo.
  const now = { secs_since_epoch: Math.floor(Date.now() / 1000), nanos_since_epoch: 0 };
  notice({
    type: "sessions",
    recorded: [{ id: "s3", path: "s3", modified: now, parent: null, cwd: "/workspace", workspace: ws, has_input: true, title: "remote task" }],
    open: [],
    running: [],
  });
  app.pendingOpen = { host: 0, id: "s3" };
  notice({ type: "trace", session_id: "s3", cwd: "/workspace", history: [] });
  assert.deepEqual(app.cur.workspace, ws);
});

test("rail carries session workspace refs and keeps remote workspace sessions visible under local cwd filter", () => {
  const now = Date.now();
  const modified = { secs_since_epoch: Math.floor(now / 1000), nanos_since_epoch: 0 };
  const recorded: SessionInfo[] = [
    { id: "loc-here", path: "loc-here", modified, parent: null, cwd: "/p", has_input: true, title: "local here" },
    { id: "loc-other", path: "loc-other", modified, parent: null, cwd: "/other", has_input: true, title: "local other" },
    {
      id: "rem-1",
      path: "rem-1",
      modified,
      parent: null,
      cwd: "/workspace",
      workspace: { provider: "niwo", id: "mcp-work", cwd: "/workspace" },
      has_input: true,
      title: "remote work",
    },
  ];
  const h: HostRail = { name: "local", connected: true, recorded, running: new Set(), live: new Map(), filter: "/p" };
  const { rows } = rail([h], false, now, () => false);
  assert.deepEqual(rows.map((r) => r.id), ["loc-here", "rem-1"]);
  assert.equal(workspaceBadge(rows[0].workspace), null);
  assert.equal(workspaceBadge(rows[1].workspace), "niwo:mcp-work");
});

test("local-only hosts keep 1-click new session frictionless; remote providers open the workspace picker", () => {
  const { app, requests, notice } = setup();
  notice({ type: "workspaces", providers: [LOCAL_PROVIDER] });

  app.startNew();
  assert.equal(app.workspaceView, null, "picker does not open when only local exists");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [{ type: "new", cwd: "/p" }]);

  notice({ type: "workspaces", providers: [LOCAL_PROVIDER, FULL_REMOTE] });
  app.startNew();
  assert.ok(app.workspaceView !== null, "picker opens when remote providers exist");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [{ type: "list_workspaces" }]);

  // :new local bypasses the picker directly.
  app.closeWorkspaces();
  app.runCommand("new local");
  assert.equal(app.workspaceView, null);
  assert.deepEqual(requests.splice(0).map((r) => r.request), [{ type: "new", cwd: "/p" }]);

  // :new provider:id attaches directly with provider.default_cwd.
  app.runCommand("new niwo:mcp-work");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "new", workspace: { provider: "niwo", id: "mcp-work", cwd: "/workspace" } },
  ]);
});

test("workspace picker supports attach, create, fork, park, remove, capability gating, and hit boxes", () => {
  const { app, requests, notice, press, type } = setup();
  notice({ type: "workspaces", providers: [LOCAL_PROVIDER, FULL_REMOTE, READONLY_REMOTE] });

  press("W");
  assert.ok(app.workspaceView !== null);
  requests.splice(0);
  app.relayout(100);

  // Header reflects capabilities; hit boxes match exact text columns.
  assert.match(app.rows[0].text, /Workspaces/);
  assert.match(app.rows[0].text, /n new · f fork · p park · x rm/);
  const wsPane = app.workspaceView!;
  for (const h of wsPane.hits) {
    const slice = app.rows[h.row].text.slice(h.start, h.end);
    const expected = h.act === "fork" ? "[fork]" : h.act === "park" ? "[park]" : "[rm]";
    assert.equal(slice, expected);
  }

  // Move to niwo:mcp-work (item 1) and attach via Enter.
  press("j");
  assert.equal(wsPane.sel, 1);
  press("Enter");
  assert.equal(app.workspaceView, null);
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "new", workspace: { provider: "niwo", id: "mcp-work", cwd: "/workspace" } },
  ]);

  // Reopen picker; test park on running vs parked workspace.
  press("W");
  requests.splice(0);
  app.relayout(100);
  press("j"); // niwo:mcp-work (running)
  press("p");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "park_workspace", provider: "niwo", id: "mcp-work" },
  ]);
  press("j"); // niwo:sandbox (parked)
  press("p");
  assert.deepEqual(requests.splice(0), [], "parked workspace does not send park_workspace");
  assert.match(app.flash ?? "", /parked/);

  // Test remove on removable workspace, and refusal on read-only provider.
  press("x");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "remove_workspace", provider: "niwo", id: "sandbox" },
  ]);
  press("j"); // + New workspace on niwo
  press("j"); // lab:shared (read-only)
  press("f");
  assert.deepEqual(requests.splice(0), []);
  assert.equal(app.flashErr, true);
  press("x");
  assert.deepEqual(requests.splice(0), []);
  assert.equal(app.flashErr, true);

  // Test fork via f on niwo:mcp-work -> prompt -> broadcast confirms -> auto-opens session in fork.
  press("g");
  press("j"); // niwo:mcp-work
  press("f");
  assert.equal(app.modeState.kind, "ws_prompt");
  type("feat-fork");
  press("Enter");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "fork_workspace", provider: "niwo", src: "mcp-work", dst: "feat-fork" },
  ]);
  // Broadcast without the fork yet does NOT trigger open.
  notice({ type: "workspaces", providers: [LOCAL_PROVIDER, FULL_REMOTE] });
  assert.deepEqual(requests.splice(0), []);
  // Broadcast containing feat-fork closes picker and opens session in fork.
  notice({
    type: "workspaces",
    providers: [
      LOCAL_PROVIDER,
      {
        ...FULL_REMOTE,
        workspaces: [...FULL_REMOTE.workspaces, { provider: "niwo", id: "feat-fork", state: "parked", parent: "mcp-work" }],
      },
    ],
  });
  assert.equal(app.workspaceView, null);
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "new", workspace: { provider: "niwo", id: "feat-fork", cwd: "/workspace" } },
  ]);

  // Test create via n -> prompt -> error clears pending open.
  press("W");
  requests.splice(0);
  app.relayout(100);
  press("n");
  assert.equal(app.modeState.kind, "ws_prompt");
  type("new-box");
  press("Enter");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "create_workspace", provider: "niwo", id: "new-box" },
  ]);
  notice({ type: "error", session_id: null, message: "already exists" });
  notice({
    type: "workspaces",
    providers: [
      LOCAL_PROVIDER,
      { ...FULL_REMOTE, workspaces: [...FULL_REMOTE.workspaces, { provider: "niwo", id: "new-box", state: "parked" }] },
    ],
  });
  assert.deepEqual(requests.splice(0), [], "error cleared pending auto-open");
});

test(":ws commands act on the active session workspace and respect capabilities", () => {
  const { app, requests, notice, press, type } = setup();
  notice({ type: "workspaces", providers: [LOCAL_PROVIDER, FULL_REMOTE] });

  // Local session cannot be forked or parked.
  app.runCommand("ws fork branch-x");
  assert.equal(app.flashErr, true);
  assert.deepEqual(requests.splice(0), []);

  // Switch active session to a remote workspace.
  app.pendingOpen = { host: 0, id: "s-rem" };
  notice({
    type: "opened",
    snapshot: {
      session_id: "s-rem",
      model: "m1",
      cwd: "/workspace",
      workspace: { provider: "niwo", id: "mcp-work", cwd: "/workspace" },
      history: [],
      turn: [],
      running: false,
      usage: { prompt_tokens: 0, completion_tokens: 0 },
    },
  });

  app.runCommand("ws park");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "park_workspace", provider: "niwo", id: "mcp-work" },
  ]);

  app.runCommand("ws fork");
  assert.equal(app.modeState.kind, "ws_prompt");
  type("child-1");
  press("Enter");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [
    { type: "fork_workspace", provider: "niwo", src: "mcp-work", dst: "child-1" },
  ]);

  app.runCommand("ws refresh");
  assert.deepEqual(requests.splice(0).map((r) => r.request), [{ type: "list_workspaces" }]);
});
