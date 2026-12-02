import type { ProviderSummary, WorkspaceInfo, WorkspaceRef } from "./proto.ts";

export function isRemoteWorkspace(ws?: WorkspaceRef | null): ws is WorkspaceRef {
  return !!ws && ws.provider !== "local";
}

export function workspaceBadge(ws?: WorkspaceRef | null, includeLocal = false): string | null {
  if (!ws) return null;
  if (ws.provider === "local") return includeLocal ? "local" : null;
  return ws.id ? `${ws.provider}:${ws.id}` : ws.provider;
}

export function isRunningState(state: string): boolean {
  return state.toLowerCase() === "running";
}

export function remoteProviders(providers: readonly ProviderSummary[]): ProviderSummary[] {
  return providers.filter((p) => p.name !== "local" && (p.caps.can_list || p.caps.can_create));
}

export function hasRemoteProviders(providers: readonly ProviderSummary[]): boolean {
  return remoteProviders(providers).length > 0;
}

export function findWorkspaceInfo(providers: readonly ProviderSummary[], ws?: WorkspaceRef | null): { provider: ProviderSummary; info?: WorkspaceInfo } | null {
  if (!ws) return null;
  const provider = providers.find((p) => p.name === ws.provider);
  if (!provider) return null;
  const info = provider.workspaces.find((w) => w.id === ws.id);
  return { provider, info };
}

export function parseWorkspaceSpec(spec: string): { provider: string; id: string } | null {
  const i = spec.indexOf(":");
  if (i <= 0 || i === spec.length - 1) return null;
  const provider = spec.slice(0, i).trim();
  const id = spec.slice(i + 1).trim();
  return provider && id ? { provider, id } : null;
}

export type WorkspaceItem =
  | { kind: "local" }
  | { kind: "attach"; provider: ProviderSummary; workspace: WorkspaceInfo }
  | { kind: "create"; provider: ProviderSummary };

export function buildWorkspaceItems(providers: readonly ProviderSummary[]): WorkspaceItem[] {
  const items: WorkspaceItem[] = [{ kind: "local" }];
  for (const provider of remoteProviders(providers)) {
    if (provider.caps.can_list) {
      for (const workspace of provider.workspaces) {
        items.push({ kind: "attach", provider, workspace });
      }
    }
    if (provider.caps.can_create) {
      items.push({ kind: "create", provider });
    }
  }
  return items;
}
