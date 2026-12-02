# rdsh

Local-first engineering workspace suite written in Rust: a persistent session hub, a modal browser workbench with built-in diff review, pluggable multi-workspace providers (local host and remote microVMs), and MCP tool integration.

## Build & CLI

```sh
nix develop                                   # or `direnv allow`
cargo build --release
```

Running `rdsh` with no subcommand prints the help menu.

```sh
rdsh auth login [chatgpt|openai|deepseek]     # store provider credentials (~/.config/rdsh/credentials.json)
rdsh auth status                              # inspect active logins, env overrides, and default model
rdsh auth logout [provider|--all]             # remove stored credentials

rdsh ui [-C DIR] [-r ID] [-m MODEL] [--port N] [--no-open]   # start browser workbench
rdsh run [-C DIR] [-r ID] [-m MODEL] <PROMPT>                # execute one headless turn

rdsh session list [--all] [-C DIR]            # list recorded JSONL sessions
rdsh session trace [ID|last] [--json]         # inspect a session trace (subagents: <id>-subN)
rdsh session prune                            # remove empty session traces

rdsh hub status | restart | stop | serve | connect           # control background session hub
rdsh config show | path                                      # inspect merged config (secrets redacted) and paths
```

Environment variables (`RDSH_MODEL`, `OPENAI_API_KEY`, `OPENAI_BASE_URL`, `DEEPSEEK_API_KEY`, `DEEPSEEK_BASE_URL`, `KAGI_API_KEY`, `KAGI_BASE_URL`) override stored credentials and are also loaded from `./.env`.

## Workspaces

A single `rdsh` hub manages sessions across **local directories** and **pluggable remote workspace providers** (`WorkspaceProvider`). Each session persists its `WorkspaceRef { provider, id, cwd }` in its trace header, so resuming a session re-attaches to the same workspace (or restores its last durable checkpoint).

Configure providers in `~/.config/rdsh/config.json`:

```json
{
  "workspace_providers": {
    "niwo": {
      "kind": "agentvm",
      "workers": ["niwo@niwo"],
      "image": "fullstack"
    }
  }
}
```

- **Multiplexed transport:** All sessions targeting a provider share one persistent `agentvm serve --stdio` connection.
- **UI parity (`W` / `:ws` / `+`):** List workspaces across configured providers, attach a session to an existing workspace, or create (`n`), CoW-fork (`f`), park (`p`), and remove (`x`) workspaces based on each provider's advertised capabilities.
- **Agent parity:** When remote providers are configured, agents receive a generic `workspace` tool (`list`, `create`, `fork`, `park`, `remove`).
- **Ad-hoc CLI override:** `--vm <branch> --vm-worker <dest> [--vm-image <name>] [--vm-seed <branch>] [--vm-provider-cmd <cmd>]` registers an ad-hoc provider and selects it for `ui` or `run`.

## MCP Integration

Configure external stdio MCP servers in `~/.config/rdsh/config.json`:

```json
{
  "mcp_servers": {
    "agentvm": {
      "command": "ssh",
      "args": ["-T", "niwo@niwo", "agentvm", "mcp"],
      "env": {},
      "timeout_secs": 60
    }
  }
}
```

Servers connect concurrently on session startup (best-effort: a failing server is logged and skipped without blocking startup). Discovered tools are registered as `mcp__<server>__<tool>` via a layered `McpTransport` -> `McpClient` -> `McpManager` -> `McpTool` stack designed to support additional transports and Code Mode without changing core interfaces.

## Providers, Models & Configuration

- **`chatgpt`**: OAuth login via browser redirect (`localhost:1455`) or `--device` code for headless/SSH hosts; targets `chatgpt.com/backend-api/codex` with automatic token refresh.
- **`openai`**: Responses API (`OPENAI_API_KEY`, `OPENAI_BASE_URL`).
- **`deepseek`**: OpenAI-compatible Chat Completions API (`DEEPSEEK_API_KEY`, `DEEPSEEK_BASE_URL`).
- **`kagi`**: Optional `web_search` and `web_fetch` tools when `KAGI_API_KEY` is set.

All keys in `~/.config/rdsh/config.json` are optional:

```json
{
  "model": "gpt-6.2-sol",
  "models": ["gpt-6.2-sol", "deepseek-flash"],
  "effort": "high",
  "max_steps": 200,
  "subagent_max_steps": 0,
  "max_tool_output_chars": 30000,
  "bash_timeout_secs": 120,
  "max_retries": 3,
  "stream_idle_timeout_secs": 180,
  "serve_idle_secs": 1800,
  "sessions_dir": "/path/to/sessions",
  "hosts": [{ "name": "build", "ssh": "user@build-box", "dir": "/srv/app" }],
  "workspace_providers": {},
  "default_workspace": null,
  "mcp_servers": {}
}
```

## Workbench & Keybindings

The browser workbench binds `127.0.0.1:7357` (loopback only, authenticated by a local token in `$XDG_RUNTIME_DIR/rdsh/web.token` exchanged for an `HttpOnly; SameSite=Strict` cookie). Remote access uses SSH port forwarding (`ssh -L 7357:127.0.0.1:7357 host`).

| Keys | Action |
| --- | --- |
| `h j k l`, `w b e`, `0 ^ $`, `gg G 42G` | Cursor movement (supports counts) |
| `Ctrl-d/u/f/b`, `Ctrl-e/y`, `H M L`, `zz zt zb` | Viewport scroll and alignment |
| `{ }` | Previous / next message |
| `/ ? n N` | Smart-case search |
| `Tab`, `za`, `Enter` | Fold/unfold tool output and reasoning |
| `v` / `V`, `y` / `yy` | Visual select and yank |
| `c` (or `Enter` in file view) | Queue inline review comment (`<review_comments>`) |
| `Q` | Comment queue (`e` edit, `dd` delete, `D` clear) |
| `F`, `:files` | Modified files via `git status` (`Enter` opens diff) |
| `Enter` / `gf` on path | File diff view (`Tab` full file, `Shift-Tab` diff base, `]`/`[` hunks) |
| `W`, `:ws` | Workspace pane (`Enter` open, `n` new, `f` fork, `p` park, `x` rm, `r` refresh) |
| `S`, `Ctrl-Space h/l` | Toggle/focus session rail (`zh` toggle stale subagents, `y` copy id) |
| `i` / `a`, `Esc` | Enter / leave prompt insert mode (`Tab` path completion) |
| `Ctrl-Enter`, `:now` | Interrupt active turn and flush queued messages as one |
| `Shift-Tab` | Cycle reasoning effort (`off`, `low`, `high`, `max`) |
| `Ctrl-c` | Cancel active turn |
| `:new [local\|provider:id]`, `:model [id]` | New session, switch model |
| `:host user@box[:/dir]`, `:restart [all\|web]` | Attach remote hub over SSH, restart hub/web server |
| `:e path[:line]`, `:help` (`F1`) | Open file diff, keybinding reference |

- **Background jobs:** Shell commands exceeding `bash_timeout_secs` (or started with `run_in_background`) continue running as managed jobs (`job_output`, `job_kill`) and notify the session on completion.
- **Diagrams:** Fenced ```` ```d3 ```` blocks render inside origin-isolated, network-disabled sandboxed iframes (`<random>.localhost`) with pan/zoom and click-to-prompt `pick(label)`.
- **Remote hubs (`--host` / `:host`):** Relays the hub JSON-lines protocol over `ssh -T <dest> rdsh connect` without exposing any hub on the network.

## Architecture & Development

- `src/agent.rs`, `src/session.rs`, `src/trace.rs`: Agent loop, session assembly, append-only JSONL traces.
- `src/workspace/`: `Workspace` & `WorkspaceProvider` traits, `WorkspaceRegistry`, `LocalProvider`, multiplexed `AgentVmProvider`.
- `src/mcp/`, `src/tools/mcp.rs`: Generic stdio `McpTransport`, `McpClient`, `McpManager`, and `Tool` adapter.
- `src/tools/`: Built-in `fs`, `search`, `bash`, `jobs`, `web`, `ask`, `task`, `workspace`, and `mcp` tools.
- `src/hub/`: Multi-client Unix-socket session hub, protocol (`proto.rs`), diff/path completion, self-update drain.
- `src/webview.rs`, `web/src/`: Loopback HTTP/WebSocket server, `ts-rs` protocol codegen (`web/src/proto.ts`), TypeScript client bundled into `web/dist` via esbuild.

```sh
cargo test                                         # Rust unit + integration tests
UPDATE_PROTO_TS=1 cargo test proto_ts_is_up_to_date # regenerate web/src/proto.ts from Rust types
cd web && npm run check && npm test && npm run build
RDSH_WEB_DIR=web/dist cargo run -- ui              # serve web/dist from disk during frontend dev
```
