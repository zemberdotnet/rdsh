// Explicit overlay pane stack over the transcript base: FilePane, ListPane, CommentQueuePane.
// Centralizes overlay precedence so cursor(), relayout(), and Keys never duplicate if-chains.

import { label, type Comment } from "./comments.ts";
import type { FileView } from "./fileview.ts";
import type { Row } from "./layout.ts";
import type { Cursor } from "./session.ts";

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

export type OverlayPane = FilePane | ListPane | CommentQueuePane;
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

/**
 * Stack of overlay panes drawn above the base transcript. The topmost pane owns cursor,
 * layout rows, and buffer key handling.
 */
export class PaneStack {
  private stack: OverlayPane[] = [];

  get depth(): number {
    return this.stack.length;
  }

  /** The active overlay pane, or `null` when the base transcript is active. */
  top(): OverlayPane | null {
    return this.stack.length ? this.stack[this.stack.length - 1] : null;
  }

  /** Pushes `pane` on top of the stack. */
  push(pane: OverlayPane): void {
    this.stack.push(pane);
  }

  /** Replaces the top pane if it has the same `kind`; otherwise pushes `pane`. */
  pushOrReplaceTop(pane: OverlayPane): void {
    const cur = this.top();
    if (cur && cur.kind === pane.kind) this.stack[this.stack.length - 1] = pane;
    else this.stack.push(pane);
  }

  /** Pops and returns the topmost pane, or `null` if the stack is empty. */
  pop(): OverlayPane | null {
    return this.stack.pop() ?? null;
  }

  /** Removes the topmost pane matching `kind` and returns it, or `null` if none exists. */
  popKind<K extends OverlayKind>(kind: K): Extract<OverlayPane, { kind: K }> | null {
    for (let i = this.stack.length - 1; i >= 0; i--) {
      if (this.stack[i].kind === kind) {
        const [removed] = this.stack.splice(i, 1);
        return removed as Extract<OverlayPane, { kind: K }>;
      }
    }
    return null;
  }

  /** Finds the topmost pane of `kind` anywhere in the stack. */
  findTop<K extends OverlayKind>(kind: K): Extract<OverlayPane, { kind: K }> | null {
    for (let i = this.stack.length - 1; i >= 0; i--) {
      if (this.stack[i].kind === kind) return this.stack[i] as Extract<OverlayPane, { kind: K }>;
    }
    return null;
  }

  /** Removes all overlay panes, returning to the base transcript. */
  clear(): void {
    this.stack.length = 0;
  }
}

/** Rows of the comment queue: a title, then each comment's label, excerpt and text. */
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

/** Rows of a pick list: a title, then one row per item with its detail on the right. */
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
