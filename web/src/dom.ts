import type { Seg } from "./layout.ts";

const ESC: Record<string, string> = {
  "&": "&amp;",
  "<": "&lt;",
  ">": "&gt;",
  '"': "&quot;",
  "'": "&#39;",
};

export function esc(s: string): string {
  return s.replace(/[&<>"']/g, (c) => ESC[c]);
}

export interface RawHtml {
  readonly __rawHtml: string;
}

export function raw(s: string): RawHtml {
  return { __rawHtml: s };
}

export function html(strings: TemplateStringsArray, ...values: unknown[]): string {
  let out = strings[0];
  for (let i = 0; i < values.length; i++) {
    const v = values[i];
    if (v != null && typeof v === "object" && "__rawHtml" in v) {
      out += (v as RawHtml).__rawHtml;
    } else if (v != null) {
      out += esc(String(v));
    }
    out += strings[i + 1];
  }
  return out;
}

/** Half-open column range `[a, b)` with a CSS class to add. */
export interface ClassRange {
  readonly a: number;
  readonly b: number;
  readonly cls: string;
}

/** Earlier ranges take precedence on overlap (visual selection over search highlight). */
function normalizeRanges(ranges: readonly ClassRange[]): ClassRange[] {
  let sorted = true;
  let prevEnd = -Infinity;
  let validCount = 0;
  for (let i = 0; i < ranges.length; i++) {
    const r = ranges[i];
    if (r.a >= r.b) {
      sorted = false;
      continue;
    }
    validCount++;
    if (r.a < prevEnd) sorted = false;
    prevEnd = r.b;
  }
  if (validCount === 0) return [];
  if (sorted) return ranges as ClassRange[];

  const events: { pos: number; idx: number; add: boolean }[] = [];
  for (let i = 0; i < ranges.length; i++) {
    const r = ranges[i];
    if (r.a < r.b) {
      events.push({ pos: r.a, idx: i, add: true });
      events.push({ pos: r.b, idx: i, add: false });
    }
  }
  events.sort((x, y) => x.pos - y.pos);

  const active = new Set<number>();
  const out: ClassRange[] = [];
  let e = 0;
  while (e < events.length) {
    const pos = events[e].pos;
    while (e < events.length && events[e].pos === pos) {
      const ev = events[e++];
      if (ev.add) active.add(ev.idx);
      else active.delete(ev.idx);
    }
    if (e < events.length && active.size > 0) {
      const nextPos = events[e].pos;
      if (nextPos > pos) {
        let win = Infinity;
        for (const idx of active) if (idx < win) win = idx;
        const cls = ranges[win].cls;
        const last = out[out.length - 1];
        if (last && last.b === pos && last.cls === cls) {
          out[out.length - 1] = { a: last.a, b: nextPos, cls };
        } else {
          out.push({ a: pos, b: nextPos, cls });
        }
      }
    }
  }
  return out;
}

export function applyRanges(segs: readonly Seg[], ranges: readonly ClassRange[], offset = 0): Seg[] {
  if (!ranges.length || !segs.length) return segs as Seg[];
  const spans = normalizeRanges(ranges);
  if (!spans.length) return segs as Seg[];

  const out: Seg[] = [];
  let col = offset;
  let ri = 0;
  for (const [t, c, ...rest] of segs) {
    const len = t.length;
    if (len === 0) continue;
    const segEnd = col + len;
    while (ri < spans.length && spans[ri].b <= col) ri++;
    let i = 0;
    while (i < len) {
      const pos = col + i;
      while (ri < spans.length && spans[ri].b <= pos) ri++;
      if (ri >= spans.length || spans[ri].a >= segEnd) {
        out.push([t.slice(i), c, ...rest]);
        break;
      }
      const sp = spans[ri];
      if (pos < sp.a) {
        const end = Math.min(len, sp.a - col);
        out.push([t.slice(i, end), c, ...rest]);
        i = end;
      } else {
        const end = Math.min(len, sp.b - col);
        const cls = c ? `${c} ${sp.cls}` : sp.cls;
        out.push([t.slice(i, end), cls, ...rest]);
        i = end;
      }
    }
    col = segEnd;
  }
  return out;
}
