//! Shared HTTP client and policy-driven retry executor.
//!
//! All HTTP callers (`DeepSeek`, `OpenAi`, `ChatGpt`, `auth`, `SystemOne`, `Kagi`) share one
//! `reqwest::Client` so they reuse a single TLS root store and connection pool. Providers inject
//! their own [`RequestPolicy`] to control retry, quota-exhaustion abort, and auth-refresh behavior.

use std::{
    future::Future,
    sync::OnceLock,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::{StatusCode, header::HeaderMap};

/// Returns the process-wide shared HTTP client (single TLS root store and connection pool).
///
/// Callers with per-request deadlines should apply `.timeout(...)` on individual requests;
/// streaming callers leave the request timeout unset and enforce idle timeouts on the stream.
pub fn shared_client() -> Result<reqwest::Client> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .context("building HTTP client")?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

/// Outcome of classifying a non-2xx HTTP response or transport error.
#[derive(Debug)]
pub enum RetryDecision {
    /// Retry after `after` if provided (e.g., from `Retry-After`), else exponential backoff.
    Retry { after: Option<Duration> },
    /// Refresh credentials once and immediately retry the request without consuming a retry attempt.
    RefreshAndRetry,
    /// Do not retry; surface this error to the caller.
    Abort(anyhow::Error),
}

/// Per-provider policy injected into the retry executor.
pub trait RequestPolicy {
    /// Classifies a non-2xx HTTP response.
    fn classify_response(&self, status: StatusCode, headers: &HeaderMap, body: &str) -> RetryDecision;

    /// Classifies a transport-level failure; defaults to retrying connect and timeout errors.
    fn classify_transport(&self, err: &reqwest::Error) -> RetryDecision {
        if err.is_connect() || err.is_timeout() {
            RetryDecision::Retry { after: None }
        } else {
            RetryDecision::Abort(anyhow!("request failed: {err}"))
        }
    }

    /// Formats the final HTTP error when retries are exhausted (or refresh cannot be repeated).
    fn http_error(&self, status: StatusCode, body: &str) -> anyhow::Error {
        anyhow!("API error {status}: {}", body.trim())
    }
}

/// Parses a numeric `Retry-After` header (seconds) into a [`Duration`].
pub fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = raw.parse::<f64>()
        && secs.is_finite()
        && (0.0..=86_400.0).contains(&secs)
    {
        return Some(Duration::from_secs_f64(secs));
    }
    None
}

/// Exponential backoff (`500 * 2^attempt` ms) with light jitter (±12.5%).
pub fn backoff_delay(attempt: u32) -> Duration {
    let base_ms = 500u64.saturating_mul(1u64 << attempt.min(10));
    let span = base_ms / 4;
    let mut bytes = [0u8; 2];
    let _ = getrandom::fill(&mut bytes);
    let r = u16::from_le_bytes(bytes) as u64;
    let offset = if span == 0 { 0 } else { r % (span + 1) };
    Duration::from_millis(base_ms - span / 2 + offset)
}

/// Sends a request built by `build_request`, retrying according to `policy` up to `max_retries`.
pub async fn execute<P, F, Fut>(
    policy: &P,
    max_retries: u32,
    build_request: F,
) -> Result<reqwest::Response>
where
    P: RequestPolicy,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::RequestBuilder>>,
{
    execute_with_refresh(policy, max_retries, build_request, || async {
        bail!("credential refresh is not supported for this request")
    })
    .await
}

/// Sends a request built by `build_request`, retrying according to `policy` and invoking
/// `on_refresh` at most once when the policy returns [`RetryDecision::RefreshAndRetry`].
pub async fn execute_with_refresh<P, F, Fut, R, RFut>(
    policy: &P,
    max_retries: u32,
    build_request: F,
    on_refresh: R,
) -> Result<reqwest::Response>
where
    P: RequestPolicy,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::RequestBuilder>>,
    R: FnMut() -> RFut,
    RFut: Future<Output = Result<()>>,
{
    execute_with_sleep(policy, max_retries, build_request, on_refresh, tokio::time::sleep).await
}

async fn execute_with_sleep<P, F, Fut, R, RFut, S, SFut>(
    policy: &P,
    max_retries: u32,
    mut build_request: F,
    mut on_refresh: R,
    mut sleep: S,
) -> Result<reqwest::Response>
where
    P: RequestPolicy,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<reqwest::RequestBuilder>>,
    R: FnMut() -> RFut,
    RFut: Future<Output = Result<()>>,
    S: FnMut(Duration) -> SFut,
    SFut: Future<Output = ()>,
{
    let mut attempt = 0u32;
    let mut refreshed = false;
    loop {
        let rb = build_request().await?;
        let decision = match rb.send().await {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp) => {
                let status = resp.status();
                let headers = resp.headers().clone();
                let body = resp.text().await.unwrap_or_default();
                match policy.classify_response(status, &headers, &body) {
                    RetryDecision::Retry { after } => {
                        if attempt >= max_retries {
                            return Err(policy.http_error(status, &body));
                        }
                        RetryDecision::Retry { after }
                    }
                    RetryDecision::RefreshAndRetry => {
                        if refreshed {
                            return Err(policy.http_error(status, &body));
                        }
                        RetryDecision::RefreshAndRetry
                    }
                    RetryDecision::Abort(err) => return Err(err),
                }
            }
            Err(err) => match policy.classify_transport(&err) {
                RetryDecision::Retry { after } => {
                    if attempt >= max_retries {
                        return Err(anyhow!(err).context("request failed"));
                    }
                    RetryDecision::Retry { after }
                }
                RetryDecision::RefreshAndRetry => {
                    if refreshed {
                        return Err(anyhow!(err).context("request failed"));
                    }
                    RetryDecision::RefreshAndRetry
                }
                RetryDecision::Abort(e) => return Err(e),
            },
        };
        match decision {
            RetryDecision::RefreshAndRetry => {
                refreshed = true;
                on_refresh().await?;
            }
            RetryDecision::Retry { after } => {
                let delay = after.unwrap_or_else(|| backoff_delay(attempt));
                attempt += 1;
                sleep(delay).await;
            }
            RetryDecision::Abort(err) => return Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use reqwest::header::HeaderValue;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    use super::*;

    async fn serve_raw(replies: Vec<String>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for reply in replies {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        url
    }

    fn http_resp(status: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\n{extra_headers}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    struct TestPolicy;

    impl RequestPolicy for TestPolicy {
        fn classify_response(&self, status: StatusCode, headers: &HeaderMap, body: &str) -> RetryDecision {
            if status == StatusCode::UNAUTHORIZED {
                return RetryDecision::RefreshAndRetry;
            }
            if status == StatusCode::TOO_MANY_REQUESTS && body.contains("usage_limit") {
                return RetryDecision::Abort(self.http_error(status, body));
            }
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                return RetryDecision::Retry { after: retry_after(headers) };
            }
            RetryDecision::Abort(self.http_error(status, body))
        }
    }

    #[test]
    fn retry_after_parses_numeric_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(retry_after(&h), None);

        h.insert("retry-after", HeaderValue::from_static("3"));
        assert_eq!(retry_after(&h), Some(Duration::from_secs(3)));

        h.insert("retry-after", HeaderValue::from_static(" 0 "));
        assert_eq!(retry_after(&h), Some(Duration::from_secs(0)));

        h.insert("retry-after", HeaderValue::from_static("1.5"));
        assert_eq!(retry_after(&h), Some(Duration::from_millis(1500)));

        h.insert("retry-after", HeaderValue::from_static("Wed, 21 Oct 2026 07:28:00 GMT"));
        assert_eq!(retry_after(&h), None);

        h.insert("retry-after", HeaderValue::from_static("-2"));
        assert_eq!(retry_after(&h), None);
    }

    #[test]
    fn backoff_delay_scales_exponentially_within_jitter_bounds() {
        for attempt in 0..5 {
            let base = 500u64 * (1u64 << attempt);
            let lo = Duration::from_millis(base - base / 8);
            let hi = Duration::from_millis(base + base / 8);
            for _ in 0..16 {
                let d = backoff_delay(attempt);
                assert!(d >= lo && d <= hi, "attempt {attempt}: {d:?} not in [{lo:?}, {hi:?}]");
            }
        }
        // High attempt numbers do not overflow.
        assert!(backoff_delay(100) <= Duration::from_millis(500 * 1024 + 500 * 128));
    }

    #[tokio::test]
    async fn retry_executor_honors_retry_after_and_succeeds() {
        let url = serve_raw(vec![
            http_resp("429 Too Many Requests", "retry-after: 7\r\n", "slow down"),
            http_resp("503 Service Unavailable", "", "busy"),
            http_resp("200 OK", "", "ok"),
        ])
        .await;
        let client = shared_client().unwrap();
        let sleeps = Arc::new(Mutex::new(Vec::new()));
        let sleeps_cb = sleeps.clone();

        let resp = execute_with_sleep(
            &TestPolicy,
            3,
            || {
                let req = client.get(&url);
                async move { Ok(req) }
            },
            || async { Ok(()) },
            move |d| {
                sleeps_cb.lock().unwrap().push(d);
                async {}
            },
        )
        .await
        .unwrap();

        assert_eq!(resp.text().await.unwrap(), "ok");
        let recorded = sleeps.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert_eq!(recorded[0], Duration::from_secs(7));
        // Second retry had no Retry-After: attempt 1 backoff is around 1000ms (±12.5%).
        assert!(recorded[1] >= Duration::from_millis(875) && recorded[1] <= Duration::from_millis(1125));
    }

    #[tokio::test]
    async fn retry_executor_aborts_without_sleeping() {
        let url = serve_raw(vec![http_resp("429 Too Many Requests", "retry-after: 1\r\n", "usage_limit reached")]).await;
        let client = shared_client().unwrap();
        let sleep_count = Arc::new(AtomicUsize::new(0));
        let sleep_count_cb = sleep_count.clone();

        let err = execute_with_sleep(
            &TestPolicy,
            3,
            || {
                let req = client.get(&url);
                async move { Ok(req) }
            },
            || async { Ok(()) },
            move |_| {
                sleep_count_cb.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        )
        .await
        .unwrap_err();

        assert!(err.to_string().contains("usage_limit"), "{err}");
        assert_eq!(sleep_count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn retry_executor_refreshes_at_most_once() {
        // First case: 401 -> refresh -> 200 succeeds without sleeping.
        let url = serve_raw(vec![
            http_resp("401 Unauthorized", "", "expired"),
            http_resp("200 OK", "", "fresh"),
        ])
        .await;
        let client = shared_client().unwrap();
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refreshes_cb = refreshes.clone();
        let sleeps = Arc::new(AtomicUsize::new(0));
        let sleeps_cb = sleeps.clone();

        let resp = execute_with_sleep(
            &TestPolicy,
            2,
            || {
                let req = client.get(&url);
                async move { Ok(req) }
            },
            move || {
                refreshes_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            move |_| {
                sleeps_cb.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        )
        .await
        .unwrap();
        assert_eq!(resp.text().await.unwrap(), "fresh");
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
        assert_eq!(sleeps.load(Ordering::SeqCst), 0);

        // Second case: repeated 401s refresh once and then abort instead of looping.
        let url = serve_raw(vec![
            http_resp("401 Unauthorized", "", "expired"),
            http_resp("401 Unauthorized", "", "still bad"),
        ])
        .await;
        let refreshes = Arc::new(AtomicUsize::new(0));
        let refreshes_cb = refreshes.clone();
        let err = execute_with_sleep(
            &TestPolicy,
            2,
            || {
                let req = client.get(&url);
                async move { Ok(req) }
            },
            move || {
                refreshes_cb.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
            |_| async {},
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("still bad"), "{err}");
        assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    }
}
