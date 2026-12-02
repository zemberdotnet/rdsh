// `View.draw()` is strictly read-only on `App` and uses per-region fingerprints so 100ms
// spinner ticks only repaint regions whose visible content actually changed.

import type { App } from "./app.ts";
import { frameUrl, Frames } from "./diagram.ts";
import { applyRanges, esc, type ClassRange } from "./dom.ts";
import { FormPanel } from "./form.ts";
import { fit, SPIN, type Row, type Seg } from "./layout.ts";
import { matches } from "./motion.ts";
import { findWorkspaceInfo, isRemoteWorkspace, isRunningState, workspaceBadge } from "./workspace.ts";

export const GUTTER = 2;
export const RAIL_W = 28;

const $ = (s: string) => document.querySelector(s) as HTMLElement;
const QUEUE_ROWS = 4;
/** Maximum height of a diagram in rows (matches `layout.ts`), used to bound viewport scans. */
const MAX_DIAGRAM_ROWS = 60;

interface Fingerprints {
  linesKey: string;
  visibleRows: Row[];
  contentKey: string;
  overlaysKey: string;
  cursorKey: string;
  rail: string;
  sessionHead: string;
  queue: string;
  comment: string;
  sep: string;
  prompt: string;
  statusLeft: string;
  statusRight: string;
  help: string;
  helpBuiltVersion: string;
  title: string;
}

export class View {
  cw = 8.4;
  lh = 18;
  frames: Frames;
  form: FormPanel;
  onQuestion: () => void = () => {};
  main = $("#main");
  private app: App;
  private fp: Fingerprints = {
    linesKey: "",
    visibleRows: [],
    contentKey: "",
    overlaysKey: "",
    cursorKey: "",
    rail: "",
    sessionHead: "",
    queue: "",
    comment: "\u0000init",
    sep: "",
    prompt: "",
    statusLeft: "",
    statusRight: "",
    help: "",
    helpBuiltVersion: "",
    title: "",
  };

  constructor(app: App) {
    this.app = app;
    this.frames = new Frames($("#overlays"), () => frameUrl(location));
    this.form = new FormPanel($("#form"));
  }

  /**
   * Sizes the grid like a terminal: a cell and a row are whole numbers of device pixels, so
   * every glyph starts on a pixel instead of being smeared across two. The font's own advance
   * (8.43px for DejaVu Sans Mono at 14px) is rounded, and letter spacing makes up the rest.
   * Runs again on resize, which is also how browser zoom (a new device pixel ratio) arrives.
   */
  measure() {
    const root = document.documentElement.style;
    const dpr = window.devicePixelRatio || 1;
    root.setProperty("--ls", "0px");
    const advance = this.width("M");
    const cell = Math.max(1, Math.round(advance * dpr));
    root.setProperty("--ls", `${(cell - advance * dpr) / dpr}px`);
    this.cw = cell / dpr;
    this.lh = Math.round(parseFloat(getComputedStyle(document.body).fontSize) * 1.3 * dpr) / dpr;
    root.setProperty("--lh", `${this.lh}px`);
    $("#rail").style.width = `${RAIL_W * this.cw + 1}px`;
  }

  private width(ch: string): number {
    const s = document.createElement("span");
    s.textContent = ch.repeat(200);
    s.style.cssText = "position:absolute;visibility:hidden;white-space:pre";
    document.body.appendChild(s);
    const w = s.getBoundingClientRect().width / 200;
    s.remove();
    return w;
  }

  cols() {
    return Math.max(20, Math.floor(this.main.clientWidth / this.cw));
  }

  visibleRows() {
    return Math.max(3, Math.floor(this.main.clientHeight / this.lh));
  }

  /** Must run before measuring the viewport and calling `app.prepare()`. */
  syncPanels() {
    const a = this.app;
    $("#rail").classList.toggle("hidden", !a.railOpen);
    const head = $("#session-head");
    if (head) head.hidden = !isRemoteWorkspace(a.shown().workspace);
    const q = a.previewing() || a.cur.readOnly ? null : a.cur.question;
    const wasOpen = this.form.open;
    this.form.sync(q);
    if (q && !wasOpen) this.onQuestion();
  }

  draw() {
    const a = this.app;
    this.drawSessionHead();
    this.drawTranscript();
    this.drawRail();
    this.drawQueue();
    this.drawComment();
    this.drawSep();
    this.drawPrompt();
    this.drawStatus();
    this.drawHelp();
    const v = a.cur;
    const title = a.railRows.find((r) => r.host === v.host && r.id === v.id)?.title;
    const wsBadge = workspaceBadge(v.workspace);
    const nextTitle = title
      ? `${fit(title, 40)}${wsBadge ? ` [${wsBadge}]` : ""} · rdsh`
      : (wsBadge ? `[${wsBadge}] · rdsh` : "rdsh");
    if (nextTitle !== this.fp.title) {
      this.fp.title = nextTitle;
      document.title = nextTitle;
    }
  }

  private drawSessionHead() {
    const el = $("#session-head");
    if (!el) return;
    const a = this.app;
    const v = a.shown();
    const ws = v.workspace;
    if (!isRemoteWorkspace(ws)) {
      this.fp.sessionHead = "";
      return;
    }
    const badge = workspaceBadge(ws) ?? "";
    const found = findWorkspaceInfo(a.providers(v.host), ws);
    const state = found?.info?.state ?? "";
    const cwd = ws.cwd ?? v.cwd;
    const canFork = !!found?.provider.caps.can_fork;
    const canPark = !!found?.provider.caps.can_park && (!found.info || isRunningState(state));
    const key = `${badge}:${state}:${cwd}:${canFork ? 1 : 0}:${canPark ? 1 : 0}`;
    if (key === this.fp.sessionHead) return;
    this.fp.sessionHead = key;

    const stateCls = isRunningState(state) ? "ok" : /^(error|failed)$/i.test(state) ? "bad" : "dim";
    const left = `<span class="ws-badge">◆ ${esc(badge)}</span>`
      + (state ? ` <span class="${stateCls}">${esc(state)}</span>` : "")
      + (cwd ? ` <span class="dim">${esc(cwd)}</span>` : "");
    let right = "";
    if (canFork) right += `<span class="ws-btn" data-act="fork">fork</span>`;
    if (canPark) right += `<span class="ws-btn" data-act="park">park</span>`;
    right += `<span class="ws-btn" data-act="workspaces">workspaces</span>`;
    el.innerHTML = `<span class="sh-l">${left}</span><span class="sh-r">${right}</span>`;
  }

  private visual(i: number): ClassRange[] {
    const app = this.app;
    const m = app.modeState;
    const c = app.cursor();
    if (m.kind === "vline") {
      const v = m.anchor;
      return i >= Math.min(v.row, c.row) && i <= Math.max(v.row, c.row) ? [{ a: 0, b: 1e9, cls: "vis" }] : [];
    }
    if (m.kind === "visual") {
      let s = m.anchor;
      let e = { row: c.row, col: c.col };
      if (e.row < s.row || (e.row === s.row && e.col < s.col)) [s, e] = [e, s];
      if (i < s.row || i > e.row) return [];
      return [{ a: i === s.row ? s.col : 0, b: i === e.row ? e.col + 1 : 1e9, cls: "vis" }];
    }
    return [];
  }

  private drawTranscript() {
    const a = this.app;
    const c = a.cursor();
    const rows = a.rows;
    const vis = a.visibleRows;
    const m = a.modeState;
    const q = m.kind === "search" ? m.text : a.lastSearch;
    const from = Math.max(0, c.top - 4);
    const to = Math.min(rows.length, c.top + vis + 4);
    const visKey = m.kind === "visual" || m.kind === "vline"
      ? `${m.kind}:${m.anchor.row},${m.anchor.col}:${c.row},${c.col}`
      : "";
    const linesKey = `${from}:${to}:${this.lh}:${q ?? ""}:${visKey}:${this.frames.deadVersion}`;

    let rowsSame = linesKey === this.fp.linesKey && this.fp.visibleRows.length === to - from;
    if (rowsSame) {
      for (let i = from; i < to; i++) {
        if (this.fp.visibleRows[i - from] !== rows[i]) {
          rowsSame = false;
          break;
        }
      }
    }

    if (!rowsSame) {
      let html = "";
      const snap: Row[] = new Array(to - from);
      for (let i = from; i < to; i++) {
        const r = rows[i];
        snap[i - from] = r;
        const visRanges = this.visual(i);
        const searchRanges: ClassRange[] = q ? matches(r.text, q).map(([start, end]) => ({ a: start, b: end, cls: "match" })) : [];
        const ranges = visRanges.length && searchRanges.length
          ? [...visRanges, ...searchRanges]
          : visRanges.length ? visRanges : searchRanges;
        const dead = r.dia && r.diaRow === 0 ? this.frames.dead.get(r.dia.key) : undefined;
        if (dead) {
          html += `<div class="row"><span>  </span><span class="bad">✗ diagram removed: ${esc(dead)}</span></div>`;
          continue;
        }
        html += `<div class="row${r.bg ? " " + r.bg : ""}"><span class="${r.g[1]}">${esc(r.g[0])}</span>${paint(r.segs, ranges)}</div>`;
      }
      const lines = $("#lines");
      lines.style.paddingTop = `${from * this.lh}px`;
      lines.innerHTML = html;
      this.fp.linesKey = linesKey;
      this.fp.visibleRows = snap;
    }

    const contentKey = `${c.top}:${rows.length}:${this.lh}`;
    if (contentKey !== this.fp.contentKey) {
      const content = $("#content");
      // A plain offset, not a transform: a transformed layer can be drawn less sharply.
      content.style.top = `${-c.top * this.lh}px`;
      content.style.height = `${rows.length * this.lh}px`;
      this.fp.contentKey = contentKey;
    }

    const width = this.main.clientWidth;
    const activeDiagramKey = m.kind === "diagram" ? m.diagram.key : "";
    const scanFrom = Math.max(0, c.top - 20 - MAX_DIAGRAM_ROWS);
    const scanTo = Math.min(rows.length, c.top + vis + 21);
    const visibleDiagrams: { i: number; key: string; script: string; title: string; rows: number }[] = [];
    let overlaysKey = `${width}:${this.lh}:${this.cw}:${activeDiagramKey}:${this.frames.deadVersion}`;
    for (let i = scanFrom; i < scanTo; i++) {
      const r = rows[i];
      if (!r.dia || r.diaRow !== 0) continue;
      const d = r.dia;
      if (i + d.rows < c.top - 20 || i > c.top + vis + 20) continue;
      visibleDiagrams.push({ i, key: d.key, script: d.script, title: d.title, rows: d.rows });
      overlaysKey += `|${i}:${d.key}:${d.rows}:${d.script.length}`;
    }
    if (overlaysKey !== this.fp.overlaysKey) {
      const live = new Set<string>();
      for (const d of visibleDiagrams) {
        live.add(d.key);
        const f = this.frames.get(d.key, d.script, d.title);
        if (!f) continue;
        f.style.display = "";
        f.style.top = `${d.i * this.lh + 2}px`;
        f.style.left = `${GUTTER * this.cw}px`;
        f.style.width = `${Math.min(width - (GUTTER + 2) * this.cw, 1200)}px`;
        f.style.height = `${d.rows * this.lh - 4}px`;
        f.classList.toggle("active", activeDiagramKey === d.key);
      }
      this.frames.hideExcept(live);
      this.fp.overlaysKey = overlaysKey;
    }

    const r = rows[c.row];
    const curCls = m.kind === "insert" || m.kind === "diagram" || m.kind === "form" || !r || r.dia ? "off" : a.railFocus ? "dim" : "";
    const ch = r && !r.dia ? (r.g[0] + r.text)[GUTTER + c.col] ?? " " : " ";
    const cursorKey = `${c.row}:${c.col}:${curCls}:${ch}:${this.lh}:${this.cw}`;
    if (cursorKey !== this.fp.cursorKey) {
      const cur = $("#cursor");
      cur.className = curCls;
      cur.style.top = `${c.row * this.lh}px`;
      cur.style.left = `${(GUTTER + c.col) * this.cw}px`;
      cur.style.width = `${this.cw}px`;
      // The character under the cursor, drawn inverted (no blend mode: it can blur the text).
      cur.textContent = ch;
      this.fp.cursorKey = cursorKey;
    }
  }

  private drawRail() {
    const a = this.app;
    if (!a.railOpen) {
      this.fp.rail = "closed";
      return;
    }
    const el = $("#rail");
    const rows = a.railRows;
    const vis = Math.max(1, Math.floor(el.clientHeight / this.lh) - 1);
    const sel = a.railIndex();
    const top = Math.max(0, Math.min(sel - Math.floor(vis / 2), rows.length - vis));
    const slice = rows.slice(top, top + vis);

    let hasSpinner = false;
    let rowsFp = "";
    for (let k = 0; k < slice.length; k++) {
      const r = slice[k];
      const current = !r.header && r.host === a.cur.host && r.id === a.cur.id;
      if (!r.header && r.live === "running" && (r.depth > 0 || !current)) hasSpinner = true;
      const ok = r.header ? (a.hosts[r.host]?.connected ? 1 : 0) : 0;
      const ws = r.depth === 0 ? (workspaceBadge(r.workspace) ?? "") : "";
      rowsFp += `\u0001${r.host}:${r.id}:${r.header ? 1 : 0}:${r.depth}:${r.live ?? ""}:${ok}:${ws}:${r.title}`;
    }
    const spinIdx = hasSpinner ? a.spin % SPIN.length : -1;
    const hasRemote = a.hasRemoteProviders(a.cur.host);
    const key = `${a.railFocus ? 1 : 0}:${a.railHidden}:${a.connected ? 1 : 0}:${hasRemote ? 1 : 0}:${a.cur.host}:${a.cur.id}:${sel}:${top}:${vis}:${spinIdx}:${rowsFp}`;
    if (key === this.fp.rail) return;
    this.fp.rail = key;

    const head = `<div class="row rbar"><span><span class="${a.railFocus ? "aqua" : "dim"} b"> SESSIONS</span>${a.railHidden ? `<span class="dim"> +${a.railHidden} old</span>` : ""}</span><span class="rbtn" data-act="new" title="${hasRemote ? "Workspaces / new session" : "New session"}">+</span></div>`;
    const spin = SPIN[a.spin % SPIN.length] + " ";
    let html = head;
    if (!rows.length) html += `<div class="row dim"> ${a.connected ? "no sessions here yet" : "connecting…"}</div>`;
    slice.forEach((r, k) => {
      const i = top + k;
      const selected = a.railFocus && i === sel;
      const current = !r.header && r.host === a.cur.host && r.id === a.cur.id;
      if (r.header) {
        const ok = a.hosts[r.host]?.connected;
        const label = fit(`${ok ? "◆" : "✗"} ${r.title}`, RAIL_W - 2);
        html += `<div class="row rhead ${selected ? "rsel" : ""}" data-i="${i}"> <span class="${ok ? "aqua" : "bad"}">${esc(label)}</span></div>`;
        return;
      }
      let pre: string, glyph: string, gc: string;
      if (r.depth === 0) {
        pre = " ";
        [glyph, gc] = current ? ["▸ ", "orange"] : r.live === "running" ? [spin, "run"] : ["  ", "dim"];
      } else {
        pre = "   ";
        [glyph, gc] = r.live === "running" ? [spin, "run"] : r.live === "done" ? ["● ", "ok"] : r.live === "failed" ? ["✗ ", "bad"] : ["· ", "dim"];
      }
      const cleanTitle = r.title.replace(/\s+/g, " ");
      const avail = RAIL_W - pre.length - glyph.length - 1;
      const ws = r.depth === 0 ? workspaceBadge(r.workspace) : null;
      const base = (r.depth ? "fgdim" : "") + (current ? " b" : "");
      if (ws) {
        const maxBadge = Math.min(ws.length, Math.max(8, Math.floor(avail / 2)));
        const badgeText = fit(ws, maxBadge);
        const titleW = Math.max(4, avail - badgeText.length - 1);
        const label = fit(cleanTitle, titleW).padEnd(titleW);
        html += `<div class="row ${selected ? "rsel" : ""}" data-i="${i}" title="${esc(`${cleanTitle} (${ws})`)}">${pre}<span class="${gc}">${glyph}</span><span class="${selected ? "" : base}">${esc(label)}</span> <span class="ws-badge">${esc(badgeText)}</span></div>`;
      } else {
        const label = fit(cleanTitle, avail);
        html += `<div class="row ${selected ? "rsel" : ""}" data-i="${i}">${pre}<span class="${gc}">${glyph}</span><span class="${selected ? "" : base}">${esc(label)}</span></div>`;
      }
    });
    el.innerHTML = html;
  }

  private drawComment() {
    const d = this.app.commentDraft();
    const key = d ? `${d.title}\u0000${d.excerpt}` : "";
    if (key === this.fp.comment) return;
    this.fp.comment = key;

    const el = $("#comment");
    const input = $("#comment-input") as HTMLTextAreaElement;
    if (!d) {
      if (!el.hidden) {
        el.hidden = true;
        input.blur();
      }
      return;
    }
    if (el.hidden) {
      el.hidden = false;
      input.value = d.body;
      input.focus();
    }
    el.querySelector(".chead")!.textContent = `${d.title} — Enter saves · Shift-Enter newline · Ctrl-Enter saves and sends · Esc cancels`;
    const lines = d.excerpt.split("\n");
    el.querySelector(".cquote")!.textContent = lines.slice(0, 4).join("\n") + (lines.length > 4 ? `\n… +${lines.length - 4} lines` : "");
  }

  private drawQueue() {
    const a = this.app;
    const el = $("#queue");
    const v = a.shown();
    const queued = a.previewing() ? [] : v.queued;
    const n = queued.length ? (Math.floor(el.clientWidth / this.cw) || 80) : 0;
    const editing = v.queueEdit?.id ?? -1;
    let key = `${queued.length}:${n}:${editing}`;
    for (let i = 0; i < queued.length; i++) key += `\u0001${queued[i].id}:${queued[i].text}`;
    if (key === this.fp.queue) return;
    this.fp.queue = key;

    el.hidden = !queued.length;
    if (!queued.length) {
      el.innerHTML = "";
      return;
    }
    const shown = queued.length > QUEUE_ROWS ? QUEUE_ROWS - 1 : queued.length;
    let html = "";
    queued.slice(0, shown).forEach((t, i) => {
      const first = t.text.split("\n").find((l) => l.trim())?.trim() ?? "";
      const more = t.text.trim().includes("\n") ? " …" : "";
      const head = ` ${t.id === editing ? "✎" : "○"} ${i + 1}. `;
      const body = fit(first, Math.max(1, n - head.length - more.length));
      html += `<div class="q${t.id === editing ? " edit" : ""}"><span class="purple">${esc(head)}</span>${esc(body)}<span class="dim">${more}</span></div>`;
    });
    if (queued.length > shown) html += `<div class="q dim">   +${queued.length - shown} more waiting</div>`;
    el.innerHTML = html;
  }

  private drawSep() {
    const a = this.app;
    const v = a.shown();
    const sepEl = $("#sep");
    const n = Math.floor(sepEl.clientWidth / this.cw);
    const preview = a.previewing();
    const secs = v.activity ? Math.floor((Date.now() - v.turnStarted) / 1000) : -1;
    const spinIdx = v.activity ? a.spin % SPIN.length : -1;
    const edit = preview ? null : v.queueEdit;
    const editKey = edit ? `${edit.submitted !== null ? 1 : 0}:${a.mode === "insert" ? 1 : 0}` : "";
    const nc = preview ? 0 : v.comments.length;
    const key = `${n}:${a.connected ? 1 : 0}:${preview ? 1 : 0}:${v.readOnly ? 1 : 0}:${v.activity ?? ""}:${secs}:${spinIdx}:${v.queued.length}:${editKey}:${nc}:${a.mode === "insert" ? 1 : 0}`;
    if (key === this.fp.sep) return;
    this.fp.sep = key;

    let left = "";
    let cls = "blue";
    if (v.activity) {
      left = ` ${SPIN[a.spin % SPIN.length]} ${v.activity} · ${secs}s `;
      cls = "run";
    } else if (preview) left = v.readOnly ? " preview · Enter opens " : " preview · Enter switches ";
    let queue = v.queued.length ? ` ${v.queued.length} queued` : "";
    if (edit) {
      const hint = edit.submitted !== null ? "saving edit…" : a.mode === "insert" ? "editing · Enter saves · Esc discards" : "editing · i to resume";
      queue += `${queue ? " · " : " "}${hint}`;
    } else if (queue && !preview) {
      queue += a.mode === "insert" ? " · ↑ recall" : " · i then ↑ recall";
    }
    if (queue) queue += " ";
    if (nc) queue += ` ● ${nc} comment${nc === 1 ? "" : "s"} queued (Q to review) `;
    if (!a.connected) {
      left = " disconnected from rdsh web — reconnecting… ";
      cls = "bad";
    }
    sepEl.innerHTML = `<span class="dim">──</span>${queue ? `<span class="aqua">${esc(queue)}</span>` : ""}${left ? `<span class="${cls}">${esc(left)}</span>` : ""}<span class="dim">${"─".repeat(Math.max(0, n - 2 - left.length - queue.length))}</span>`;
  }

  drawPrompt() {
    const inp = $("#input") as HTMLTextAreaElement;
    const a = this.app;
    const ro = a.previewing() || a.cur.readOnly;
    const rows = Math.min(10, Math.max(1, inp.value.split("\n").length));
    const key = `${ro ? 1 : 0}:${a.cur.readOnly ? 1 : 0}:${rows}`;
    if (key === this.fp.prompt) return;
    this.fp.prompt = key;

    inp.classList.toggle("ro", ro);
    inp.placeholder = a.cur.readOnly ? "read-only trace" : "";
    inp.rows = rows;
  }

  private drawStatus() {
    const a = this.app;
    const m = a.modeState;
    const asking = m.kind !== "form" && this.form.open;
    const minibuf = m.kind === "command" || m.kind === "search" || m.kind === "ws_prompt" ? m.text : "";
    const promptMeta = m.kind === "ws_prompt" ? `${m.action}:${m.provider}:${m.src ?? ""}` : "";
    const fwd = m.kind === "search" ? (m.forward ? 1 : 0) : 0;
    const leftKey = `${m.kind}:${minibuf}:${promptMeta}:${fwd}:${asking ? 1 : 0}:${a.railFocus ? 1 : 0}:${a.flash ?? ""}:${a.flashErr ? 1 : 0}`;
    if (leftKey !== this.fp.statusLeft) {
      this.fp.statusLeft = leftKey;
      const label = {
        normal: "NORMAL", insert: "INSERT", visual: "VISUAL", vline: "V-LINE",
        command: "COMMAND", search: "SEARCH", diagram: "DIAGRAM", form: "FORM", comment: "COMMENT", ws_prompt: "WORKSPACE",
      }[m.kind];
      // Classes, not style attributes: the page's CSP allows no inline styles.
      let left = `<span class="badge m-${m.kind}"> ${label} </span>`;
      if (m.kind === "command") left += ` :${esc(m.text)}<span class="caret"> </span>`;
      else if (m.kind === "search") left += ` ${m.forward ? "/" : "?"}${esc(m.text)}<span class="caret"> </span>`;
      else if (m.kind === "ws_prompt") {
        const prefix = m.action === "create" ? `new on ${m.provider}: ` : `fork ${m.provider}:${m.src ?? ""} → `;
        left += ` <span class="dim">${esc(prefix)}</span>${esc(m.text)}<span class="caret"> </span>`;
      } else {
        const what = a.railFocus ? "sessions" : m.kind === "diagram" ? "hjkl pan · +/- zoom · 0 reset · Esc leaves" : m.kind === "form" ? "answering" : asking ? "the agent asks: i answers the form · o replies in words" : "chat";
        left += `<span class="dim"> ${what} </span>`;
        if (a.flash) left += `<span class="${a.flashErr ? "err" : "run"}"> ${esc(a.flash)}</span>`;
      }
      $("#status .l").innerHTML = left;
    }

    const v = a.shown();
    const pend = `${a.count ?? ""}${a.pending === "W" ? "^␣" : a.pending ?? ""}`;
    const host = a.hosts.length > 1 ? `${a.hosts[v.host]?.name ?? "?"} @ ` : "";
    const wsBadge = workspaceBadge(v.workspace);
    const rightKey = `${pend}:${v.id}:${v.length ?? ""}:${a.effort}:${v.model}:${v.usage.prompt_tokens}:${v.usage.completion_tokens}:${host}:${wsBadge ?? ""}`;
    if (rightKey !== this.fp.statusRight) {
      this.fp.statusRight = rightKey;
      const k = (n: number) => (n >= 1000 ? `${(n / 1000).toFixed(1)}k` : String(n));
      const ws = wsBadge ? `<span class="ws-badge">${esc(wsBadge)}</span> · ` : "";
      const right = v.id
        ? `${ws}${v.length ? `len ${esc(v.length)} · ` : ""}<span class="e-${a.effort}">${esc(v.model || "?")}</span> · ↑${k(v.usage.prompt_tokens)} ↓${k(v.usage.completion_tokens)} · ${esc(host + v.id.slice(0, 15))} `
        : `<span class="e-${a.effort}">thinking ${a.effort}</span> `;
      $("#status .r").innerHTML = `${pend ? `<span class="fgdim">${esc(pend)}</span>   ` : ""}${right}`;
    }
  }

  private drawHelp() {
    const key = `${this.app.help ? 1 : 0}:${this.app.version}`;
    if (key === this.fp.help) return;
    this.fp.help = key;

    const el = $("#help");
    el.classList.toggle("open", this.app.help);
    if (!this.app.help) return;
    if (this.fp.helpBuiltVersion === this.app.version) return;
    this.fp.helpBuiltVersion = this.app.version;

    const H = (t: string) => `<span class="h">${t}</span>\n`;
    const K = (k: string, d: string) => `  <span class="k">${esc(k.padEnd(28))}</span>${esc(d)}\n`;
    el.innerHTML =
      H("rdsh web") + `  <span class="dim">rdsh ${esc(this.app.version)} · vim keys where the browser allows</span>\n\n` +
      H("Moving") + K("h j k l  w b e  0 ^ $", "counts work: 5j, 3w") + K("gg G 12G", "top, bottom, row") +
      K("Ctrl-d Ctrl-u Ctrl-f Ctrl-b", "half page, page") + K("Ctrl-e Ctrl-y  zz zt zb", "scroll") + K("H M L", "top, middle, bottom of the screen") +
      K("{ }", "previous / next entry") + "\n" +
      H("Transcript") + K("Tab  za  Enter", "fold or unfold tool output and reasoning") + K("/ ? n N", "search (smart case)") + K("gx", "open the link under the cursor in a new tab") + K("Enter on a task", "open the subagent's session; Ctrl-o or q comes back") + "\n" +
      H("Review") + K("c, or v/V then c", "comment on the line or selection (Enter in a file view); sent with your next message") +
      K("Q", "the comment queue: j/k, e edit, dd delete, D clear, q back") +
      K("F, :files", "files with uncommitted changes; Enter opens one, q comes back") +
      K("v V y yy", "select and copy") + K("Enter on a diagram", "interact: hjkl pan, +/- zoom, 0 reset, Esc leaves") +
      K("click in a diagram", "pick an item; it lands in the prompt as context") + "\n" +
      H("Sessions") + K("Ctrl-Space h / l", "focus the rail / back (the browser keeps Ctrl-w)") + K("j k 3j g G 5G", "move; the main view previews") +
      K("Enter, double-click", "switch to the session (resuming it); a host heading starts one") + K("W, :workspace", "workspaces: open, create (n), fork (f), park (p), remove (x)") + K("zh", "show or hide subagents finished over 5 min ago") +
      K("y  S  r", "copy id, hide rail, refresh") + "\n" +
      H("Prompt") + K("i a", "type; Enter sends, Shift-Enter or Ctrl-j newline, Esc leaves") +
      K("↑ ↓ in an empty prompt", "recall queued messages first, or browse history if none") +
      K("Enter / Esc in queued edit", "save in place / discard changes") +
      K("Ctrl-Enter", "send now: every waiting message starts at once, as one") +
      K("Tab", "complete the path before the cursor; a menu offers several matches") +
      K("Shift-Tab", "thinking effort (the model name's color)") + K("Ctrl-c", "interrupt the running turn") + "\n" +
      H("Commands") + K(":new [local|provider:id]  :ws", "new session or workspace picker (:ws fork, :ws park)") + K(":model [id]  :host user@box[:/dir]", "pick a model (or name one), add an SSH host") + K(":e path[:line]  :now", "open a file, send now") + K(":restart  :rail  :help", "restart the hub, toggle rail, this") +
      H("Questions") + K("i, when the agent asks", "answer its form: Tab fields, Enter next, Ctrl-Enter next form or submit") +
      K("o, or reply in words", "type an answer instead: your next message answers the form") + K("Esc", "back to the chat; the form waits") + "\n" +
      "\n" + H("Diagrams") + `  <span class="dim">Ask for a diagram: the model answers with a \`\`\`d3 block, drawn in a sandboxed frame.\n  It gets d3, svg, g (pan/zoom layer), W, H, C (palette), CH (char width) and pick(label).\n  "// rows: N" sets the height, "// title: ..." the caption.</span>\n\n` +
      `  <span class="dim">any key closes</span>`;
  }
}

export function paint(segs: Seg[], ranges: readonly ClassRange[]): string {
  const marked = ranges.length ? applyRanges(segs, ranges) : segs;
  let html = "";
  for (const [t, c] of marked) {
    if (!t) continue;
    const piece = esc(t);
    html += c ? `<span class="${c}">${piece}</span>` : piece;
  }
  return html;
}
