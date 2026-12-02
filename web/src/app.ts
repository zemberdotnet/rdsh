import { dispatchCommand } from "./commands.ts";
import { composeMessage, type Anchor } from "./comments.ts";
import { FileView } from "./fileview.ts";
import { HostStore, type Host } from "./hosts.ts";
import { isEntryAnimating, layout, parseFileHref, type Diagram, type Row } from "./layout.ts";
import {
  createCommentQueuePane,
  createFilePane,
  createListPane,
  createWorkspacePane,
  listRows,
  PaneStack,
  queueRows,
  workspaceRows,
  type CommentQueuePane,
  type ListItem,
  type ListPane,
  type OverlayPane,
  type WorkspaceAction,
  type WorkspacePane,
} from "./panes.ts";
import { PathCompleter, PathResolver } from "./paths.ts";
import { browserPlatform, type Platform } from "./platform.ts";
import {
  EFFORTS,
  millis,
  type Answer,
  type ClientMsg,
  type Effort,
  type Notice,
  type ProviderSummary,
  type Request,
  type ServerMsg,
  type Snapshot,
  type WorkspaceRef,
} from "./proto.ts";
import { rail, type RailRow } from "./rail.ts";
import { SessionView, type Cursor, type Hooks } from "./session.ts";
import {
  buildWorkspaceItems,
  findWorkspaceInfo,
  hasRemoteProviders as hasRemote,
  isRemoteWorkspace,
  isRunningState,
  remoteProviders,
} from "./workspace.ts";

export type { Host, ListItem, ListPane, CommentQueuePane, WorkspacePane, WorkspaceAction, OverlayPane, Platform };
export { browserPlatform, PaneStack };

export type ModeKind = "normal" | "insert" | "command" | "search" | "visual" | "vline" | "diagram" | "form" | "comment" | "ws_prompt";
export type Mode = ModeKind;

export type CommentTarget =
  | { kind: "new"; anchor: Anchor }
  | { kind: "edit"; index: number };

export type ModeState =
  | { kind: "normal" }
  | { kind: "insert" }
  | { kind: "form" }
  | { kind: "command"; text: string }
  | { kind: "search"; text: string; forward: boolean }
  | { kind: "visual"; anchor: { row: number; col: number } }
  | { kind: "vline"; anchor: { row: number; col: number } }
  | { kind: "diagram"; diagram: Diagram }
  | { kind: "comment"; target: CommentTarget }
  | { kind: "ws_prompt"; action: "create" | "fork"; host: number; provider: string; src?: string; text: string };

const sessionKey = (host: number, id: string) => `${host}\u0000${id}`;

export class App {
  readonly hostStore = new HostStore();
  readonly panes = new PaneStack();
  readonly platform: Platform;

  cwd = "";
  models: string[] = [];
  effort: Effort = "high";
  version = "";
  buildId = "";
  assetHash: string | null = null;
  connected = false;
  private pendingReload = false;

  views = new Map<string, SessionView>();
  previews = new Map<string, { modified: number | null; view: SessionView }>();
  previewRequested = new Set<string>();
  cur: SessionView = placeholder("connecting…");
  /** The next matching `opened`/`trace` becomes the session on screen. */
  pendingOpen: { host: number; id: string | null } | null = null;

  railOpen = true;
  railFocus = false;
  railSel: { host: number; id: string; header: boolean } | null = null;
  showStale = false;
  railRows: RailRow[] = [];
  railHidden = 0;

  modeState: ModeState = { kind: "normal" };
  count: number | null = null;
  pending: string | null = null;
  searchDir = true;
  lastSearch: string | null = null;
  flash: string | null = null;
  flashErr = false;
  spin = 0;
  help = false;
  history: string[] = [];
  histPos: number | null = null;

  rows: Row[] = [];
  cols = 80;
  visibleRows = 24;

  private out: (m: ClientMsg) => void;
  redraw: () => void;
  prompt: { get(): string; set(s: string): void };
  private pathResolver = new PathResolver();
  private pathCompleter = new PathCompleter();
  private pendingFile: { host: number; cwd: string; line?: number } | null = null;
  private pendingFiles: { host: number; cwd: string } | null = null;
  /** Newly created/forked workspace waiting for its `workspaces` broadcast to open a session. */
  private pendingWorkspaceOpen: { host: number; provider: string; id: string } | null = null;
  /** Sessions left by opening a subagent from the chat; Ctrl-o (or q in the trace) returns. */
  private back: SessionView[] = [];
  private layoutCache: { view: SessionView; v: number; cols: number; epoch: number; spin: number; animating: boolean; rows: Row[] } | null = null;

  constructor(
    out: (m: ClientMsg) => void,
    redraw: () => void,
    prompt: { get(): string; set(s: string): void },
    platform: Partial<Platform> = {},
  ) {
    this.out = out;
    this.redraw = redraw;
    this.prompt = prompt;
    this.platform = browserPlatform(platform);
  }

  get hosts(): Host[] { return this.hostStore.list; }
  set hosts(list: Host[]) { this.hostStore.list = list; }

  get mode(): ModeKind { return this.modeState.kind; }

  get file(): FileView | null {
    const p = this.panes.top();
    return p?.kind === "file" ? p.view : null;
  }

  get listView(): ListPane | null {
    const p = this.panes.top();
    return p?.kind === "list" ? p : null;
  }

  get queueView(): CommentQueuePane | null {
    const p = this.panes.top();
    return p?.kind === "queue" ? p : null;
  }

  get workspaceView(): WorkspacePane | null {
    const p = this.panes.top();
    return p?.kind === "workspaces" ? p : null;
  }

  providers(host = this.cur.host): ProviderSummary[] {
    return this.hostStore.providers(host);
  }

  hasRemoteProviders(host = this.cur.host): boolean {
    return hasRemote(this.providers(host));
  }

  get openUrl(): Platform["openUrl"] { return this.platform.openUrl; }
  set openUrl(fn: Platform["openUrl"]) { this.platform.openUrl = fn; }

  get choosePath(): Platform["choosePath"] { return this.platform.choosePath; }
  set choosePath(fn: Platform["choosePath"]) { this.platform.choosePath = fn; }

  get diagramErrors(): Platform["diagramErrors"] { return this.platform.diagramErrors; }
  set diagramErrors(fn: Platform["diagramErrors"]) { this.platform.diagramErrors = fn; }

  enterNormal() { this.modeState = { kind: "normal" }; }
  enterInsert() { this.modeState = { kind: "insert" }; }
  enterForm() { this.modeState = { kind: "form" }; }
  enterCommand() { this.modeState = { kind: "command", text: "" }; }
  enterSearch(forward: boolean) {
    this.searchDir = forward;
    this.modeState = { kind: "search", text: "", forward };
  }
  enterVisual(linewise: boolean, anchor: { row: number; col: number }) {
    this.modeState = { kind: linewise ? "vline" : "visual", anchor };
  }
  switchVisual(linewise: boolean) {
    if (this.modeState.kind === "visual" || this.modeState.kind === "vline") {
      this.modeState = { kind: linewise ? "vline" : "visual", anchor: this.modeState.anchor };
    }
  }
  enterDiagram(diagram: Diagram) { this.modeState = { kind: "diagram", diagram }; }
  setMinibuf(text: string) {
    if (this.modeState.kind === "command") this.modeState = { kind: "command", text };
    else if (this.modeState.kind === "search") this.modeState = { kind: "search", text, forward: this.modeState.forward };
    else if (this.modeState.kind === "ws_prompt") this.modeState = { ...this.modeState, text };
  }

  request(host: number, request: Request): boolean {
    const h = this.hostStore.get(host);
    if (!h || !h.connected || !this.connected) {
      this.setFlash(`not connected to ${h?.name ?? "that host"}`, true);
      return false;
    }
    this.out({ type: "request", host, request });
    return true;
  }

  setFlash(s: string | null, err = false) {
    this.flash = s;
    this.flashErr = err;
  }

  copyText(text: string, what: string) {
    this.platform.copy(text).then(
      () => this.setFlash(`copied ${what}`),
      () => this.setFlash("the browser refused the clipboard", true),
    ).finally(() => this.redraw());
  }

  hooks(host: number): Hooks {
    return {
      subStarted: (id, parent, title) => this.hostStore.subStarted(host, id, parent, title),
      subState: (id, state) => this.hostStore.subState(host, id, state),
    };
  }

  onSocketClosed() {
    this.connected = false;
    this.pendingWorkspaceOpen = null;
    this.hostStore.disconnectAll();
    this.clearQueues();
  }

  onServer(m: ServerMsg) {
    switch (m.type) {
      case "welcome": {
        const reconnect = this.hosts.length > 0;
        const nextHash = m.asset_hash ?? null;
        const assetsChanged = this.assetHash !== null && nextHash !== null && nextHash !== this.assetHash;
        if (nextHash !== null) this.assetHash = nextHash;
        if (m.build_id) this.buildId = m.build_id;
        if (assetsChanged || this.pendingReload) {
          this.pendingReload = false;
          this.stashDraftsAndReload();
          return;
        }
        const was = this.cur.id ? { host: this.hosts[this.cur.host]?.name, id: this.cur.id, readOnly: this.cur.readOnly } : null;
        this.connected = true;
        this.version = m.version;
        this.cwd = m.cwd;
        this.models = m.models;
        if (!reconnect) this.effort = m.effort;
        this.clearQueues();
        this.hostStore.reset(m.hosts, this.cwd);
        this.views.clear();
        this.previews.clear();
        this.previewRequested.clear();
        this.layoutCache = null;
        const want = was ?? parseHash(this.platform.readHash());
        const host = want?.host ? this.hostStore.findByName(want.host) : -1;
        if (want && host >= 0) {
          this.pendingOpen = { host, id: want.id };
          this.hostStore.queueOpen(host, want.id, !!want.readOnly);
        } else {
          this.pendingOpen = { host: 0, id: null };
          this.hostStore.queueNew(0, this.cwd);
        }
        if (reconnect) this.setFlash("reconnected");
        break;
      }
      case "host_added": {
        const i = this.hostStore.add(m.host, this.cwd);
        this.setFlash(`added ${m.host.name} — starting a session…`);
        this.pendingOpen = { host: i, id: null };
        this.hostStore.queueNew(i, this.cwd);
        break;
      }
      case "notice":
        this.onNotice(m.host, m.notice);
        break;
      case "disconnected": {
        const h = this.hostStore.onDisconnected(m.host);
        if (!h) break;
        if (this.pendingWorkspaceOpen?.host === m.host) this.pendingWorkspaceOpen = null;
        for (const v of this.views.values()) if (v.host === m.host) v.running = false;
        this.clearQueues(m.host);
        this.setFlash(m.reason ? `${h.name}: ${m.reason}` : `lost the connection to ${h.name} — reconnecting…`, true);
        break;
      }
      case "reload_assets": {
        if (m.asset_hash && m.asset_hash === this.assetHash) break;
        if (m.asset_hash) this.assetHash = m.asset_hash;
        this.setFlash("assets updated — reloading…");
        this.stashDraftsAndReload();
        return;
      }
      case "restarting": {
        if (m.scope === "web") this.pendingReload = true;
        this.setFlash(
          m.scope === "web"
            ? "rdsh web is restarting…"
            : m.scope === "all"
              ? "restarting all hubs and rdsh web…"
              : "restarting local hub and rdsh web…",
        );
        break;
      }
      case "error":
        this.setFlash(m.message, true);
        break;
    }
    this.redraw();
  }

  private draftKey(host: number, id: string): string | null {
    if (!id) return null;
    const name = this.hosts[host]?.name ?? "local";
    return `${name}/${id}`;
  }

  private stashDraftsAndReload() {
    const curText = this.prompt.get();
    if (this.cur.id) {
      this.cur.draft = curText;
      const key = this.draftKey(this.cur.host, this.cur.id);
      if (key && curText) this.platform.stashDraft(key, curText);
    }
    for (const v of this.views.values()) {
      if (v === this.cur || !v.id || !v.draft) continue;
      const key = this.draftKey(v.host, v.id);
      if (key) this.platform.stashDraft(key, v.draft);
    }
    this.platform.reload();
  }

  clearQueues(host?: number) {
    // A hub may reuse turn IDs after restarting. Keep the text, but not the edit target.
    for (const v of [this.cur, ...this.views.values()]) {
      if (host !== undefined && v.host !== host) continue;
      v.queued = [];
      v.queueEdit = null;
    }
  }

  newSessionDir(host: number): string | null {
    return this.hostStore.newSessionDir(host, this.cwd);
  }

  onNotice(host: number, n: Notice) {
    const h = this.hostStore.get(host);
    if (!h) return;
    switch (n.type) {
      case "hello": {
        const res = this.hostStore.onHello(host, n.version);
        if (!res) break;
        this.request(host, { type: "watch_queue" });
        if (res.reconnected) {
          this.request(host, { type: "list_workspaces" });
          for (const v of this.views.values()) {
            if (v.host === host && !v.readOnly && v.id) this.request(host, { type: "open", session_id: v.id });
          }
          this.setFlash(`reconnected to ${res.host.name}`);
        }
        for (const req of res.waiting) this.request(host, req);
        break;
      }
      case "restarting":
        this.setFlash(`${h.name} is draining and will restart`);
        break;
      case "sessions": {
        const modified = new Map(n.recorded.map((s) => [s.id, millis(s.modified)]));
        for (const [k, p] of this.previews) {
          const [hh, id] = k.split("\u0000");
          if (Number(hh) === host && modified.get(id) !== p.modified) this.previews.delete(k);
        }
        this.hostStore.updateSessions(host, n.recorded, n.open, n.running);
        break;
      }
      case "workspaces": {
        this.hostStore.updateWorkspaces(host, n.providers);
        const want = this.pendingWorkspaceOpen;
        if (want && want.host === host) {
          const prov = n.providers.find((p) => p.name === want.provider);
          if (prov && (!prov.caps.can_list || prov.workspaces.some((w) => w.id === want.id))) {
            this.pendingWorkspaceOpen = null;
            this.closeWorkspaces();
            this.openWorkspaceSession(host, want.provider, want.id);
          }
        }
        break;
      }
      case "opened":
        this.install(host, n.snapshot, this.claims(host, n.snapshot.session_id), false);
        break;
      case "trace": {
        this.previewRequested.delete(sessionKey(host, n.session_id));
        const snap: Snapshot = {
          session_id: n.session_id,
          model: "trace",
          cwd: n.cwd,
          workspace: this.hostStore.recordedWorkspace(host, n.session_id),
          history: n.history,
          turn: [],
          running: false,
          usage: { prompt_tokens: 0, completion_tokens: 0 },
        };
        if (this.claims(host, n.session_id)) {
          this.previews.delete(sessionKey(host, n.session_id));
          this.install(host, snap, true, true);
        } else {
          const view = SessionView.fromSnapshot(host, snap, this.hooks(host));
          view.readOnly = true;
          this.previews.set(sessionKey(host, n.session_id), { modified: this.hostStore.recordedModified(host, n.session_id), view });
        }
        break;
      }
      case "queue": {
        const v = this.views.get(sessionKey(host, n.session_id));
        if (v) v.queued = n.queued;
        break;
      }
      case "queue_edited": {
        const v = this.views.get(sessionKey(host, n.session_id));
        if (v) this.onQueueEdited(v, n.turn_id, n.updated);
        break;
      }
      case "event": {
        const v = this.views.get(sessionKey(host, n.session_id));
        if (v) v.apply(n.event, this.hooks(host));
        break;
      }
      case "path_completions":
        this.pathCompleter.onCompletions(
          host,
          n.request_id,
          n.paths,
          this.cur,
          (paths, pick) => this.platform.choosePath(paths, pick),
          (msg) => this.setFlash(msg),
          () => this.redraw(),
        );
        break;
      case "resolved_paths":
        this.pathResolver.onResolved(host, n.request_id, n.cwd, n.found);
        break;
      case "file": {
        const want = this.pendingFile;
        if (want && want.host === host) {
          this.pendingFile = null;
          this.panes.pushOrReplaceTop(createFilePane(new FileView(host, want.cwd, n.file, want.line)));
          this.enterNormal();
        } else {
          const fp = this.panes.findTop("file");
          if (fp && fp.view.host === host) {
            fp.view.replace(n.file);
            if (fp.view.base === "default" && !n.file.base) {
              fp.view.base = "head";
              this.setFlash("no default branch (origin/HEAD, origin/main, origin/master); showing HEAD");
            }
          }
        }
        break;
      }
      case "changed_files": {
        const want = this.pendingFiles;
        if (!want || want.host !== host || want.cwd !== n.cwd) break;
        this.pendingFiles = null;
        if (!n.files.length) {
          this.setFlash("no uncommitted changes");
          break;
        }
        this.openList(
          `Changed files — ${n.files.length}`,
          "Enter opens · j/k · q back",
          n.files.map(([st, p]) => ({ label: p, detail: st })),
          0,
          (i) => {
            this.openFile(n.files[i][1]);
            return false;
          },
        );
        break;
      }
      case "error":
        this.pendingOpen = null;
        if (this.pendingWorkspaceOpen?.host === host) this.pendingWorkspaceOpen = null;
        this.setFlash(this.hosts.length > 1 ? `${h.name}: ${n.message}` : n.message, true);
        break;
    }
  }

  private claims(host: number, id: string): boolean {
    const p = this.pendingOpen;
    const hit = !!p && p.host === host && (p.id == null || id.startsWith(p.id) || p.id === "last");
    if (hit) this.pendingOpen = null;
    return hit;
  }

  private install(host: number, snap: Snapshot, makeCurrent: boolean, readOnly: boolean) {
    const k = sessionKey(host, snap.session_id);
    const old = this.views.get(k);
    const fresh = SessionView.fromSnapshot(host, snap, this.hooks(host));
    fresh.readOnly = readOnly;
    const previous = old ?? (this.cur.host === host && this.cur.id === snap.session_id ? this.cur : undefined);
    if (previous) {
      fresh.draft = previous === this.cur ? this.prompt.get() : previous.draft;
      fresh.cur = previous.cur;
      fresh.hasInput ||= previous.hasInput;
      if (!readOnly) fresh.queueEdit = previous.queueEdit;
    } else if (!readOnly) {
      const key = this.draftKey(host, snap.session_id);
      const stashed = key ? this.platform.takeDraft(key) : null;
      if (stashed) fresh.draft = stashed;
    }
    this.views.set(k, fresh);
    if (makeCurrent || old === this.cur) this.show(fresh);
  }

  show(v: SessionView) {
    if (this.cur !== v) {
      this.cur.draft = this.prompt.get();
      if (!v.draft && !v.readOnly && v.id) {
        const key = this.draftKey(v.host, v.id);
        const stashed = key ? this.platform.takeDraft(key) : null;
        if (stashed) v.draft = stashed;
      }
      this.prompt.set(v.draft);
    }
    this.cur = v;
    this.railFocus = false;
    this.railSel = { host: v.host, id: v.id, header: false };
    if (this.mode !== "insert") this.enterNormal();
    const name = this.hosts[v.host]?.name ?? "local";
    const hash = `#${encodeURIComponent(name)}/${encodeURIComponent(v.id)}${v.readOnly ? "/trace" : ""}`;
    this.platform.writeHash(hash);
  }

  refreshRail() {
    const keep = (r: RailRow) =>
      (r.host === this.cur.host && r.id === this.cur.id) || (!!this.railSel && r.host === this.railSel.host && r.id === this.railSel.id);
    const { rows, hidden } = rail(this.hosts, this.showStale, Date.now(), keep);
    this.railRows = rows;
    this.railHidden = hidden;
  }

  railIndex(): number {
    const s = this.railSel;
    if (!s) return Math.max(0, this.railRows.findIndex((r) => r.host === this.cur.host && r.id === this.cur.id));
    const i = this.railRows.findIndex((r) => r.host === s.host && r.header === s.header && r.id === s.id);
    return i >= 0 ? i : Math.max(0, this.railRows.findIndex((r) => r.host === this.cur.host && r.id === this.cur.id));
  }

  selectRail(i: number) {
    const r = this.railRows[Math.max(0, Math.min(i, this.railRows.length - 1))];
    if (r) this.railSel = { host: r.host, id: r.id, header: r.header };
    this.requestPreview();
  }

  focusRail(on: boolean) {
    if (on) {
      this.railOpen = true;
      if (!this.railFocus) this.railSel = { host: this.cur.host, id: this.cur.id, header: false };
      this.enterNormal();
    }
    this.railFocus = on && this.railOpen;
    this.requestPreview();
  }

  shown(): SessionView {
    const s = this.railSel;
    if (!this.railFocus || !s || s.header || (s.host === this.cur.host && s.id === this.cur.id)) return this.cur;
    const k = sessionKey(s.host, s.id);
    return this.views.get(k) ?? this.previews.get(k)?.view ?? placeholder(`loading ${s.id}…`, s.host);
  }

  previewing(): boolean {
    return this.shown() !== this.cur;
  }

  private requestPreview() {
    const s = this.railSel;
    if (!this.railFocus || !s || s.header || (s.host === this.cur.host && s.id === this.cur.id)) return;
    const k = sessionKey(s.host, s.id);
    if (this.views.has(k) || this.previews.has(k) || this.previewRequested.has(k)) return;
    this.previewRequested.add(k);
    this.request(s.host, { type: "read_trace", session_id: s.id });
  }

  openSubagent(id: string) {
    const host = this.cur.host;
    const k = sessionKey(host, id);
    const from = this.cur;
    const ready = this.views.get(k) ?? this.previews.get(k)?.view;
    if (ready) {
      this.previews.delete(k);
      this.views.set(k, ready);
      this.show(ready);
    } else {
      this.pendingOpen = { host, id };
      this.setFlash(`loading subagent ${id}… (Ctrl-o returns)`);
      this.previewRequested.add(k);
      this.request(host, { type: "read_trace", session_id: id });
    }
    if (this.back[this.back.length - 1] !== from) this.back.push(from);
  }

  goBack(): boolean {
    const v = this.back.pop();
    if (!v) return false;
    this.show(v);
    return true;
  }

  openSelected() {
    const r = this.railRows[this.railIndex()];
    this.railFocus = false;
    this.enterNormal();
    if (!r) return;
    if (r.header) {
      return this.startNew(r.host);
    }
    if (r.host === this.cur.host && r.id === this.cur.id) return;
    const k = sessionKey(r.host, r.id);
    const open = this.views.get(k);
    if (open) return this.show(open);
    const pre = this.previews.get(k);
    if (r.depth > 0 && pre) {
      this.previews.delete(k);
      this.views.set(k, pre.view);
      return this.show(pre.view);
    }
    this.pendingOpen = { host: r.host, id: r.id };
    if (r.depth === 0) {
      this.setFlash(`opening ${r.id}…`);
      this.request(r.host, { type: "open", session_id: r.id });
    } else {
      this.setFlash(`loading subagent trace ${r.id}…`);
      if (!this.previewRequested.has(k)) {
        this.previewRequested.add(k);
        this.request(r.host, { type: "read_trace", session_id: r.id });
      }
    }
  }

  newSession(host = this.cur.host) {
    this.pendingOpen = { host, id: null };
    if (this.request(host, { type: "new", cwd: this.newSessionDir(host) })) {
      const name = this.hosts[host]?.name;
      if (this.hosts.length > 1 && name) this.setFlash(`starting a session on ${name}…`);
    }
  }

  startNew(host = this.cur.host) {
    if (this.hasRemoteProviders(host)) this.openWorkspaces(host);
    else this.newSession(host);
  }

  refreshWorkspaces(host = this.cur.host) {
    this.request(host, { type: "list_workspaces" });
  }

  openWorkspaces(host = this.cur.host) {
    this.railFocus = false;
    this.panes.pushOrReplaceTop(createWorkspacePane(host));
    this.enterNormal();
    this.request(host, { type: "list_workspaces" });
  }

  closeWorkspaces() {
    this.panes.popKind("workspaces");
  }

  openWorkspaceSession(host: number, provider: string, id: string, cwd?: string) {
    const p = this.hostStore.findProvider(host, provider);
    const resolvedCwd = cwd ?? p?.default_cwd;
    const workspace: WorkspaceRef = resolvedCwd !== undefined ? { provider, id, cwd: resolvedCwd } : { provider, id };
    this.pendingOpen = { host, id: null };
    if (this.request(host, { type: "new", workspace })) {
      this.setFlash(`opening ${provider}:${id}…`);
    }
  }

  promptCreateWorkspace(host: number, provider: string) {
    const p = this.hostStore.findProvider(host, provider);
    if (p && !p.caps.can_create) {
      this.setFlash(`${provider} does not support creating workspaces`, true);
      return;
    }
    this.railFocus = false;
    this.modeState = { kind: "ws_prompt", action: "create", host, provider, text: "" };
  }

  promptForkWorkspace(host: number, provider: string, src: string) {
    const p = this.hostStore.findProvider(host, provider);
    if (p && !p.caps.can_fork) {
      this.setFlash(`${provider} does not support forking workspaces`, true);
      return;
    }
    this.railFocus = false;
    this.modeState = { kind: "ws_prompt", action: "fork", host, provider, src, text: "" };
  }

  submitWorkspacePrompt() {
    const m = this.modeState;
    if (m.kind !== "ws_prompt") return;
    const id = m.text.trim();
    this.enterNormal();
    if (!id) {
      this.setFlash("workspace id cannot be empty", true);
      return;
    }
    if (m.action === "create") this.createWorkspace(m.host, m.provider, id);
    else if (m.src) this.forkWorkspace(m.host, m.provider, m.src, id);
  }

  createWorkspace(host: number, provider: string, id: string) {
    const p = this.hostStore.findProvider(host, provider);
    if (p && !p.caps.can_create) {
      this.setFlash(`${provider} does not support creating workspaces`, true);
      return;
    }
    this.pendingWorkspaceOpen = { host, provider, id };
    if (this.request(host, { type: "create_workspace", provider, id })) {
      this.setFlash(`creating workspace ${provider}:${id}…`);
    } else {
      this.pendingWorkspaceOpen = null;
    }
  }

  forkWorkspace(host: number, provider: string, src: string, dst: string) {
    const p = this.hostStore.findProvider(host, provider);
    if (p && !p.caps.can_fork) {
      this.setFlash(`${provider} does not support forking workspaces`, true);
      return;
    }
    this.pendingWorkspaceOpen = { host, provider, id: dst };
    if (this.request(host, { type: "fork_workspace", provider, src, dst })) {
      this.setFlash(`forking ${provider}:${src} → ${dst}…`);
    } else {
      this.pendingWorkspaceOpen = null;
    }
  }

  parkWorkspace(host: number, provider: string, id: string) {
    const p = this.hostStore.findProvider(host, provider);
    if (p && !p.caps.can_park) {
      this.setFlash(`${provider} does not support parking workspaces`, true);
      return;
    }
    if (this.request(host, { type: "park_workspace", provider, id })) {
      this.setFlash(`parking ${provider}:${id}…`);
    }
  }

  removeWorkspace(host: number, provider: string, id: string) {
    const p = this.hostStore.findProvider(host, provider);
    if (p && !p.caps.can_remove) {
      this.setFlash(`${provider} does not support removing workspaces`, true);
      return;
    }
    if (this.request(host, { type: "remove_workspace", provider, id })) {
      this.setFlash(`removing ${provider}:${id}…`);
    }
  }

  forkActiveWorkspace(dst?: string) {
    const v = this.shown();
    if (!isRemoteWorkspace(v.workspace)) {
      this.setFlash("active session is not in a remote workspace", true);
      return;
    }
    const found = findWorkspaceInfo(this.providers(v.host), v.workspace);
    if (found && !found.provider.caps.can_fork) {
      this.setFlash(`${v.workspace.provider} does not support forking workspaces`, true);
      return;
    }
    if (dst) this.forkWorkspace(v.host, v.workspace.provider, v.workspace.id, dst);
    else this.promptForkWorkspace(v.host, v.workspace.provider, v.workspace.id);
  }

  parkActiveWorkspace() {
    const v = this.shown();
    if (!isRemoteWorkspace(v.workspace)) {
      this.setFlash("active session is not in a remote workspace", true);
      return;
    }
    const found = findWorkspaceInfo(this.providers(v.host), v.workspace);
    if (found && !found.provider.caps.can_park) {
      this.setFlash(`${v.workspace.provider} does not support parking workspaces`, true);
      return;
    }
    if (found?.info && !isRunningState(found.info.state)) {
      this.setFlash(`${v.workspace.provider}:${v.workspace.id} is already ${found.info.state}`);
      return;
    }
    this.parkWorkspace(v.host, v.workspace.provider, v.workspace.id);
  }

  workspaceAction(act: WorkspaceAction) {
    const w = this.workspaceView;
    if (!w) return;
    const providers = this.providers(w.host);
    const items = buildWorkspaceItems(providers);
    w.items = items;
    if (!items.length) return;
    w.sel = Math.max(0, Math.min(w.sel, items.length - 1));
    const item = items[w.sel];
    if (act === "open") {
      if (item.kind === "local") {
        this.closeWorkspaces();
        this.newSession(w.host);
      } else if (item.kind === "attach") {
        this.closeWorkspaces();
        this.openWorkspaceSession(w.host, item.provider.name, item.workspace.id);
      } else {
        this.promptCreateWorkspace(w.host, item.provider.name);
      }
      return;
    }
    if (act === "create") {
      const target =
        item.kind !== "local" && item.provider.caps.can_create
          ? item.provider
          : remoteProviders(providers).find((p) => p.caps.can_create);
      if (!target) {
        this.setFlash("no workspace provider supports creating workspaces", true);
        return;
      }
      this.promptCreateWorkspace(w.host, target.name);
      return;
    }
    if (item.kind !== "attach") {
      this.setFlash(`select a workspace to ${act}`, true);
      return;
    }
    const { provider, workspace } = item;
    if (act === "fork") {
      if (!provider.caps.can_fork) return this.setFlash(`${provider.name} does not support forking`, true);
      this.promptForkWorkspace(w.host, provider.name, workspace.id);
    } else if (act === "park") {
      if (!provider.caps.can_park) return this.setFlash(`${provider.name} does not support parking`, true);
      if (!isRunningState(workspace.state)) return this.setFlash(`${provider.name}:${workspace.id} is ${workspace.state}`);
      this.parkWorkspace(w.host, provider.name, workspace.id);
    } else if (act === "remove") {
      if (!provider.caps.can_remove) return this.setFlash(`${provider.name} does not support removing`, true);
      this.removeWorkspace(w.host, provider.name, workspace.id);
    }
  }

  answer(answer: Answer) {
    const v = this.cur;
    if (!v.question) return;
    this.request(v.host, { type: "answer", session_id: v.id, question_id: v.question.callId, answer });
    this.setFlash(answer.type === "dismissed" ? "form dismissed" : "answer sent");
  }

  recallQueued(older: boolean): boolean {
    const v = this.cur;
    if (v.readOnly) return false;
    const edit = v.queueEdit;
    let i: number;
    if (edit) {
      if (edit.submitted !== null || this.prompt.get() !== edit.original) return false;
      const at = v.queued.findIndex((t) => t.id === edit.id);
      if (older && at === -1) return true;
      i = older ? Math.max(0, at - 1) : at + 1;
      if (i === v.queued.length) {
        this.discardQueueEdit();
        return true;
      }
    } else {
      if (!older || this.prompt.get() || !v.queued.length) return false;
      i = v.queued.length - 1;
    }
    const turn = v.queued[i];
    if (edit?.id !== turn.id) {
      this.histPos = null;
      v.queueEdit = { id: turn.id, original: turn.text, submitted: null };
      this.prompt.set(turn.text);
    }
    return true;
  }

  discardQueueEdit(): boolean {
    const v = this.cur;
    if (!v.queueEdit) return false;
    if (v.queueEdit.submitted !== null) {
      this.setFlash("edit already sent — waiting for the hub");
    } else {
      v.queueEdit = null;
      this.prompt.set("");
    }
    return true;
  }

  private onQueueEdited(v: SessionView, id: number, updated: boolean) {
    const edit = v.queueEdit;
    if (!edit || edit.id !== id || edit.submitted === null) return;
    v.queueEdit = null;
    if (!updated) {
      const msg = "queued turn already started — edit kept as an unsent draft";
      this.setFlash(v === this.cur ? msg : `${v.id}: ${msg}`, true);
    } else {
      if (edit.now && v.running) this.runQueuedNow(v, v.queued.length);
      const text = v === this.cur ? this.prompt.get() : v.draft;
      if (text === edit.submitted) {
        v.draft = "";
        if (v === this.cur) this.prompt.set("");
      }
    }
  }

  submit() {
    const v = this.cur;
    let text = this.prompt.get().trim();
    if (v.queueEdit) {
      const edit = v.queueEdit;
      if (edit.submitted !== null) return this.setFlash("edit already sent — waiting for the hub");
      if (!text) return this.setFlash("queued turn cannot be empty — Esc discards the edit", true);
      // This is a replacement, even if the current turn opened a form in the meantime.
      text = this.prompt.get();
      if (this.request(v.host, { type: "edit_queued", session_id: v.id, turn_id: edit.id, text })) edit.submitted = text;
      return;
    }
    if (!text && !v.comments.length) return;
    if (v.question && !v.readOnly) {
      this.prompt.set("");
      v.draft = "";
      if (text && this.history[this.history.length - 1] !== text) this.history.push(text);
      this.histPos = null;
      const answer = composeMessage(v.comments, text);
      v.comments = [];
      return this.answer({ type: "text", text: answer });
    }
    if (v.readOnly || !v.id) {
      this.setFlash(v.readOnly ? "read-only trace — open a session to send" : "no session yet", true);
      return;
    }
    this.prompt.set("");
    v.draft = "";
    v.hasInput = true;
    if (text && this.history[this.history.length - 1] !== text) this.history.push(text);
    this.histPos = null;
    if (v.comments.length) {
      text = composeMessage(v.comments, text);
      v.comments = [];
    }
    // The hub queues turns; the user entry appears when the turn starts.
    if (v.running) this.setFlash("queued — sends when the current turn finishes");
    const errors = this.platform.diagramErrors();
    if (errors.length) {
      text += `\n\n<diagram_errors>\n${errors.map((e) => `"${e.title}": ${e.message}`).join("\n")}\n</diagram_errors>`;
    }
    const model = v.model && v.model !== "trace" ? v.model : undefined;
    this.request(v.host, { type: "send", session_id: v.id, text, effort: this.effort, model, diagrams: true });
  }

  cursor(): Cursor {
    return this.panes.top()?.cur ?? this.shown().cur;
  }

  openList(title: string, hint: string, items: ListItem[], sel: number, pick: (i: number) => boolean) {
    this.panes.pushOrReplaceTop(createListPane(title, hint, items, sel, pick));
    this.enterNormal();
  }

  closeList() {
    this.panes.popKind("list");
  }

  pickListed() {
    const l = this.listView;
    if (l && l.items.length && l.pick(l.sel)) this.panes.popKind("list");
  }

  changedFiles() {
    const v = this.shown();
    if (!v.cwd) return this.setFlash("no session directory yet", true);
    if (this.request(v.host, { type: "changed_files", cwd: v.cwd })) this.pendingFiles = { host: v.host, cwd: v.cwd };
  }

  pickModel() {
    const v = this.cur;
    const models = this.models.includes(v.model) || !v.model ? this.models : [v.model, ...this.models];
    if (!models.length) return this.setFlash("no models configured; :model <id> names one", true);
    const items = models.map((m) => ({ label: m, detail: m === v.model ? "current" : undefined }));
    this.openList("Model", "applies from the next turn · Enter picks · j/k · q back", items, models.indexOf(v.model), (i) => {
      v.model = models[i];
      this.setFlash(`model ${v.model} from the next turn`);
      return true;
    });
  }

  beginComment(): boolean {
    const v = this.cur;
    if (v.readOnly || !v.id) {
      this.setFlash("open a session to comment in", true);
      return false;
    }
    const c = this.cursor();
    const m = this.modeState;
    const from = m.kind === "visual" || m.kind === "vline" ? m.anchor : c;
    const [s, t] = from.row < c.row || (from.row === c.row && from.col <= c.col) ? [from, c] : [c, from];
    const linewise = m.kind !== "visual";
    let anchor: Anchor | null = null;
    const activeFile = this.file;
    if (activeFile) {
      const lines = activeFile.lineOf.slice(s.row, t.row + 1).filter((l, i, all) => l && l.kind !== "Hunk" && all.indexOf(l) === i);
      if (lines.length) {
        const nums = lines.flatMap((l) => (l!.new ?? l!.old) ?? []);
        const snippet = lines.map((l) => (l!.kind === "Add" ? "+" : l!.kind === "Del" ? "-" : " ") + l!.text).join("\n");
        anchor = { kind: "file", path: activeFile.file.rel, lines: nums.length ? [Math.min(...nums), Math.max(...nums)] : null, snippet };
      }
    } else {
      const sel = this.rows.slice(s.row, t.row + 1);
      const quote = sel
        .map((r, i) => (linewise ? r.text : r.text.slice(i === 0 ? s.col : 0, i === sel.length - 1 ? t.col + 1 : undefined)))
        .join("\n").replace(/^\n+|\s+$/g, "");
      const entries = [...new Set(sel.filter((r) => r.text.trim()).map((r) => r.e))];
      if (quote.trim()) anchor = { kind: "chat", source: entries.length === 1 ? sourceLabel(entries[0]) : "several messages", quote };
    }
    if (!anchor) {
      this.setFlash("nothing to comment on here — select text with v or V", true);
      return false;
    }
    this.modeState = { kind: "comment", target: { kind: "new", anchor } };
    return true;
  }

  saveComment(body: string) {
    const v = this.cur;
    const m = this.modeState;
    if (!body.trim()) this.setFlash("empty comment discarded");
    else if (m.kind === "comment") {
      if (m.target.kind === "edit") {
        const c = v.comments[m.target.index];
        if (c) c.body = body;
      } else {
        v.comments.push({ anchor: m.target.anchor, body });
        this.setFlash(`comment queued (${v.comments.length}) — sent with your next message`);
      }
    }
    this.closeComment();
  }

  closeComment() {
    this.enterNormal();
  }

  commentDraft(): { title: string; excerpt: string; body: string } | null {
    const m = this.modeState;
    if (m.kind !== "comment") return null;
    if (m.target.kind === "edit") {
      const c = this.cur.comments[m.target.index];
      if (!c) return null;
      return {
        title: `Edit comment [${m.target.index + 1}]`,
        excerpt: c.anchor.kind === "chat" ? c.anchor.quote : c.anchor.snippet,
        body: c.body,
      };
    }
    const a = m.target.anchor;
    const on = a.kind === "chat" ? a.source : a.lines ? `${a.path}:${a.lines[0]}${a.lines[1] !== a.lines[0] ? `-${a.lines[1]}` : ""}` : a.path;
    return { title: `Comment on ${on}`, excerpt: a.kind === "chat" ? a.quote : a.snippet, body: "" };
  }

  openQueue() {
    if (this.panes.top()?.kind === "queue") return;
    this.panes.push(createCommentQueuePane());
  }

  closeQueue() {
    this.panes.popKind("queue");
  }

  editQueued() {
    const q = this.queueView;
    if (!q || !this.cur.comments[q.sel]) return;
    this.modeState = { kind: "comment", target: { kind: "edit", index: q.sel } };
  }

  deleteQueued(all = false) {
    const q = this.queueView;
    const list = this.cur.comments;
    if (!q) return;
    if (all) list.splice(0);
    else list.splice(q.sel, 1);
    q.sel = Math.max(0, Math.min(q.sel, list.length - 1));
  }

  commentedLines(path: string): Set<number> {
    const out = new Set<number>();
    for (const c of this.cur.comments) {
      const a = c.anchor;
      if (a.kind === "file" && a.path === path && a.lines) for (let n = a.lines[0]; n <= a.lines[1]; n++) out.add(n);
    }
    return out;
  }

  openHref(href: string) {
    const f = parseFileHref(href);
    if (f) this.openFile(f.path, f.line);
    else {
      this.platform.openUrl(href);
      this.setFlash(`opened ${href}`);
    }
  }

  openFile(path: string, line?: number) {
    const v = this.shown();
    if (this.request(v.host, { type: "read_file", cwd: v.cwd, path })) this.pendingFile = { host: v.host, cwd: v.cwd, line };
  }

  closeFile() {
    this.panes.popKind("file");
  }

  reloadFile() {
    const f = this.file;
    if (f) this.request(f.host, { type: "read_file", cwd: f.cwd, path: f.file.path, base: f.base });
  }

  toggleFileBase() {
    const f = this.file;
    if (!f) return;
    f.base = f.base === "head" ? "default" : "head";
    this.setFlash(f.base === "head" ? "diff against HEAD" : "diff against the default branch");
    this.reloadFile();
  }

  completePath(token: string, apply: (path: string) => boolean): boolean {
    const v = this.cur;
    if (v.readOnly || !v.id) return false;
    return this.pathCompleter.request(v.host, v.id, token, apply, (host, req) => this.request(host, req));
  }

  sendNow() {
    const v = this.cur;
    if (v.readOnly || !v.id) return this.submit();
    if (v.queueEdit) {
      const edit = v.queueEdit;
      this.submit();
      if (edit.submitted !== null) edit.now = true;
      return;
    }
    const typed = !!this.prompt.get().trim() || v.comments.length > 0;
    if (!typed && !v.queued.length) return this.setFlash("nothing to send — comment with c or type with i");
    const answering = typed && !!v.question;
    if (typed) this.submit();
    if (v.running && !answering) this.runQueuedNow(v, v.queued.length + (typed ? 1 : 0));
  }

  private runQueuedNow(v: SessionView, n: number) {
    if (!this.request(v.host, { type: "run_queued_now", session_id: v.id })) return;
    if (v === this.cur) this.setFlash(n > 1 ? `interrupting — the ${n} waiting messages start now, as one` : "interrupting — the waiting message starts now");
  }

  cancel(): boolean {
    if (!this.cur.running) return false;
    this.request(this.cur.host, { type: "cancel", session_id: this.cur.id });
    this.setFlash("interrupting…");
    return true;
  }

  cycleEffort() {
    this.effort = EFFORTS[(EFFORTS.indexOf(this.effort) + 1) % EFFORTS.length];
    this.setFlash(`thinking ${this.effort}`);
  }

  restart(target?: "all" | "web") {
    if (!this.connected) {
      this.setFlash("not connected to rdsh web", true);
      return;
    }
    if (target === "all") {
      this.out({ type: "restart", scope: "all" });
      this.setFlash("restarting all hubs and rdsh web…");
      return;
    }
    if (target === "web") {
      this.out({ type: "restart", scope: "web" });
      this.setFlash("restarting rdsh web…");
      return;
    }
    const h = this.hostStore.get(this.cur.host);
    if (h?.spec.local) {
      this.out({ type: "restart", scope: "local" });
      this.setFlash("restarting local hub and rdsh web…");
    } else {
      this.request(this.cur.host, { type: "restart" });
    }
  }

  runCommand(cmd: string) {
    dispatchCommand(cmd, {
      showHelp: () => { this.help = true; },
      startNew: () => this.startNew(),
      newSession: () => this.newSession(),
      openWorkspaces: () => this.openWorkspaces(),
      refreshWorkspaces: () => {
        this.refreshWorkspaces();
        this.setFlash("refreshing workspaces…");
      },
      openWorkspace: (provider, id) => this.openWorkspaceSession(this.cur.host, provider, id),
      createWorkspace: (provider, id) => this.createWorkspace(this.cur.host, provider, id),
      forkActiveWorkspace: (dst) => this.forkActiveWorkspace(dst),
      parkActiveWorkspace: () => this.parkActiveWorkspace(),
      pickModel: () => this.pickModel(),
      setModel: (model) => {
        this.cur.model = model;
        this.setFlash(`model ${this.cur.model} from the next turn`);
      },
      addHost: (spec) => {
        this.out({ type: "add_host", spec });
        this.setFlash(`connecting to ${spec}…`);
      },
      restart: (target) => this.restart(target),
      toggleRail: () => { this.railOpen = !this.railOpen; },
      openFile: (path, line) => this.openFile(path, line),
      changedFiles: () => this.changedFiles(),
      sendNow: () => this.sendNow(),
      setFlash: (msg, err) => this.setFlash(msg, err),
    });
  }

  prepare(cols: number, visibleRows: number) {
    this.refreshRail();
    this.relayout(cols);
    this.clamp(visibleRows);
  }

  clamp(vis = this.visibleRows) {
    this.visibleRows = vis;
    const c = this.cursor();
    const rows = this.rows;
    if (c.follow) c.row = Math.max(0, rows.length - 1);
    c.row = Math.max(0, Math.min(c.row, rows.length - 1));
    const len = rows[c.row]?.text.length ?? 0;
    c.col = Math.max(0, Math.min(c.col, this.modeState.kind === "visual" ? len : Math.max(0, len - 1)));
    if (c.row < c.top) c.top = c.row;
    if (c.row >= c.top + vis) c.top = c.row - vis + 1;
    c.top = Math.max(0, Math.min(c.top, Math.max(0, rows.length - vis)));
    if (c.row < c.top) c.top = c.row;
  }

  relayout(cols: number) {
    this.cols = cols;
    const W = Math.max(10, cols - 3);
    const pane = this.panes.top();
    if (pane) {
      switch (pane.kind) {
        case "queue":
          this.rows = queueRows(this.cur.comments, pane, W);
          return;
        case "list":
          this.rows = listRows(pane, W);
          return;
        case "workspaces": {
          const hostLabel = this.hosts.length > 1 ? (this.hosts[pane.host]?.name ?? null) : null;
          const curWs = this.cur.host === pane.host ? this.cur.workspace : undefined;
          this.rows = workspaceRows(pane, this.providers(pane.host), curWs, this.newSessionDir(pane.host), hostLabel, W);
          return;
        }
        case "file":
          this.rows = pane.view.rows(W, this.commentedLines(pane.view.file.rel));
          return;
      }
    }
    const v = this.shown();
    const epoch = this.pathResolver.epoch;
    const c = this.layoutCache;
    if (c && c.view === v && c.v === v.v && c.cols === cols && c.epoch === epoch && (!c.animating || c.spin === this.spin)) {
      this.rows = c.rows;
      return;
    }
    const rows = layout(v.entries, W, this.spin, this.pathResolver.links(v.host, v.cwd));
    const animating = v.entries.some(isEntryAnimating);
    this.layoutCache = { view: v, v: v.v, cols, epoch, spin: this.spin, animating, rows };
    this.rows = rows;
    this.pathResolver.flush(
      (host) => !!this.hostStore.get(host)?.connected,
      (host, req) => this.out({ type: "request", host, request: req }),
    );
  }

  busy(): boolean {
    for (const v of this.views.values()) if (v.running) return true;
    return this.hostStore.hasRunning();
  }
}

function placeholder(text: string, host = 0): SessionView {
  const v = new SessionView(host, "", "", "");
  v.readOnly = true;
  v.push("info", text);
  return v;
}

function parseHash(hash: string): { host: string; id: string; readOnly: boolean } | null {
  const m = hash.match(/^#([^/]+)\/([^/]+)(\/trace)?$/);
  return m ? { host: decodeURIComponent(m[1]), id: decodeURIComponent(m[2]), readOnly: !!m[3] } : null;
}

function sourceLabel(e: Row["e"]): string {
  switch (e.k) {
    case "user": return "my earlier message";
    case "assistant": return "your response";
    case "reasoning": return "your reasoning";
    case "tool": return `the ${e.tool!.name} call (${e.tool!.summary})`;
    default: return "a status message";
  }
}
