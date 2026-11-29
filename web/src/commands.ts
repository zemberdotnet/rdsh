// `:command` dispatch for the command line.

import { splitLine } from "./layout.ts";

export interface CommandContext {
  showHelp(): void;
  newSession(): void;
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
      ctx.newSession();
      return;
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
