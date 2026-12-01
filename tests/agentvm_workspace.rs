//! Integration tests for `AgentVmWorkspace`, turn-end trace checkpoints, and spot-preemption failover.

use std::{
    collections::VecDeque,
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Result;
use rdsh::{
    agent::{Agent, AgentEvent, AgentOptions},
    llm::{BoxFuture, Completion, Delta, Message, Provider, Request, ToolCall},
    tools,
    trace::{self, Trace},
    workspace::{
        Workspace, WorkspaceCheckpoint,
        agentvm::{AgentVmConfig, AgentVmWorkspace},
    },
};
use tokio_util::sync::CancellationToken;

struct ScriptedProvider(Mutex<VecDeque<Completion>>);

impl ScriptedProvider {
    fn new(replies: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self(Mutex::new(replies.into())))
    }
}

impl Provider for ScriptedProvider {
    fn model(&self) -> &str {
        "scripted"
    }

    fn complete<'a>(
        &'a self,
        _req: Request<'a>,
        _on_delta: &'a (dyn Fn(Delta) + Send + Sync),
    ) -> BoxFuture<'a, Result<Completion>> {
        let next = self.0.lock().unwrap().pop_front().expect("scripted provider ran out of replies");
        Box::pin(async move { Ok(next) })
    }
}

fn write_mock_worker(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let script_path = dir.join("mock-agentvm.sh");
    let log_path = dir.join("calls.log");
    let count_path = dir.join("spawn.count");

    let script = format!(
        r#"#!/bin/sh
set -eu
LOG="{log}"
COUNT_FILE="{count}"
N=0
if [ -f "$COUNT_FILE" ]; then
  N=$(cat "$COUNT_FILE")
fi
N=$((N + 1))
echo "$N" > "$COUNT_FILE"

while IFS= read -r line; do
  [ -z "$line" ] && continue
  echo "W$N:$line" >> "$LOG"
  ID=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"worker.ping"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"ok":true,"worker":"W%s"}}}}\n' "$ID" "$N"
      ;;
    *'"method":"branch.list"'*)
      if [ "$N" -eq 1 ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":[{{"name":"feat-1"}}]}}\n' "$ID"
      else
        printf '{{"jsonrpc":"2.0","id":%s,"result":[]}}\n' "$ID"
      fi
      ;;
    *'"method":"snapshot.pull"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"branch":"feat-1","snapshot_id":"pulled","duration_ms":5}}}}\n' "$ID"
      ;;
    *'"method":"branch.up"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"name":"feat-1","guest_vsock_ready":true}}}}\n' "$ID"
      ;;
    *'"method":"fs.write"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":"Created demo.rs (1 lines)","is_error":false}}}}\n' "$ID"
      ;;
    *'"method":"fs.edit"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":"Edited demo.rs:7 (1 replacement)","is_error":false}}}}\n' "$ID"
      ;;
    *'"method":"fs.read"'*)
      if [ "$N" -eq 1 ] && [ "${{SIMULATE_PREEMPT_READ:-0}}" = "1" ]; then
        printf '{{"jsonrpc":"2.0","method":"worker.preempting","params":{{"deadline_iso":"2026-11-30T00:00:00Z","action":"terminate","branches":["feat-1"]}}}}\n'
        printf '{{"jsonrpc":"2.0","method":"worker.snapshot_flushed","params":{{"branch":"feat-1","tier":"source","snapshot_id":"snap-preempt-42","duration_ms":120}}}}\n'
        exit 0
      fi
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":"     1\\tfrom-worker-W%s\\n","is_error":false}}}}\n' "$ID" "$N"
      ;;
    *'"method":"exec.run"'*)
      if [ "$N" -eq 2 ] && [ "${{SIMULATE_PREEMPT_EXEC:-0}}" = "1" ]; then
        exit 0
      fi
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stdout":"ran-on-W%s\\n","stderr":"","exit_code":0,"timed_out":false,"duration_ms":4}}}}\n' "$ID" "$N"
      ;;
    *'"method":"snapshot.push"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"snapshot":{{"id":"snap-turn-W%s","branch":"feat-1","tier":"source","created_at":"2026-11-30T00:00:00Z"}},"duration_ms":80}}}}\n' "$ID" "$N"
      ;;
    *)
      printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32601,"message":"unknown"}}}}\n' "$ID"
      ;;
  esac
done
"#,
        log = log_path.display(),
        count = count_path.display()
    );

    std::fs::write(&script_path, script).unwrap();
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();
    (script_path, log_path)
}

#[tokio::test]
async fn agent_turn_routes_tools_through_agentvm_and_records_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = write_mock_worker(dir.path());
    let trace_dir = dir.path().join("sessions");

    let provider = ScriptedProvider::new(vec![
        Completion {
            message: Message::Assistant {
                content: String::new(),
                reasoning: None,
                replay: Vec::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "c1".into(),
                        name: "write_file".into(),
                        arguments: r#"{"path":"demo.rs","content":"fn main() {}\n"}"#.into(),
                    },
                    ToolCall {
                        id: "c2".into(),
                        name: "edit_file".into(),
                        arguments: r#"{"path":"demo.rs","old_string":"{}","new_string":"{ println!(); }"}"#.into(),
                    },
                    ToolCall {
                        id: "c3".into(),
                        name: "bash".into(),
                        arguments: r#"{"command":"cargo check"}"#.into(),
                    },
                ],
            },
            usage: None,
            finish_reason: None,
        },
        Completion {
            message: Message::Assistant {
                content: "Done inside microVM.".into(),
                reasoning: None,
                replay: Vec::new(),
                tool_calls: Vec::new(),
            },
            usage: None,
            finish_reason: None,
        },
    ]);

    let cfg = AgentVmConfig {
        branch: "feat-1".into(),
        workers: vec!["local".into()],
        serve_command: vec![script.to_string_lossy().into_owned()],
        checkpoint_on_turn_end: true,
        preempt_grace_secs: 2,
        ..AgentVmConfig::default()
    };
    let ws: Arc<dyn Workspace> = Arc::new(AgentVmWorkspace::new(cfg, None));
    let trace = Trace::create(&trace_dir, "sess-vm-1", "scripted", Path::new("/workspace/work"), None).unwrap();
    let trace_path = trace.path.clone();

    let mut agent = Agent::new(AgentOptions {
        provider,
        tools: Arc::new(tools::builtin_with_workspace(ws.clone())),
        system_prompt: "test".into(),
        max_steps: 5,
        cwd: Path::new("/workspace/work").to_owned(),
        bash_timeout: Duration::from_secs(10),
        max_tool_output: 10_000,
        trace: Some(trace),
        length: None,
        titler: None,
    });
    agent.enable_workspace(ws);

    let edit_lines = Arc::new(Mutex::new(Vec::new()));
    let edit_lines_sink = edit_lines.clone();
    let outcome = agent
        .run_turn(
            "create demo.rs, edit it, and check".into(),
            Arc::new(move |ev| {
                if let AgentEvent::ToolEnd { output, .. } = ev
                    && let Some(line) = output.edit_line
                {
                    edit_lines_sink.lock().unwrap().push(line);
                }
            }),
            CancellationToken::new(),
        )
        .await;
    assert_eq!(outcome.text, "Done inside microVM.");
    assert!(outcome.error.is_none());
    assert_eq!(*edit_lines.lock().unwrap(), vec![7], "remote edit_file should preserve edit_line metadata");

    let loaded = trace::load(&trace_path).unwrap();
    assert_eq!(
        loaded.last_checkpoint,
        Some(WorkspaceCheckpoint {
            branch: "feat-1".into(),
            snapshot_id: "snap-turn-W1".into(),
            tier: "source".into(),
            worker: "local".into(),
        })
    );

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(calls.contains("\"method\":\"fs.write\""));
    assert!(calls.contains("\"method\":\"fs.edit\""));
    assert!(calls.contains("\"method\":\"exec.run\""));
    assert!(calls.contains("\"method\":\"snapshot.push\""));
}

#[tokio::test]
async fn spot_preemption_fails_over_and_hydrates_flushed_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let (script, log) = write_mock_worker(dir.path());

    let cfg = AgentVmConfig {
        branch: "feat-1".into(),
        workers: vec!["local".into(), "local".into()],
        serve_command: vec![
            "env".into(),
            "SIMULATE_PREEMPT_READ=1".into(),
            "SIMULATE_PREEMPT_EXEC=1".into(),
            script.to_string_lossy().into_owned(),
        ],
        seed: Some("rdsh-base".into()),
        preempt_grace_secs: 2,
        ..AgentVmConfig::default()
    };
    let ws = AgentVmWorkspace::new(cfg, None);

    // 1. Worker 1 emits preempting + snapshot_flushed(snap-preempt-42) and exits mid-read.
    //    AgentVmWorkspace should fail over to Worker 2, pull snap-preempt-42, and succeed transparently.
    let read_out = ws
        .read_file(Path::new("/workspace/work"), "demo.rs", None, None)
        .await
        .expect("idempotent read should succeed transparently on Worker 2");
    assert!(read_out.contains("from-worker-W2"), "got: {read_out}");

    let cp = ws.take_pending_checkpoint().expect("expected flushed checkpoint");
    assert_eq!(cp.snapshot_id, "snap-preempt-42");

    // 2. Worker 2 dies abruptly mid-exec.run (non-idempotent).
    //    AgentVmWorkspace should fail over to Worker 3, hydrate snap-preempt-42, and report recovery error.
    let exec_err = ws
        .remote_exec(Path::new("/workspace/work"), "cargo test", Some(Duration::from_secs(5)), CancellationToken::new())
        .await
        .expect_err("non-idempotent exec must report interruption instead of silently re-running");
    assert!(exec_err.contains("snap-preempt-42"), "got: {exec_err}");

    // 3. Subsequent exec on Worker 3 works cleanly.
    let exec_ok = ws
        .remote_exec(Path::new("/workspace/work"), "cargo test", Some(Duration::from_secs(5)), CancellationToken::new())
        .await
        .expect("exec on Worker 3 should succeed");
    assert_eq!(exec_ok.stdout.trim(), "ran-on-W3");

    let calls = std::fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("W2:") && calls.contains("\"method\":\"snapshot.pull\"") && calls.contains("snap-preempt-42"),
        "Worker 2 should have pulled snap-preempt-42:\n{calls}"
    );
    assert!(
        calls.contains("W3:") && calls.contains("\"method\":\"branch.up\""),
        "Worker 3 should have hydrated and booted branch:\n{calls}"
    );
}

#[tokio::test]
async fn worker_provider_cmd_and_transport_command_support_initial_discovery_and_failover() {
    let dir = tempfile::tempdir().unwrap();
    let (script, _log) = write_mock_worker(dir.path());
    let provider_log = dir.path().join("provider.log");
    let transport_log = dir.path().join("transport.log");

    let provider_script = dir.path().join("provider.sh");
    std::fs::write(
        &provider_script,
        format!(
            r#"#!/bin/sh
set -eu
echo "event=$RDSH_VM_EVENT branch=$RDSH_VM_BRANCH image=$RDSH_VM_IMAGE prev=${{RDSH_VM_PREV_WORKER:-none}}" >> "{plog}"
if [ "$RDSH_VM_EVENT" = "initial" ]; then
  echo "spot-ws-1"
else
  echo "spot-ws-2"
fi
"#,
            plog = provider_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&provider_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let transport_script = dir.path().join("transport.sh");
    std::fs::write(
        &transport_script,
        format!(
            r#"#!/bin/sh
set -eu
TARGET="$1"
shift
echo "target=$TARGET" >> "{tlog}"
exec "$@"
"#,
            tlog = transport_log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&transport_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = AgentVmConfig {
        branch: "feat-1".into(),
        workers: Vec::new(),
        worker_provider_cmd: Some(provider_script.to_string_lossy().into_owned()),
        transport_command: Some(vec![
            transport_script.to_string_lossy().into_owned(),
            "{worker}".into(),
        ]),
        serve_command: vec![
            "env".into(),
            "SIMULATE_PREEMPT_READ=1".into(),
            script.to_string_lossy().into_owned(),
        ],
        image: "rust".into(),
        preempt_grace_secs: 2,
        ..AgentVmConfig::default()
    };
    let ws = AgentVmWorkspace::new(cfg, None);

    let read_out = ws
        .read_file(Path::new("/workspace/work"), "demo.rs", None, None)
        .await
        .expect("initial discovery + failover via worker_provider_cmd should succeed");
    assert!(read_out.contains("from-worker-W2"), "got: {read_out}");

    let plog = std::fs::read_to_string(&provider_log).unwrap();
    assert!(
        plog.contains("event=initial branch=feat-1 image=rust prev=none"),
        "expected initial provider call, got:\n{plog}"
    );
    assert!(
        plog.contains("event=failover branch=feat-1 image=rust prev=spot-ws-1"),
        "expected failover provider call with prev worker, got:\n{plog}"
    );

    let tlog = std::fs::read_to_string(&transport_log).unwrap();
    assert!(tlog.contains("target=spot-ws-1"), "got:\n{tlog}");
    assert!(tlog.contains("target=spot-ws-2"), "got:\n{tlog}");
}
