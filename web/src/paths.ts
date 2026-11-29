// Host-backed path resolution (making existing files clickable in transcripts) and Tab completion.

import type { PathLinks } from "./layout.ts";
import type { Request } from "./proto.ts";

const hostDirKey = (host: number, cwd: string) => `${host}\u0000${cwd}`;

/** Caches which path-like tokens exist on each `(host, cwd)` and batches unresolved lookups. */
export class PathResolver {
  private cache = new Map<string, Map<string, string | null>>();
  private wanted = new Map<string, Set<string>>();
  private requests = new Map<number, { host: number; cwd: string; paths: string[] }>();
  private nextId = 0;
  epoch = 0;

  /** Returns a `PathLinks` lookup view for `layout()`, queueing unknown paths to ask the host. */
  links(host: number, cwd: string): PathLinks | undefined {
    if (!cwd) return;
    const k = hostDirKey(host, cwd);
    let known = this.cache.get(k);
    if (!known) this.cache.set(k, (known = new Map()));
    const cache = known;
    return {
      epoch: this.epoch,
      lookup: (p) => {
        const hit = cache.get(p);
        if (hit !== undefined) return hit;
        let want = this.wanted.get(k);
        if (!want) this.wanted.set(k, (want = new Set()));
        want.add(p);
        return undefined;
      },
    };
  }

  /** Sends batched `resolve_paths` requests for everything queued since the last flush. */
  flush(
    isConnected: (host: number) => boolean,
    send: (host: number, req: Extract<Request, { type: "resolve_paths" }>) => void,
  ): void {
    for (const [k, want] of this.wanted) {
      const [hostStr, cwd] = k.split("\u0000");
      const host = Number(hostStr);
      const cache = this.cache.get(k)!;
      const paths = [...want].slice(0, 200);
      this.wanted.delete(k);
      if (!isConnected(host)) continue;
      const id = ++this.nextId;
      for (const p of paths) cache.set(p, null); // asked; becomes a file if the answer confirms it
      this.requests.set(id, { host, cwd, paths });
      send(host, { type: "resolve_paths", cwd, request_id: id, paths });
    }
  }

  /** Incorporates a `resolved_paths` notice, bumping `epoch` when any new files were confirmed. */
  onResolved(host: number, id: number, cwd: string, found: [string, string][]): boolean {
    const req = this.requests.get(id);
    if (!req || req.host !== host) return false;
    this.requests.delete(id);
    const cache = this.cache.get(hostDirKey(host, cwd));
    if (!cache || !found.length) return false;
    for (const [p, abs] of found) cache.set(p, abs);
    this.epoch++;
    return true;
  }
}

/** In-flight prompt Tab completion on the active session's host. */
export class PathCompleter {
  private pending: {
    id: number;
    host: number;
    session: string;
    token: string;
    apply: (path: string) => boolean;
  } | null = null;
  private nextId = 0;

  request(
    host: number,
    session: string,
    token: string,
    apply: (path: string) => boolean,
    send: (host: number, req: Extract<Request, { type: "complete_path" }>) => boolean,
  ): boolean {
    const id = ++this.nextId;
    if (send(host, { type: "complete_path", session_id: session, request_id: id, prefix: token })) {
      this.pending = { id, host, session, token, apply };
    }
    return true;
  }

  onCompletions(
    host: number,
    id: number,
    paths: string[],
    current: { host: number; id: string },
    choose: (paths: string[], pick: (path: string) => void) => void,
    onFlash: (msg: string) => void,
    onRedraw: () => void,
  ): void {
    const c = this.pending;
    if (!c || c.id !== id || c.host !== host) return;
    this.pending = null;
    if (current.host !== c.host || current.id !== c.session) return;
    if (!paths.length) {
      onFlash(c.token ? `no paths start with ${c.token}` : "no files here");
      return;
    }
    if (paths.length === 1) {
      c.apply(paths[0]);
      return;
    }
    // Fill in what every match shares, then offer the matches.
    const common = paths.reduce((p, s) => {
      let i = 0;
      while (i < p.length && p[i] === s[i]) i++;
      return p.slice(0, i);
    });
    if (common.length > c.token.length && !c.apply(common)) return;
    choose(paths, (p) => {
      c.apply(p);
      onRedraw();
    });
  }
}
