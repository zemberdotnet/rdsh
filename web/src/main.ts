import { App } from "./app.ts";
import { ChoiceMenu } from "./choice-menu.ts";
import { keyName, Keys } from "./keys.ts";
import { linkAt } from "./layout.ts";
import { browserPlatform } from "./platform.ts";
import type { ClientMsg, ServerMsg } from "./proto.ts";
import { GUTTER, View } from "./view.ts";

const input = document.querySelector("#input") as HTMLTextAreaElement;
const commentInput = document.querySelector("#comment-input") as HTMLTextAreaElement;
const main = document.querySelector("#main") as HTMLElement;
const railEl = document.querySelector("#rail") as HTMLElement;
const sessionHead = document.querySelector("#session-head") as HTMLElement;
const formEl = document.querySelector("#form") as HTMLElement;

let ws: WebSocket | null = null;
let frame = 0;
const redraw = () => {
  if (!frame) frame = requestAnimationFrame(() => {
    frame = 0;
    view.syncPanels();
    app.prepare(view.cols(), view.visibleRows());
    view.draw();
  });
};

const pathMenu = new ChoiceMenu<string>("Path completions");
const platform = browserPlatform({
  choosePath: (paths, pick) =>
    pathMenu.show(document.querySelector("#prompt") as HTMLElement, paths.map((p) => ({ label: p, value: p })), pick, { owner: input }),
  diagramErrors: () => {
    const out = [...view.frames.errors.values()];
    view.frames.errors.clear();
    return out;
  },
});

const app = new App(
  (m: ClientMsg) => ws?.readyState === WebSocket.OPEN && ws.send(JSON.stringify(m)),
  redraw,
  { get: () => input.value, set: (s) => { input.value = s; } },
  platform,
);
const view = new View(app);
const keys = new Keys(app, view, input);

let backoff = 200;
function connect() {
  const proto = location.protocol === "https:" ? "wss:" : "ws:";
  const sock = new WebSocket(`${proto}//${location.host}/ws`);
  ws = sock;
  sock.onopen = () => { backoff = 200; };
  sock.onmessage = (ev) => {
    let m: ServerMsg;
    try {
      m = JSON.parse(ev.data);
    } catch {
      return;
    }
    app.onServer(m);
  };
  sock.onclose = () => {
    if (ws !== sock) return;
    app.onSocketClosed();
    redraw();
    setTimeout(connect, backoff);
    backoff = Math.min(backoff * 2, 8000);
  };
}

function dispatchKeydown(e: KeyboardEvent) {
  const mode = app.modeState.kind;
  if (mode === "insert" && document.activeElement === input) {
    if (pathMenu.handle(e) || keys.insertKey(e)) {
      e.preventDefault();
      redraw();
    }
    return;
  }
  if (mode === "comment" && document.activeElement === commentInput) {
    if (e.key === "Escape") app.closeComment();
    else if (e.key === "Enter" && !e.shiftKey && !e.altKey) {
      app.saveComment(commentInput.value);
      if (e.ctrlKey) app.sendNow();
    } else return;
    e.preventDefault();
    e.stopPropagation();
    commentInput.value = "";
    redraw();
    return;
  }
  if (keys.handle(e)) {
    e.preventDefault();
    redraw();
  }
}

document.addEventListener("keydown", dispatchKeydown);

input.addEventListener("input", () => { app.histPos = null; pathMenu.close(); view.drawPrompt(); });
window.addEventListener("resize", () => pathMenu.position());
input.addEventListener("focus", () => {
  if (app.mode === "insert") return;
  if (app.previewing() || app.cur.readOnly) {
    input.blur();
    return;
  }
  app.focusRail(false);
  app.enterInsert();
  redraw();
});
input.addEventListener("blur", () => {
  pathMenu.close();
  if (app.mode === "insert") {
    app.enterNormal();
    redraw();
  }
});

// Untrusted diagram scripts can post arbitrary messages, so never allow typing, sending, or commands.
const FRAME_KEYS = /^(Escape|C-Space|C-w)$/;
window.addEventListener("message", (ev) => {
  const k = view.frames.keyOf(ev.source);
  if (!k || !ev.data || typeof ev.data !== "object") return;
  const m = view.frames.receive(k, ev.data);
  if (!m) return redraw();
  if (m.type === "focus") {
    const activeKey = app.modeState.kind === "diagram" ? app.modeState.diagram.key : null;
    if (activeKey !== k) {
      app.focusRail(false);
      if (document.activeElement === input) input.blur();
      keys.enterDiagram(k, false);
    }
  } else if (m.type === "pick") {
    const dia = app.rows.find((r) => r.dia?.key === k)?.dia;
    app.setFlash(`picked "${m.label.slice(0, 80)}" — it's in the prompt`);
    if (!app.previewing() && !app.cur.readOnly) {
      input.value += (input.value && !/\s$/.test(input.value) ? " " : "") + `[${dia?.title ?? "diagram"}: ${m.label}] `;
    }
  } else {
    const name = keyName({ key: m.key, ctrlKey: m.ctrl, shiftKey: m.shift, altKey: m.alt });
    const windowKey = app.pending === "W" && /^(h|l|C-h|C-l)$/.test(name);
    if (FRAME_KEYS.test(name) || windowKey) {
      // Take the focus back so the next keys come to the page, not through the frame.
      if (document.activeElement instanceof HTMLIFrameElement) document.activeElement.blur();
      keys.handle({ key: m.key, ctrlKey: m.ctrl, shiftKey: m.shift, altKey: m.alt });
    }
  }
  redraw();
});

view.frames.onChange = redraw;

railEl.addEventListener("mousedown", (ev) => {
  const act = (ev.target as HTMLElement).closest("[data-act='new']") as HTMLElement | null;
  if (act) {
    ev.preventDefault();
    if (document.activeElement === input) input.blur();
    app.startNew(app.railSel?.host ?? app.cur.host);
    redraw();
    return;
  }
  const row = (ev.target as HTMLElement).closest(".row[data-i]") as HTMLElement | null;
  if (!row) return;
  ev.preventDefault();
  if (document.activeElement === input) input.blur();
  app.focusRail(true);
  app.selectRail(Number(row.dataset.i));
  redraw();
});
railEl.addEventListener("dblclick", (ev) => {
  if ((ev.target as HTMLElement).closest("[data-act]")) return;
  app.openSelected();
  redraw();
});

sessionHead?.addEventListener("mousedown", (ev) => {
  const btn = (ev.target as HTMLElement).closest("[data-act]") as HTMLElement | null;
  if (!btn) return;
  ev.preventDefault();
  if (document.activeElement === input) input.blur();
  const act = btn.dataset.act;
  if (act === "fork") app.forkActiveWorkspace();
  else if (act === "park") app.parkActiveWorkspace();
  else if (act === "workspaces") app.openWorkspaces(app.shown().host);
  redraw();
});

main.addEventListener("mousedown", (ev) => {
  if ((ev.target as HTMLElement).tagName === "IFRAME") return;
  ev.preventDefault();
  if (app.railFocus) app.focusRail(false);
  if (document.activeElement === input) input.blur();
  if (app.mode === "diagram") keys.leaveDiagram();
  if (app.mode !== "visual" && app.mode !== "vline") app.enterNormal();
  app.relayout(view.cols());
  app.clamp(view.visibleRows());
  const rect = main.getBoundingClientRect();
  const c = app.cursor();
  c.row = Math.min(app.rows.length - 1, c.top + Math.floor((ev.clientY - rect.top) / view.lh));
  const raw = Math.floor((ev.clientX - rect.left) / view.cw) - GUTTER;
  c.col = Math.max(0, raw);
  c.want = c.col;
  c.follow = false;
  const ws = app.workspaceView;
  if (ws) {
    const hit = ws.hits.find((h) => h.row === c.row && raw >= h.start && raw < h.end);
    if (hit) {
      ws.sel = hit.item;
      app.workspaceAction(hit.act);
      redraw();
      return;
    }
    const idx = ws.itemRows.indexOf(c.row);
    if (idx >= 0) {
      ws.sel = idx;
      if (ev.detail >= 2) app.workspaceAction("open");
      redraw();
      return;
    }
  }
  const href = raw >= 0 ? linkAt(app.rows[c.row], raw) : undefined;
  if (href) app.openHref(href);
  else if (raw < 0 && app.rows[c.row]?.g[0].trim()) keys.fold();
  redraw();
});

main.addEventListener("wheel", (ev) => {
  ev.preventDefault();
  const c = app.cursor();
  const vis = view.visibleRows();
  c.top = Math.max(0, Math.min(app.rows.length - vis, c.top + Math.sign(ev.deltaY) * 3));
  if (c.row < c.top) c.row = c.top;
  if (c.row >= c.top + vis) c.row = c.top + vis - 1;
  c.follow = false;
  redraw();
}, { passive: false });

setInterval(() => view.frames.watch(), 1000);

setInterval(() => {
  if (!app.busy()) return;
  app.spin++;
  redraw();
}, 100);
// Lets finished subagents age out of the rail.
setInterval(redraw, 30_000);

window.addEventListener("resize", () => { view.measure(); redraw(); });
document.fonts.ready.then(() => { view.measure(); redraw(); });
view.measure();
redraw();
connect();
view.frames.onError = (title) => {
  app.setFlash(`diagram "${title}" failed — the error goes to the model with your next message`, true);
  redraw();
};

const form = view.form;
form.onAnswer = (a) => { app.answer(a); redraw(); };
form.onFlash = (s, err) => { app.setFlash(s, err); redraw(); };
form.onLeave = (words) => {
  app.enterNormal();
  if (words) keys.startInsert();
  redraw();
};
formEl.addEventListener("focusin", () => {
  if (app.mode !== "form") {
    app.focusRail(false);
    app.enterForm();
    redraw();
  }
});
formEl.addEventListener("focusout", (e) => {
  if (!form.has(e.relatedTarget as Node | null) && app.mode === "form") {
    app.enterNormal();
    redraw();
  }
});
view.onQuestion = () => {
  if (app.mode === "normal" && !app.railFocus) setTimeout(() => form.focus(), 0);
  else app.setFlash("the agent asks something — Esc, then i to answer");
};
