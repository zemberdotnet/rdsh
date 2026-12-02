import { splitLine } from "./layout.ts";
import { parseWorkspaceSpec } from "./workspace.ts";

export interface CommandContext {
  showHelp(): void;
  startNew(): void;
  newSession(): void;
  openWorkspaces(): void;
  refreshWorkspaces(): void;
  openWorkspace(provider: string, id: string): void;
  createWorkspace(provider: string, id: string): void;
  forkActiveWorkspace(dst?: string): void;
  parkActiveWorkspace(): void;
  pickModel(): void;
  setModel(model: string): void;
  addHost(spec: string): void;
  restart(target?: "all" | "web"): void;
  toggleRail(): void;
  openFile(path: string, line?: number): void;
  changedFiles(): void;
  sendNow(): void;
  setFlash(msg: string, err?: boolean): void;
}

export function dispatchCommand(cmd: string, ctx: CommandContext): void {
  const [name, ...rest] = cmd.trim().split(/\s+/);
  const arg = rest.join(" ");
  switch (name) {
    case "":
      return;
    case "help":
    case "h":
      ctx.showHelp();
      return;
    case "new":
      if (!arg) ctx.startNew();
      else if (arg === "local") ctx.newSession();
      else {
        const ws = parseWorkspaceSpec(arg);
        if (ws) ctx.openWorkspace(ws.provider, ws.id);
        else ctx.setFlash("usage: :new [local | provider:id]", true);
      }
      return;
    case "workspace":
    case "workspaces":
    case "ws": {
      const [sub, ...subRest] = rest;
      if (!sub) {
        ctx.openWorkspaces();
      } else if (sub === "refresh" || sub === "list") {
        ctx.refreshWorkspaces();
      } else if (sub === "fork") {
        ctx.forkActiveWorkspace(subRest.join(" ").trim() || undefined);
      } else if (sub === "park") {
        ctx.parkActiveWorkspace();
      } else if (sub === "new") {
        if (subRest.length >= 2) ctx.createWorkspace(subRest[0], subRest.slice(1).join(" "));
        else ctx.setFlash("usage: :ws new <provider> <id>", true);
      } else {
        const ws = parseWorkspaceSpec(arg);
        if (ws) ctx.openWorkspace(ws.provider, ws.id);
        else ctx.setFlash("usage: :ws [refresh | fork [id] | park | new <provider> <id> | provider:id]", true);
      }
      return;
    }
    case "q":
    case "q!":
    case "qa":
    case "quit":
      ctx.setFlash("close the tab to leave; sessions keep running in the hub");
      return;
    case "model":
      if (!arg) ctx.pickModel();
      else ctx.setModel(arg);
      return;
    case "host":
      if (!arg) ctx.setFlash(":host user@box[:/dir]", true);
      else ctx.addHost(arg);
      return;
    case "restart":
      if (!arg) ctx.restart();
      else if (arg === "all" || arg === "web") ctx.restart(arg);
      else ctx.setFlash("usage: :restart [all|web]", true);
      return;
    case "rail":
      ctx.toggleRail();
      return;
    case "e": {
      if (!arg) {
        ctx.setFlash("usage: :e path[:line]", true);
        return;
      }
      const [path, line] = splitLine(arg);
      ctx.openFile(path, line);
      return;
    }
    case "files":
      ctx.changedFiles();
      return;
    case "now":
      ctx.sendNow();
      return;
  }
  ctx.setFlash(`unknown command: ${name}`, true);
}
