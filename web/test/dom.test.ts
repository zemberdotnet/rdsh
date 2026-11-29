import assert from "node:assert/strict";
import { test } from "node:test";
import { applyRanges, esc, html, raw } from "../src/dom.ts";
import type { Seg } from "../src/layout.ts";
import { paint } from "../src/view.ts";

test("esc and html escape untrusted values while preserving raw fragments", () => {
  assert.equal(esc(`<a href="x&y">'z'</a>`), "&lt;a href=&quot;x&amp;y&quot;&gt;&#39;z&#39;&lt;/a&gt;");
  const badge = raw(`<span class="b">ok</span>`);
  const out = html`<div>${badge}: ${'<script>"alert"</script>'}</div>`;
  assert.equal(out, `<div><span class="b">ok</span>: &lt;script&gt;&quot;alert&quot;&lt;/script&gt;</div>`);
});

test("applyRanges sweeps sorted, unsorted, and overlapping ranges in O(segs + ranges)", () => {
  const segs: Seg[] = [["alpha ", "kw"], ["beta", "", "https://example.com"], [" gamma", "dim"]];

  // Sorted disjoint ranges across segment boundaries preserve href and base classes.
  assert.deepEqual(applyRanges(segs, [{ a: 2, b: 8, cls: "match" }, { a: 12, b: 15, cls: "addw" }]), [
    ["al", "kw"],
    ["pha ", "kw match"],
    ["be", "match", "https://example.com"],
    ["ta", "", "https://example.com"],
    [" g", "dim"],
    ["amm", "dim addw"],
    ["a", "dim"],
  ]);

  // Earlier range wins on overlap (e.g. visual selection over search match), even if unsorted.
  assert.deepEqual(
    applyRanges([["0123456789", ""]], [{ a: 3, b: 7, cls: "vis" }, { a: 1, b: 9, cls: "match" }]),
    [
      ["0", ""],
      ["12", "match"],
      ["3456", "vis"],
      ["78", "match"],
      ["9", ""],
    ],
  );

  // Offset shifts segment coordinates cleanly; empty/inverted ranges are ignored.
  assert.deepEqual(
    applyRanges([["abc", "c"]], [{ a: 10, b: 10, cls: "x" }, { a: 12, b: 11, cls: "x" }, { a: 11, b: 12, cls: "hi" }], 10),
    [["a", "c"], ["b", "c hi"], ["c", "c"]],
  );
});

test("paint renders sweep-line marked segments with HTML escaping", () => {
  const segs: Seg[] = [["a < b", "kw"], [" & c", ""]];
  const rendered = paint(segs, [{ a: 2, b: 7, cls: "vis" }, { a: 0, b: 10, cls: "match" }]);
  assert.equal(
    rendered,
    '<span class="kw match">a </span><span class="kw vis">&lt; b</span><span class="vis"> &amp;</span><span class="match"> c</span>',
  );
});
