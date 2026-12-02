import { label, type Comment } from "./comments.ts";
import type { FileView } from "./fileview.ts";
import { fit, type Row } from "./layout.ts";
import type { ProviderSummary, WorkspaceRef } from "./proto.ts";
import type { Cursor } from "./session.ts";
import { buildWorkspaceItems, isRunningState, remoteProviders, type WorkspaceItem } from "./workspace.ts";

export interface ListItem {
  label: string;
  detail?: string;
}

export interface FilePane {
  readonly kind: "file";
  readonly view: FileView;
  readonly cur: Cursor;
}

export interface ListPane {
  readonly kind: "list";
  readonly title: string;
  readonly hint: string;
  readonly items: ListItem[];
  sel: number;
  readonly cur: Cursor;
  readonly pick: (i: number) => boolean;
}

export interface CommentQueuePane {
  readonly kind: "queue";
  sel: number;
  readonly cur: Cursor;
  heads: number[];
}

export type WorkspaceAction = "open" | "create" | "fork" | "park" | "remove";

export interface WorkspaceHit {
  row: number;
  start: number;
  end: number;
  act: WorkspaceAction;
  item: number;
}

export interface WorkspacePane {
  readonly kind: "workspaces";
  readonly host: number;
  sel: number;
  readonly cur: Cursor;
  items: WorkspaceItem[];
  itemRows: number[];
  hits: WorkspaceHit[];
}

export type OverlayPane = FilePane | ListPane | CommentQueuePane | WorkspacePane;
export type OverlayKind = OverlayPane["kind"];

const newCursor = (): Cursor => ({ row: 0, col: 0, top: 0, follow: false, want: null });

export function createFilePane(view: FileView): FilePane {
  return { kind: "file", view, cur: view.cur };
}

export function createListPane(
  title: string,
  hint: string,
  items: ListItem[],
  sel: number,
  pick: (i: number) => boolean,
): ListPane {
  return {
    kind: "list",
    title,
    hint,
    items,
    sel: Math.max(0, Math.min(sel, items.length - 1)),
    cur: newCursor(),
    pick,
  };
}

export function createCommentQueuePane(): CommentQueuePane {
  return { kind: "queue", sel: 0, cur: newCursor(), heads: [] };
}

export function createWorkspacePane(host: number): WorkspacePane {
  return { kind: "workspaces", host, sel: 0, cur: newCursor(), items: [], itemRows: [], hits: [] };
}

export class PaneStack {
  private stack: OverlayPane[] = [];

  get depth(): number {
    return this.stack.length;
  }

  top(): OverlayPane | null {
    return this.stack.length ? this.stack[this.stack.length - 1] : null;
  }

  push(pane: OverlayPane): void {
    this.stack.push(pane);
  }

  pushOrReplaceTop(pane: OverlayPane): void {
    const cur = this.top();
    if (cur && cur.kind === pane.kind) this.stack[this.stack.length - 1] = pane;
    else this.stack.push(pane);
  }

  pop(): OverlayPane | null {
    return this.stack.pop() ?? null;
  }

  popKind<K extends OverlayKind>(kind: K): Extract<OverlayPane, { kind: K }> | null {
    for (let i = this.stack.length - 1; i >= 0; i--) {
      if (this.stack[i].kind === kind) {
        const [removed] = this.stack.splice(i, 1);
        return removed as Extract<OverlayPane, { kind: K }>;
      }
    }
    return null;
  }

  findTop<K extends OverlayKind>(kind: K): Extract<OverlayPane, { kind: K }> | null {
    for (let i = this.stack.length - 1; i >= 0; i--) {
      if (this.stack[i].kind === kind) return this.stack[i] as Extract<OverlayPane, { kind: K }>;
    }
    return null;
  }

  clear(): void {
    this.stack.length = 0;
  }
}

export function queueRows(comments: Comment[], q: CommentQueuePane, W: number): Row[] {
  const e = { id: -2, k: "info" as const, text: "", collapsed: false, streaming: false, v: 0 };
  const rows: Row[] = [];
  const push = (segs: Row["segs"], bg?: string) => rows.push({ g: ["  ", ""], segs, bg, e, text: segs.map((x) => x[0]).join("") });
  push([[` Comment queue — ${comments.length} `, "b"], ["  sent with your next message · j/k · e edit · dd delete · D clear · q back", "dim"]], "code");
  push([]);
  if (!comments.length) push([["No comments yet. In the chat or a file, press c (or select with v/V, then c).", "dim"]]);
  q.heads = [];
  comments.forEach((c, i) => {
    q.heads.push(rows.length);
    push([[`[${i + 1}] ${label(c)}`, "b"]], i === q.sel ? "user" : undefined);
    const ex = (c.anchor.kind === "chat" ? c.anchor.quote : c.anchor.snippet).split("\n");
    for (const l of ex.slice(0, 6)) push([["  ▌ ", "dim"], [l.slice(0, Math.max(1, W - 6)), "fgdim"]]);
    if (ex.length > 6) push([[`  ▌ … +${ex.length - 6} lines`, "dim"]]);
    for (const l of c.body.split("\n")) push([["  ", ""], [l, ""]]);
    push([]);
  });
  q.cur.row = q.heads[q.sel] ?? 0;
  q.cur.col = 0;
  return rows;
}

export function listRows(l: ListPane, W: number): Row[] {
  const e = { id: -3, k: "info" as const, text: "", collapsed: false, streaming: false, v: 0 };
  const rows: Row[] = [];
  const push = (segs: Row["segs"], bg?: string) => rows.push({ g: ["  ", ""], segs, bg, e, text: segs.map((x) => x[0]).join("") });
  push([[` ${l.title} `, "b"], [`  ${l.hint}`, "dim"]], "code");
  push([]);
  const width = Math.max(10, ...l.items.map((i) => i.label.length));
  l.items.forEach((it, i) => {
    const text = it.label.padEnd(Math.min(width, Math.max(10, W - 12)));
    push([[text, i === l.sel ? "b" : ""], ...(it.detail ? [[`  ${it.detail}`, "dim"] as Row["segs"][number]] : [])], i === l.sel ? "user" : undefined);
  });
  l.cur.row = l.sel + 2;
  l.cur.col = 0;
  return rows;
}

export function workspaceRows(
  pane: WorkspacePane,
  providers: readonly ProviderSummary[],
  curWorkspace: WorkspaceRef | undefined,
  localDir: string | null,
  hostLabel: string | null,
  W: number,
): Row[] {
  const e = { id: -4, k: "info" as const, text: "", collapsed: false, streaming: false, v: 0 };
  const rows: Row[] = [];
  const push = (segs: Row["segs"], bg?: string) => rows.push({ g: ["  ", ""], segs, bg, e, text: segs.map((x) => x[0]).join("") });

  const remotes = remoteProviders(providers);
  const items = buildWorkspaceItems(providers);
  pane.items = items;
  pane.sel = Math.max(0, Math.min(pane.sel, items.length - 1));
  pane.itemRows = [];
  pane.hits = [];

  const hints = ["Enter open"];
  if (remotes.some((p) => p.caps.can_create)) hints.push("n new");
  if (remotes.some((p) => p.caps.can_fork)) hints.push("f fork");
  if (remotes.some((p) => p.caps.can_park)) hints.push("p park");
  if (remotes.some((p) => p.caps.can_remove)) hints.push("x rm");
  hints.push("r refresh", "q back");

  const title = hostLabel ? ` Workspaces — ${hostLabel} ` : " Workspaces ";
  push([[title, "b"], [`  ${hints.join(" · ")}`, "dim"]], "code");
  push([]);

  const maxId = Math.max(14, ...remotes.flatMap((p) => p.workspaces.map((w) => w.id.length)));
  const colW = Math.min(maxId, Math.max(12, Math.floor(W * 0.35)));

  // Item 0: Local session
  const localSel = pane.sel === 0;
  push([[" local", "aqua b"]]);
  pane.itemRows.push(rows.length);
  push(
    [
      [localSel ? " ▸ " : "   ", localSel ? "orange" : ""],
      [fit("Local session", colW).padEnd(colW), localSel ? "b" : ""],
      [`  ${localDir ? localDir : "new session on host"}`, "dim"],
    ],
    localSel ? "user" : undefined,
  );

  let idx = 1;
  if (!remotes.length) {
    push([]);
    push([[" No remote workspace providers configured.", "dim"]]);
  }

  for (const p of remotes) {
    push([]);
    const meta = [p.kind, p.default_cwd].filter(Boolean).join(" · ");
    push([[` ${p.name}`, "aqua b"], ...(meta ? [[`  (${meta})`, "dim"] as Row["segs"][number]] : [])]);
    if (p.error) {
      push([[`   ✗ ${p.error}`, "bad"]]);
    }
    if (p.caps.can_list) {
      if (!p.workspaces.length && !p.error) {
        push([["   (no workspaces yet)", "dim"]]);
      }
      for (const ws of p.workspaces) {
        const itemIdx = idx++;
        const selected = pane.sel === itemIdx;
        const rowNum = rows.length;
        pane.itemRows.push(rowNum);
        const segs: Row["segs"] = [];
        let col = 0;
        const add = (text: string, cls: string) => {
          segs.push([text, cls]);
          col += text.length;
        };
        add(selected ? " ▸ " : "   ", selected ? "orange" : "");
        add(fit(ws.id, colW).padEnd(colW), selected ? "b" : "");
        add("  ", "");
        const running = isRunningState(ws.state);
        const stateCls = running ? "ok" : /^(error|failed)$/i.test(ws.state) ? "bad" : "dim";
        add(ws.state || "unknown", stateCls);
        if (ws.parent) add(` · from ${ws.parent}`, "dim");
        if (ws.detail) add(` · ${ws.detail}`, "dim");
        if (curWorkspace && curWorkspace.provider === p.name && curWorkspace.id === ws.id) {
          add(" · current", "aqua");
        }
        const actions: { label: string; cls: string; act: WorkspaceAction }[] = [];
        if (p.caps.can_fork) actions.push({ label: "[fork]", cls: "aqua", act: "fork" });
        if (p.caps.can_park && running) actions.push({ label: "[park]", cls: "run", act: "park" });
        if (p.caps.can_remove) actions.push({ label: "[rm]", cls: "bad", act: "remove" });
        if (actions.length) {
          add("  ", "");
          actions.forEach((a, ai) => {
            if (ai > 0) add(" ", "");
            const start = col;
            add(a.label, a.cls);
            pane.hits.push({ row: rowNum, start, end: col, act: a.act, item: itemIdx });
          });
        }
        push(segs, selected ? "user" : undefined);
      }
    }
    if (p.caps.can_create) {
      const itemIdx = idx++;
      const selected = pane.sel === itemIdx;
      pane.itemRows.push(rows.length);
      push(
        [
          [selected ? " ▸ " : "   ", selected ? "orange" : ""],
          [fit("+ New workspace", colW).padEnd(colW), selected ? "aqua b" : "aqua"],
          [`  create on ${p.name}`, "dim"],
        ],
        selected ? "user" : undefined,
      );
    }
  }

  pane.cur.row = pane.itemRows[pane.sel] ?? 0;
  pane.cur.col = 0;
  return rows;
}
