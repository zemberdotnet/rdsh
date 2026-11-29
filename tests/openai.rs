//! The OpenAI and DeepSeek providers, policies, and model routing against a local HTTP stand-in.

use std::sync::LazyLock;

use rdsh::{
    auth::{self, OpenAiAuth},
    chatgpt::Token,
    config::Config,
    llm::{Delta, Effort, Message, Provider, Request},
    providers,
};
use serde_json::Value;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Mutex as AsyncMutex, mpsc},
};

/// Serializes tests that temporarily point `XDG_CONFIG_HOME` at a tempdir.
static ENV_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));

struct Seen {
    head: String,
    body: Value,
}

struct Reply {
    status: &'static str,
    headers: &'static str,
    body: String,
}

impl Reply {
    fn sse(body: String) -> Self {
        Self { status: "200 OK", headers: "content-type: text/event-stream\r\n", body }
    }

    fn error(status: &'static str, headers: &'static str, body: impl Into<String>) -> Self {
        Self { status, headers, body: body.into() }
    }
}

/// Serves one canned reply per connection and reports each request.
async fn serve_replies(replies: Vec<Reply>) -> (String, mpsc::UnboundedReceiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for reply in replies {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let (head, body) = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if body.len() >= len {
                        break (head.to_owned(), body.to_owned());
                    }
                }
            };
            tx.send(Seen { head, body: serde_json::from_str(&body).unwrap() }).unwrap();
            let resp = format!(
                "HTTP/1.1 {}\r\n{}content-length: {}\r\nconnection: close\r\n\r\n{}",
                reply.status,
                reply.headers,
                reply.body.len(),
                reply.body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        }
    });
    (url, rx)
}

/// Serves one canned `(content-type, body)` per connection and reports each request.
async fn serve(replies: Vec<(&'static str, String)>) -> (String, mpsc::UnboundedReceiver<Seen>) {
    let mapped = replies
        .into_iter()
        .map(|(kind, body)| {
            assert_eq!(kind, "text/event-stream");
            Reply::sse(body)
        })
        .collect();
    serve_replies(mapped).await
}

fn responses_stream(text: &str) -> String {
    format!(
        "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{text}\"}}\n\n\
         data: {{\"type\":\"response.completed\",\"response\":{{\"usage\":{{\"input_tokens\":5,\"output_tokens\":1}}}}}}\n\n"
    )
}

async fn ask_provider(provider: &dyn Provider, model: Option<&str>) -> anyhow::Result<(String, Vec<Delta>)> {
    let messages = [Message::System { content: "be brief".into() }, Message::user("hi")];
    let req = Request { messages: &messages, tools: &[], effort: Effort::Low, model, cache_key: Some("sess-1") };
    let deltas = std::sync::Mutex::new(Vec::new());
    let sink = |d: Delta| deltas.lock().unwrap().push(d);
    let c = provider.complete(req, &sink).await?;
    let Message::Assistant { content, .. } = c.message else { panic!() };
    Ok((content, deltas.into_inner().unwrap()))
}

async fn ask(cfg: &Config, model: Option<&str>) -> (String, Vec<Delta>) {
    let provider = providers::build(cfg).unwrap();
    ask_provider(provider.as_ref(), model).await.unwrap()
}

#[tokio::test]
async fn an_api_key_calls_the_responses_api() {
    let (url, mut seen) = serve(vec![("text/event-stream", responses_stream("hello"))]).await;
    let cfg = Config {
        model: "gpt-6.2-sol".into(),
        openai_base_url: format!("{url}/v1"),
        openai: Some(OpenAiAuth::ApiKey { key: "sk-test".into() }),
        openai_from_env: true,
        ..Config::default()
    };
    let (text, deltas) = ask(&cfg, None).await;
    assert_eq!((text.as_str(), deltas), ("hello", vec![Delta::Text("hello".into())]));
    let s = seen.recv().await.unwrap();
    assert!(s.head.starts_with("POST /v1/responses "), "{}", s.head);
    assert!(s.head.to_lowercase().contains("authorization: bearer sk-test"));
    assert!(!s.head.to_lowercase().contains("chatgpt-account-id"));
    assert_eq!(s.body["model"], "gpt-6.2-sol");
    assert_eq!(s.body["instructions"], "be brief");
    assert_eq!(s.body["input"][0]["content"][0]["text"], "hi");
    assert_eq!(s.body["reasoning"]["effort"], "low");
    assert_eq!(s.body["prompt_cache_key"], "sess-1");
}

#[tokio::test]
async fn a_chatgpt_login_calls_codex_with_its_account() {
    let (url, mut seen) = serve(vec![("text/event-stream", responses_stream("sub"))]).await;
    let token = Token { access: "acc".into(), refresh: "ref".into(), expires_ms: u64::MAX, account_id: "acct-7".into() };
    let cfg = Config {
        model: "gpt-6.2-sol".into(),
        chatgpt_base_url: format!("{url}/backend-api"),
        openai: Some(OpenAiAuth::Chatgpt(token)),
        openai_from_env: true,
        ..Config::default()
    };
    assert_eq!(ask(&cfg, None).await.0, "sub");
    let s = seen.recv().await.unwrap();
    let head = s.head.to_lowercase();
    assert!(head.starts_with("post /backend-api/codex/responses "), "{head}");
    for h in ["authorization: bearer acc", "chatgpt-account-id: acct-7", "originator: rdsh", "session-id: sess-1", "openai-beta: responses=experimental"] {
        assert!(head.contains(h), "missing {h}:\n{head}");
    }
    assert_eq!(s.body["store"], false);
}

#[tokio::test]
async fn each_turn_goes_to_the_provider_of_its_model() {
    let chat = "data: {\"choices\":[{\"delta\":{\"content\":\"ds\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (url, mut seen) = serve(vec![("text/event-stream", chat.into()), ("text/event-stream", responses_stream("oa"))]).await;
    let cfg = Config {
        base_url: url.clone(),
        api_key: Some("ds-key".into()),
        openai_base_url: format!("{url}/v1"),
        openai: Some(OpenAiAuth::ApiKey { key: "sk".into() }),
        openai_from_env: true,
        ..Config::default()
    };
    // The default (DeepSeek), then a turn switched to an OpenAI model.
    assert_eq!(ask(&cfg, None).await.0, "ds");
    assert!(seen.recv().await.unwrap().head.starts_with("POST /chat/completions "));
    assert_eq!(ask(&cfg, Some("gpt-6-sol")).await.0, "oa");
    let s = seen.recv().await.unwrap();
    assert!(s.head.starts_with("POST /v1/responses "));
    assert_eq!(s.body["model"], "gpt-6-sol");
}

#[tokio::test]
async fn deepseek_retries_429_and_5xx_honoring_retry_after() {
    // Also exercises a trailing SSE line without a final newline.
    let chat = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}";
    let (url, mut seen) = serve_replies(vec![
        Reply::error("429 Too Many Requests", "retry-after: 0\r\n", "rate limited"),
        Reply::error("503 Service Unavailable", "retry-after: 0\r\n", "overloaded"),
        Reply::sse(chat.into()),
    ])
    .await;
    let cfg = Config {
        base_url: url,
        api_key: Some("ds-key".into()),
        api_key_from_env: true,
        max_retries: 3,
        ..Config::default()
    };
    assert_eq!(ask(&cfg, None).await.0, "recovered");
    // Exactly 3 attempts were made (initial + 2 retries).
    for _ in 0..3 {
        assert!(seen.recv().await.is_some());
    }
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn openai_usage_limit_aborts_without_retrying() {
    let (url, mut seen) = serve_replies(vec![
        Reply::error("429 Too Many Requests", "retry-after: 0\r\n", r#"{"error":{"code":"usage_limit_reached"}}"#),
    ])
    .await;
    let cfg = Config {
        model: "gpt-6.2-sol".into(),
        openai_base_url: format!("{url}/v1"),
        openai: Some(OpenAiAuth::ApiKey { key: "sk".into() }),
        openai_from_env: true,
        max_retries: 3,
        ..Config::default()
    };
    let provider = providers::build(&cfg).unwrap();
    let err = ask_provider(provider.as_ref(), None).await.unwrap_err();
    assert!(err.to_string().contains("usage_limit_reached"), "{err}");
    assert!(seen.recv().await.is_some());
    assert!(seen.try_recv().is_err(), "usage_limit 429 must not retry");
}

#[tokio::test]
async fn openai_chatgpt_401_refreshes_once_and_retries() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: serialized under ENV_LOCK; no other test in this binary reads XDG_CONFIG_HOME without it.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };

    let fresh = Token {
        access: "fresh-token".into(),
        refresh: "ref-2".into(),
        expires_ms: u64::MAX,
        account_id: "acct-7".into(),
    };
    auth::save(&auth::Credentials {
        openai: Some(OpenAiAuth::Chatgpt(fresh)),
        ..Default::default()
    })
    .unwrap();

    let (url, mut seen) = serve_replies(vec![
        Reply::error("401 Unauthorized", "", "token expired"),
        Reply::sse(responses_stream("after-refresh")),
    ])
    .await;

    let stale_in_mem = Token {
        access: "old-token".into(),
        refresh: "ref-1".into(),
        expires_ms: u64::MAX,
        account_id: "acct-7".into(),
    };
    let cfg = Config {
        model: "gpt-6.2-sol".into(),
        chatgpt_base_url: format!("{url}/backend-api"),
        openai: Some(OpenAiAuth::Chatgpt(stale_in_mem)),
        openai_from_env: false,
        max_retries: 2,
        ..Config::default()
    };
    let provider = providers::build(&cfg).unwrap();
    let result = ask_provider(provider.as_ref(), None).await;

    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };

    assert_eq!(result.unwrap().0, "after-refresh");
    let first = seen.recv().await.unwrap();
    let second = seen.recv().await.unwrap();
    assert!(first.head.to_lowercase().contains("authorization: bearer old-token"));
    assert!(second.head.to_lowercase().contains("authorization: bearer fresh-token"));
    assert!(seen.try_recv().is_err());
}

#[tokio::test]
async fn deepseek_lazily_reloads_credentials_from_disk() {
    let _guard = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: serialized under ENV_LOCK.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };

    let chat = "data: {\"choices\":[{\"delta\":{\"content\":\"lazy-ds\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let (url, mut seen) = serve(vec![("text/event-stream", chat.into())]).await;

    // Hub starts with OpenAI login only; no DeepSeek key yet.
    let cfg = Config {
        model: "gpt-6.2-sol".into(),
        base_url: url.clone(),
        api_key: None,
        api_key_from_env: false,
        openai_base_url: format!("{url}/v1"),
        openai: Some(OpenAiAuth::ApiKey { key: "sk-oa".into() }),
        openai_from_env: true,
        ..Config::default()
    };
    let provider = providers::build(&cfg).unwrap();

    // Before login, switching to a DeepSeek model reports missing key.
    let err = ask_provider(provider.as_ref(), Some("deepseek-flash")).await.unwrap_err();
    assert!(err.to_string().contains("no API key"), "{err}");

    // User runs `rdsh login deepseek` while the hub is still running.
    auth::save(&auth::Credentials {
        deepseek_api_key: Some("ds-late-login".into()),
        ..Default::default()
    })
    .unwrap();

    // Next DeepSeek turn reloads the key without restarting or rebuilding Router.
    let result = ask_provider(provider.as_ref(), Some("deepseek-flash")).await;
    unsafe { std::env::remove_var("XDG_CONFIG_HOME") };

    assert_eq!(result.unwrap().0, "lazy-ds");
    let req = seen.recv().await.unwrap();
    assert!(req.head.starts_with("POST /chat/completions "));
    assert!(req.head.to_lowercase().contains("authorization: bearer ds-late-login"));
}
