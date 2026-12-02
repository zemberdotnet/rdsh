use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use rdsh::{
    config::{Config, McpMode, McpServerConfig},
    llm::{Effort, Message, ScriptedProvider, ToolCall},
    mcp::{
        McpManager,
        client::{McpClient, PROTOCOL_VERSION},
        transport::StdioTransport,
    },
    session::{self, Start},
    tools::{self, Registry, ToolCtx},
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

/// Tiny POSIX `/bin/sh` mock MCP stdio server (zero external dependencies).
/// Supports: `initialize`, `notifications/initialized`, paginated `tools/list`,
/// `tools/call` (`echo`, `fail.tool`, `slow`), and stderr logging.
const MOCK_SERVER_SH: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf 'mock-mcp: boot stderr line\n' >&2
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"mock-mcp","version":"0.1.0"}}}\n' "$id"
      ;;
    *'"method":"notifications/initialized"'*)
      printf 'mock-mcp: initialized\n' >&2
      ;;
    *'"method":"tools/list"'*)
      case "$line" in
        *'"cursor":"page2"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"fail.tool","description":"Always returns an MCP tool error","inputSchema":{"type":"object","properties":{}}},{"name":"slow","description":"Sleeps before replying","inputSchema":{"type":"object","properties":{}}}]}}\n' "$id"
          ;;
        *)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"Echoes a message back","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]}}],"nextCursor":"page2"}}\n' "$id"
          ;;
      esac
      ;;
    *'"method":"tools/call"'*)
      case "$line" in
        *'"name":"echo"'*)
          m="${line#*\"msg\":\"}"
          m="${m%%\"*}"
          prefix="${MOCK_PREFIX:-echo}"
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s:%s"}]}}\n' "$id" "$prefix" "$m"
          ;;
        *'"name":"fail.tool"'*)
          printf '{"jsonrpc":"2.0","id":%s,"result":{"isError":true,"content":[{"type":"text","text":"boom from server"}]}}\n' "$id"
          ;;
        *'"name":"slow"'*)
          sleep 5
          printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"late"}]}}\n' "$id"
          ;;
      esac
      ;;
  esac
done
"#;

fn mock_server_config(prefix: Option<&str>, mode: McpMode, timeout_secs: Option<u64>) -> McpServerConfig {
    let mut env = BTreeMap::new();
    if let Some(p) = prefix {
        env.insert("MOCK_PREFIX".into(), p.into());
    }
    McpServerConfig {
        command: "/bin/sh".into(),
        args: vec!["-c".into(), MOCK_SERVER_SH.into()],
        env,
        disabled: false,
        mode,
        timeout_secs,
    }
}

fn test_ctx(cancel: CancellationToken) -> ToolCtx {
    ToolCtx {
        cwd: PathBuf::from("."),
        cancel,
        sink: Arc::new(|_| {}),
        call_id: "call-1".into(),
        bash_timeout: Duration::from_secs(5),
        effort: Effort::Off,
        model: None,
    }
}

#[tokio::test]
async fn client_handshake_paginated_list_and_call() {
    let cfg = mock_server_config(Some("hi"), McpMode::Tools, None);
    let transport = StdioTransport::spawn(&cfg.command, &cfg.args, &cfg.env).unwrap();
    let client = McpClient::new(Box::new(transport));

    let info = client.initialize(Duration::from_secs(5)).await.unwrap();
    assert_eq!(info.name, "mock-mcp");
    assert_eq!(info.version.as_deref(), Some("0.1.0"));
    assert_eq!(info.protocol_version, PROTOCOL_VERSION);

    let tools = client.list_tools(Duration::from_secs(5)).await.unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["echo", "fail.tool", "slow"]);

    let out = client
        .call_tool("echo", json!({"msg": "world"}), Duration::from_secs(5), CancellationToken::new())
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(out.content, "hi:world");

    let err_out = client
        .call_tool("fail.tool", json!({}), Duration::from_secs(5), CancellationToken::new())
        .await
        .unwrap();
    assert!(err_out.is_error);
    assert_eq!(err_out.content, "boom from server");

    client.close().await;
}

#[tokio::test]
async fn registry_round_trip_is_error_and_search() {
    let mut configs = BTreeMap::new();
    configs.insert("mock.srv".into(), mock_server_config(None, McpMode::Tools, Some(5)));

    let manager = Arc::new(McpManager::connect_all(&configs).await);
    assert!(!manager.is_empty());
    assert!(manager.errors().is_empty());
    assert_eq!(manager.list_tools().len(), 3);

    let found = manager.search_tools("echoes message");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "echo");
    assert_eq!(manager.search_tools("   ").len(), 3);

    let mut reg = Registry::default();
    tools::mcp::register(&mut reg, manager.clone());

    let echo_tool = reg.get("mcp__mock_srv__echo").expect("sanitized echo tool");
    let out = echo_tool.run(json!({"msg": "ping"}), &test_ctx(CancellationToken::new())).await;
    assert!(!out.is_error);
    assert_eq!(out.content, "echo:ping");

    let fail_tool = reg.get("mcp__mock_srv__fail_tool").expect("sanitized fail.tool");
    let err_out = fail_tool.run(json!({}), &test_ctx(CancellationToken::new())).await;
    assert!(err_out.is_error);
    assert_eq!(err_out.content, "boom from server");

    manager.close_all().await;
}

#[tokio::test]
async fn call_timeout_and_cancellation() {
    let mut configs = BTreeMap::new();
    configs.insert("srv".into(), mock_server_config(None, McpMode::Tools, Some(5)));
    let manager = McpManager::connect_all(&configs).await;

    // Explicit short timeout
    let err = manager
        .call_tool("srv", "slow", json!({}), Some(Duration::from_millis(120)), CancellationToken::new())
        .await
        .expect_err("slow tool must time out");
    assert!(err.to_string().contains("timed out"), "unexpected error: {err}");

    // CancellationToken cancels an in-flight call promptly
    let cancel = CancellationToken::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        trigger.cancel();
    });
    let err = manager
        .call_tool("srv", "slow", json!({}), Some(Duration::from_secs(5)), cancel)
        .await
        .expect_err("slow tool must cancel");
    assert!(err.to_string().contains("cancelled"), "unexpected error: {err}");

    manager.close_all().await;
}

#[tokio::test]
async fn graceful_startup_with_failing_disabled_and_code_mode_servers() {
    let mut configs = BTreeMap::new();
    configs.insert("good".into(), mock_server_config(Some("ok"), McpMode::Code, Some(5)));
    configs.insert(
        "missing_bin".into(),
        McpServerConfig {
            command: "/nonexistent/rdsh-mcp-binary-that-does-not-exist".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            disabled: false,
            mode: McpMode::Tools,
            timeout_secs: Some(2),
        },
    );
    configs.insert(
        "early_exit".into(),
        McpServerConfig {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "echo 'fatal boot error' >&2; exit 1".into()],
            env: BTreeMap::new(),
            disabled: false,
            mode: McpMode::Tools,
            timeout_secs: Some(2),
        },
    );
    configs.insert(
        "disabled_srv".into(),
        McpServerConfig {
            command: "/nonexistent/should-never-run".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            disabled: true,
            mode: McpMode::Tools,
            timeout_secs: None,
        },
    );

    let manager = McpManager::connect_all(&configs).await;
    assert_eq!(manager.server_names().collect::<Vec<_>>(), vec!["good"]);
    assert_eq!(manager.server_mode("good"), Some(McpMode::Code));
    assert!(manager.errors().contains_key("missing_bin"));
    assert!(manager.errors().contains_key("early_exit"));
    assert!(manager.errors()["early_exit"].contains("fatal boot error"));
    assert!(!manager.errors().contains_key("disabled_srv"));

    let out = manager
        .call_tool("good", "echo", json!({"msg": "alive"}), None, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(out.content, "ok:alive");

    manager.close_all().await;
}

#[tokio::test]
async fn session_build_async_wires_mcp_tools_into_agent() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        sessions_dir: Some(dir.path().join("sessions")),
        length_routing: false,
        session_titles: false,
        ..Config::default()
    };
    cfg.mcp_servers.insert("demo".into(), mock_server_config(Some("agent"), McpMode::Tools, Some(5)));

    let provider = Arc::new(ScriptedProvider::new([
        Message::assistant(
            "",
            vec![ToolCall {
                id: "c1".into(),
                name: "mcp__demo__echo".into(),
                arguments: json!({"msg": "hello"}).to_string(),
            }],
        ),
        Message::assistant("got it", vec![]),
    ]));

    let workspaces = cfg.build_workspace_registry();
    let mut agent = session::build_async(
        &cfg,
        dir.path(),
        provider.clone(),
        workspaces,
        Start::New { workspace: None },
        None,
    )
    .await
    .unwrap();
    let out = agent.run_turn("ping".into(), Arc::new(|_| {}), CancellationToken::new()).await;
    assert_eq!(out.text, "got it");
    assert!(out.error.is_none());

    let reqs = provider.requests();
    assert_eq!(reqs.len(), 2);
    let Message::Tool { name, content, .. } = reqs[1].last().unwrap() else {
        panic!("expected tool message");
    };
    assert_eq!(name, "mcp__demo__echo");
    assert_eq!(content, "agent:hello");
}

#[test]
fn session_build_sync_works_on_multi_thread_runtime_and_without_runtime() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config {
        sessions_dir: Some(dir.path().join("sessions")),
        length_routing: false,
        session_titles: false,
        ..Config::default()
    };
    cfg.mcp_servers.insert("demo".into(), mock_server_config(Some("sync"), McpMode::Tools, Some(5)));

    // Without an active Tokio runtime, sync session::build does not panic.
    let provider_no_rt = Arc::new(ScriptedProvider::new([Message::assistant("hi", vec![])]));
    assert!(session::build(
        &cfg,
        dir.path(),
        provider_no_rt,
        cfg.build_workspace_registry(),
        Start::New { workspace: None },
        None,
    )
    .is_ok());

    // On a multi-threaded Tokio runtime (as in main.rs and hub), sync session::build connects MCP.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    rt.block_on(async {
        let provider = Arc::new(ScriptedProvider::new([
            Message::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "mcp__demo__echo".into(),
                    arguments: json!({"msg": "mt"}).to_string(),
                }],
            ),
            Message::assistant("done", vec![]),
        ]));
        let mut agent = session::build(
            &cfg,
            dir.path(),
            provider.clone(),
            cfg.build_workspace_registry(),
            Start::New { workspace: None },
            None,
        )
        .unwrap();
        let out = agent.run_turn("go".into(), Arc::new(|_| {}), CancellationToken::new()).await;
        assert_eq!(out.text, "done");
        let reqs = provider.requests();
        let Message::Tool { content, .. } = reqs[1].last().unwrap() else {
            panic!("expected tool message");
        };
        assert_eq!(content, "sync:mt");

        // Also works inside a spawned worker task (matching Hub::handle Request::New).
        let cfg_clone = cfg.clone();
        let cwd = dir.path().to_path_buf();
        tokio::spawn(async move {
            let p = Arc::new(ScriptedProvider::new([
                Message::assistant(
                    "",
                    vec![ToolCall {
                        id: "c2".into(),
                        name: "mcp__demo__echo".into(),
                        arguments: json!({"msg": "worker"}).to_string(),
                    }],
                ),
                Message::assistant("ok", vec![]),
            ]));
            let mut a = session::build(
                &cfg_clone,
                &cwd,
                p.clone(),
                cfg_clone.build_workspace_registry(),
                Start::New { workspace: None },
                None,
            )
            .unwrap();
            let o = a.run_turn("go".into(), Arc::new(|_| {}), CancellationToken::new()).await;
            assert_eq!(o.text, "ok");
            let worker_reqs = p.requests();
            let Message::Tool { content, .. } = worker_reqs[1].last().unwrap() else {
                panic!("expected tool message");
            };
            assert_eq!(content, "sync:worker");
        })
        .await
        .unwrap();
    });
}
