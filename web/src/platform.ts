// Typed platform adapter: isolates browser globals (`window`, `location`, `history`, `navigator`)
// from `App` so state logic stays pure and trivially testable in Node.

export interface DiagramError {
  title: string;
  message: string;
}

export interface Platform {
  openUrl(url: string): void;
  readHash(): string;
  writeHash(hash: string): void;
  choosePath(paths: string[], pick: (path: string) => void): void;
  diagramErrors(): DiagramError[];
  copy(text: string): Promise<void>;
  reload(): void;
  stashDraft(key: string, text: string): void;
  takeDraft(key: string): string | null;
}

const DRAFT_PREFIX = "rdsh:draft:";

/** Browser-backed defaults with optional overrides for tests or embedding. */
export function browserPlatform(overrides: Partial<Platform> = {}): Platform {
  return {
    openUrl: (url) => {
      if (typeof window !== "undefined") window.open(url, "_blank", "noopener");
    },
    readHash: () => (typeof location !== "undefined" ? location.hash : ""),
    writeHash: (hash) => {
      if (typeof location !== "undefined" && typeof history !== "undefined" && location.hash !== hash) {
        history.replaceState(null, "", hash);
      }
    },
    choosePath: () => {},
    diagramErrors: () => [],
    copy: (text) => {
      if (typeof navigator !== "undefined" && navigator.clipboard) {
        return navigator.clipboard.writeText(text);
      }
      return Promise.reject(new Error("clipboard unavailable"));
    },
    reload: () => {
      if (typeof location !== "undefined") location.reload();
    },
    stashDraft: (key, text) => {
      if (typeof sessionStorage === "undefined") return;
      try {
        if (text) sessionStorage.setItem(DRAFT_PREFIX + key, text);
        else sessionStorage.removeItem(DRAFT_PREFIX + key);
      } catch {
        // Ignore storage quota or privacy-mode errors.
      }
    },
    takeDraft: (key) => {
      if (typeof sessionStorage === "undefined") return null;
      try {
        const full = DRAFT_PREFIX + key;
        const val = sessionStorage.getItem(full);
        if (val !== null) sessionStorage.removeItem(full);
        return val;
      } catch {
        return null;
      }
    },
    ...overrides,
  };
}
