import { millis, type HostSpec, type ProviderSummary, type Request, type SessionInfo, type WorkspaceRef } from "./proto.ts";
import type { HostRail, LiveSub } from "./rail.ts";

export interface Host extends HostRail {
  spec: HostSpec;
  version: string | null;
  open: Set<string>;
  providers?: ProviderSummary[];
}

export class HostStore {
  list: Host[] = [];
  /** Requests made before a host's connection is up wait for its `hello`. */
  private queued: { host: number; req: Request }[] = [];

  reset(specs: HostSpec[], localCwd: string): void {
    this.queued = [];
    this.list = specs.map((spec) => this.make(spec, localCwd));
  }

  add(spec: HostSpec, localCwd: string): number {
    const i = this.list.length;
    this.list.push(this.make(spec, localCwd));
    return i;
  }

  get(host: number): Host | undefined {
    return this.list[host];
  }

  findByName(name: string): number {
    return this.list.findIndex((h) => h.name === name);
  }

  newSessionDir(host: number, localCwd: string): string | null {
    const h = this.list[host];
    return h?.spec.dir ?? (h?.spec.local ? localCwd : null);
  }

  queueNew(host: number, localCwd: string): void {
    this.queued.push({ host, req: { type: "new", cwd: this.newSessionDir(host, localCwd) } });
  }

  queueOpen(host: number, id: string, readOnly: boolean): void {
    this.queued.push({ host, req: readOnly ? { type: "read_trace", session_id: id } : { type: "open", session_id: id } });
  }

  onHello(host: number, version: string): { host: Host; reconnected: boolean; waiting: Request[] } | null {
    const h = this.list[host];
    if (!h) return null;
    const reconnected = h.version !== null && !h.connected;
    h.version = version;
    h.connected = true;
    const waiting: Request[] = [];
    const rest: { host: number; req: Request }[] = [];
    for (const q of this.queued) {
      if (q.host === host) waiting.push(q.req);
      else rest.push(q);
    }
    this.queued = rest;
    return { host: h, reconnected, waiting };
  }

  onDisconnected(host: number): Host | null {
    const h = this.list[host];
    if (!h) return null;
    h.connected = false;
    h.running.clear();
    return h;
  }

  disconnectAll(): void {
    for (const h of this.list) h.connected = false;
  }

  updateSessions(host: number, recorded: SessionInfo[], open: string[], running: string[]): void {
    const h = this.list[host];
    if (!h) return;
    h.recorded = recorded;
    h.open = new Set(open);
    h.running = new Set(running);
  }

  providers(host: number): ProviderSummary[] {
    return this.list[host]?.providers ?? [];
  }

  updateWorkspaces(host: number, providers: ProviderSummary[]): void {
    const h = this.list[host];
    if (h) h.providers = providers;
  }

  findProvider(host: number, name: string): ProviderSummary | undefined {
    return this.providers(host).find((p) => p.name === name);
  }

  recordedWorkspace(host: number, id: string): WorkspaceRef | undefined {
    return this.list[host]?.recorded.find((x) => x.id === id)?.workspace;
  }

  recordedModified(host: number, id: string): number | null {
    const s = this.list[host]?.recorded.find((x) => x.id === id);
    return s ? millis(s.modified) : null;
  }

  subStarted(host: number, id: string, parent: string, title: string): void {
    this.list[host]?.live.set(id, { parent, title, state: "running", finished: null });
  }

  subState(host: number, id: string, state: "done" | "failed"): void {
    const s = this.list[host]?.live.get(id);
    if (s && s.state !== state) {
      s.state = state;
      s.finished = Date.now();
    }
  }

  hasRunning(): boolean {
    return this.list.some((h) => h.running.size > 0 || [...h.live.values()].some((l) => l.state === "running"));
  }

  private make(spec: HostSpec, localCwd: string): Host {
    return {
      spec,
      name: spec.name,
      connected: false,
      version: null,
      recorded: [],
      open: new Set(),
      running: new Set(),
      live: new Map<string, LiveSub>(),
      filter: spec.dir ?? (spec.local ? localCwd : null),
      providers: [],
    };
  }
}
