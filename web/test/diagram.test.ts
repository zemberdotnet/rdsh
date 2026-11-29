import assert from "node:assert/strict";
import { test } from "node:test";
import { Frames, MAX_HIDDEN_FRAMES } from "../src/diagram.ts";

interface FakeIframe {
  tagName: string;
  src: string;
  dataset: Record<string, string>;
  style: { display: string };
  removed: boolean;
  attrs: Record<string, string>;
  setAttribute(k: string, v: string): void;
  addEventListener(type: string, fn: () => void): void;
  remove(): void;
}

function makeLayer() {
  const mounted = new Set<FakeIframe>();
  const created: FakeIframe[] = [];
  const doc = {
    createElement(tag: string) {
      const el: FakeIframe = {
        tagName: tag.toUpperCase(),
        src: "",
        dataset: {},
        style: { display: "" },
        removed: false,
        attrs: {},
        setAttribute(k, v) { this.attrs[k] = v; },
        addEventListener() {},
        remove() {
          this.removed = true;
          mounted.delete(this);
        },
      };
      created.push(el);
      return el;
    },
  };
  const layer = {
    ownerDocument: doc,
    appendChild(el: FakeIframe) { mounted.add(el); return el; },
  };
  return { layer: layer as unknown as HTMLElement, mounted, created };
}

test("Frames evicts least-recently-used hidden iframes past MAX_HIDDEN_FRAMES without marking them dead", () => {
  assert.equal(MAX_HIDDEN_FRAMES, 6);
  const { layer, mounted, created } = makeLayer();
  let n = 0;
  const frames = new Frames(layer, () => `http://d${++n}.localhost:8080/frame`, 2);

  // Create a, b, c one by one, scrolling so only the newest is visible.
  frames.get("a", "s1", "A");
  frames.hideExcept(new Set(["a"]));
  frames.get("b", "s2", "B");
  frames.hideExcept(new Set(["b"]));
  frames.get("c", "s3", "C");
  frames.hideExcept(new Set(["c"]));
  assert.equal(frames.size, 3, "1 visible + 2 hidden fits within maxHidden=2");
  assert.equal(mounted.size, 3);

  // Accessing d leaves 3 hidden (a, b, c) -> oldest hidden ("a") is evicted.
  frames.get("d", "s4", "D");
  frames.hideExcept(new Set(["d"]));
  assert.equal(frames.size, 3);
  assert.equal(mounted.size, 3);
  assert.equal(frames.has("a"), false, "oldest hidden frame a was evicted");
  assert.equal(frames.dead.has("a"), false, "eviction does not mark frame dead");
  assert.equal(created[0].removed, true, "evicted iframe is removed from the DOM");
  assert.ok(frames.has("b") && frames.has("c") && frames.has("d"));

  // Re-visiting b refreshes its LRU position ahead of c and d.
  const bEl = frames.get("b", "s2", "B");
  assert.strictEqual(bEl, created[1] as unknown as HTMLIFrameElement, "cached hidden frame is reused");
  frames.hideExcept(new Set(["b"]));

  // Viewing e now evicts c (oldest hidden), NOT b.
  frames.get("e", "s5", "E");
  frames.hideExcept(new Set(["e"]));
  assert.equal(frames.has("c"), false, "least-recently-used c was evicted");
  assert.ok(frames.has("b") && frames.has("d") && frames.has("e"));

  // Scrolling back to previously evicted "a" cleanly recreates a new iframe.
  const a2 = frames.get("a", "s1", "A");
  assert.ok(a2 !== null);
  assert.notStrictEqual(a2, created[0] as unknown as HTMLIFrameElement);
  assert.equal(frames.has("a"), true);
});
