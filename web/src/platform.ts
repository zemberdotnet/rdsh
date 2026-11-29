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
}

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
    ...overrides,
  };
}
