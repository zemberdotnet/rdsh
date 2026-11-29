//! `rdsh web`: serves the browser client and relays its WebSocket to the hubs.
//!
//! The page talks to this process, not to a hub. It is a client: each browser
//! connection gets one hub connection per host (the local socket, `ssh host rdsh connect` for
//! remote ones), and every message on the WebSocket is tagged with the host's index. Hubs keep
//! never listening on the network.
//!
//! Access control. The server binds 127.0.0.1 only. The URL it prints carries a random token;
//! the first visit trades it for an HttpOnly, SameSite=Strict cookie. Every request must name
//! this server in `Host` (against DNS rebinding), and the WebSocket must come from this origin
//! with the cookie, so other sites open in the same browser cannot drive the hubs.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use axum::{
    Router,
    extract::{
        Query, Request as HttpRequest, State,
        ws::{Message as WsMessage, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::{
    net::TcpListener,
    sync::{
        broadcast,
        mpsc::{self, Receiver, UnboundedSender},
    },
};
use tokio_util::sync::CancellationToken;

use crate::{
    config::HostConfig,
    hub::{Notice, Request},
    llm::{BoxFuture, Effort},
    self_update::{self, ExecutableStamp},
};

/// A hub the page can reach.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct HostSpec {
    pub name: String,
    /// The hub on this machine; its sessions' files are local.
    pub local: bool,
    /// Directory for new sessions; also limits the rail to sessions from it.
    pub dir: Option<String>,
    /// SSH destination of a remote host.
    #[serde(skip)]
    pub ssh: Option<String>,
}

impl HostSpec {
    pub fn remote(h: &HostConfig) -> Self {
        Self { name: h.name.clone(), local: false, dir: h.dir.clone(), ssh: Some(h.ssh.clone()) }
    }
}

pub type HubLink = (UnboundedSender<Request>, Receiver<Notice>);

/// Opens a connection to a host's hub (starting it if needed).
pub type Connector = Arc<dyn Fn(HostSpec) -> BoxFuture<'static, Result<HubLink>> + Send + Sync>;

/// What the page needs besides the hubs.
#[derive(Clone)]
pub struct Settings {
    /// Default directory for new local sessions; the local rail lists sessions from it.
    pub cwd: String,
    pub effort: Effort,
    pub models: Vec<String>,
    pub hosts: Vec<HostSpec>,
    /// Serve the page from this directory instead of the copy built into the binary (for
    /// working on the client: `RDSH_WEB_DIR=web/dist`).
    pub assets_dir: Option<PathBuf>,
}

/// Why [`serve_managed`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeExit {
    /// Listener stopped normally.
    Stopped,
    /// Restart requested (by `:restart` or a changed binary on disk); caller should `exec_self`.
    RestartWeb,
}

#[derive(Clone, Debug)]
enum ControlEvent {
    ReloadAssets(String),
    Restarting { scope: String },
    RestartLocalHub,
    RestartAllHubs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestartHubs {
    None,
    Local,
    All,
}

struct Shared {
    settings: Settings,
    connector: Connector,
    token: String,
    port: u16,
    asset_hash: Mutex<String>,
    events: broadcast::Sender<ControlEvent>,
    shutdown: CancellationToken,
    restarting: AtomicBool,
    exit: Mutex<ServeExit>,
}

impl Shared {
    fn current_asset_hash(&self) -> String {
        self.asset_hash.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_asset_hash(&self, hash: String) {
        *self.asset_hash.lock().unwrap_or_else(|e| e.into_inner()) = hash;
    }

    fn exit_reason(&self) -> ServeExit {
        *self.exit.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn trigger_web_restart(&self, scope: &str, hubs: RestartHubs) {
        if self.restarting.swap(true, Ordering::SeqCst) {
            return;
        }
        *self.exit.lock().unwrap_or_else(|e| e.into_inner()) = ServeExit::RestartWeb;
        match hubs {
            RestartHubs::None => {}
            RestartHubs::Local => {
                let _ = self.events.send(ControlEvent::RestartLocalHub);
            }
            RestartHubs::All => {
                let _ = self.events.send(ControlEvent::RestartAllHubs);
            }
        }
        let _ = self.events.send(ControlEvent::Restarting { scope: scope.to_owned() });
        let shutdown = self.shutdown.clone();
        // Give active WebSocket writers and hub sockets a brief window to flush before closing.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            shutdown.cancel();
        });
    }
}

/// Scope of an `In::Restart` request from the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "snake_case")]
enum RestartScope {
    Local,
    Web,
    All,
    Host(usize),
}

/// Page → this server.
#[derive(Debug, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "ClientMsg"))]
#[serde(tag = "type", rename_all = "snake_case")]
enum In {
    Request { host: usize, request: Request },
    /// `:host DEST[:DIR]` typed in the page.
    AddHost { spec: String },
    /// `:restart [all|web]` typed in the page.
    Restart { scope: RestartScope },
}

/// This server → page.
#[derive(Serialize)]
#[cfg_attr(test, derive(ts_rs::TS), ts(rename = "ServerMsg"))]
#[serde(tag = "type", rename_all = "snake_case")]
enum Out<'a> {
    Welcome {
        version: &'a str,
        #[cfg_attr(test, ts(optional = nullable))]
        build_id: &'a str,
        #[cfg_attr(test, ts(optional = nullable))]
        asset_hash: &'a str,
        cwd: &'a str,
        effort: Effort,
        models: &'a [String],
        hosts: &'a [HostSpec],
    },
    HostAdded { host: &'a HostSpec },
    Notice { host: usize, notice: &'a Notice },
    Disconnected { host: usize, reason: Option<String> },
    ReloadAssets { asset_hash: String },
    Restarting { scope: String },
    Error { message: String },
}

fn encode(o: &Out) -> String {
    serde_json::to_string(o).unwrap_or_default()
}

/// The token from `dir/web.token`, created once so tabs survive a restart of `rdsh web`.
pub fn load_token(dir: &Path) -> Result<String> {
    let path = dir.join("web.token");
    if let Ok(t) = std::fs::read_to_string(&path)
        && t.trim().len() >= 32
    {
        return Ok(t.trim().to_owned());
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("generating web token: {e}"))?;
    let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(&path, &token).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(token)
}

/// Binds 127.0.0.1:`port`, or any free port when `port` is taken and `fallback` allows it.
pub async fn bind(port: u16, fallback: bool) -> Result<TcpListener> {
    match TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await {
        Ok(l) => Ok(l),
        Err(_) if fallback => Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?),
        Err(e) => Err(e).with_context(|| format!("listening on 127.0.0.1:{port}")),
    }
}

/// The URL that logs a browser in.
pub fn login_url(listener: &TcpListener, token: &str) -> Result<String> {
    let port = listener.local_addr()?.port();
    Ok(format!("http://127.0.0.1:{port}/?t={token}"))
}

/// Serves until the listener fails or a restart is triggered.
pub async fn serve(listener: TcpListener, settings: Settings, connector: Connector, token: String) -> Result<()> {
    let _ = serve_managed(listener, settings, connector, token, false).await?;
    Ok(())
}

/// Serves the browser UI and WebSocket relay, optionally watching the current executable for
/// rebuilds (every 2s) and `settings.assets_dir` for live asset reloads (every 500ms).
pub async fn serve_managed(
    listener: TcpListener,
    settings: Settings,
    connector: Connector,
    token: String,
    watch_exe: bool,
) -> Result<ServeExit> {
    let stamp = if watch_exe { ExecutableStamp::current_exe().ok() } else { None };
    serve_with_watchers(
        listener,
        settings,
        connector,
        token,
        stamp,
        Duration::from_millis(500),
        Duration::from_secs(2),
    )
    .await
}

async fn serve_with_watchers(
    listener: TcpListener,
    settings: Settings,
    connector: Connector,
    token: String,
    stamp: Option<ExecutableStamp>,
    asset_poll: Duration,
    exe_poll: Duration,
) -> Result<ServeExit> {
    let port = listener.local_addr()?.port();
    let initial_hash = match &settings.assets_dir {
        Some(dir) => self_update::asset_hash_dir(dir),
        None => self_update::ASSET_HASH.to_owned(),
    };
    let (events, _) = broadcast::channel(32);
    let shared = Arc::new(Shared {
        settings,
        connector,
        token,
        port,
        asset_hash: Mutex::new(initial_hash),
        events,
        shutdown: CancellationToken::new(),
        restarting: AtomicBool::new(false),
        exit: Mutex::new(ServeExit::Stopped),
    });

    let mut watchers = Vec::new();
    if let Some(dir) = shared.settings.assets_dir.clone() {
        let s = shared.clone();
        watchers.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(asset_poll);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = s.shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        let d = dir.clone();
                        let Ok(next) = tokio::task::spawn_blocking(move || self_update::asset_hash_dir(&d)).await else {
                            continue;
                        };
                        if next != s.current_asset_hash() {
                            s.set_asset_hash(next.clone());
                            let _ = s.events.send(ControlEvent::ReloadAssets(next));
                        }
                    }
                }
            }
        }));
    }
    if let Some(stamp) = stamp {
        let s = shared.clone();
        watchers.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(exe_poll);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tokio::select! {
                    _ = s.shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        if stamp.has_changed() {
                            s.trigger_web_restart("local", RestartHubs::Local);
                            break;
                        }
                    }
                }
            }
        }));
    }

    let app = Router::new()
        .route("/", get(index))
        .route("/app.js", get(|s: State<Arc<Shared>>| asset(s, "app.js")))
        .route("/app.css", get(|s: State<Arc<Shared>>| asset(s, "app.css")))
        .route("/frame", get(frame))
        .route("/frame.js", get(|s: State<Arc<Shared>>| asset(s, "frame.js")))
        .route("/d3.js", get(|s: State<Arc<Shared>>| asset(s, "d3.js")))
        .route("/fonts/{name}", get(font))
        .route("/ws", get(ws))
        .layer(middleware::from_fn_with_state(shared.clone(), guard))
        .with_state(shared.clone());

    let shutdown = shared.shutdown.clone();
    let res = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async move {
            shutdown.cancelled().await;
        })
        .await;
    for w in watchers {
        w.abort();
    }
    res?;
    Ok(shared.exit_reason())
}

fn allowed_hosts(port: u16) -> [String; 2] {
    [format!("127.0.0.1:{port}"), format!("localhost:{port}")]
}

/// Refuses requests that do not name this server (DNS rebinding). Diagram frames come from
/// their own `<label>.localhost` names (each its own site, so its own process); those names
/// reach only the frame's files. Browsers resolve every `*.localhost` to this machine themselves.
async fn guard(State(s): State<Arc<Shared>>, req: HttpRequest, next: Next) -> Response {
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let path = req.uri().path();
    let frame_file = matches!(path, "/frame" | "/frame.js" | "/d3.js") || path.starts_with("/fonts/");
    if !allowed_hosts(s.port).iter().any(|a| a == host) && !(frame_file && is_frame_host(host, s.port)) {
        return (StatusCode::FORBIDDEN, "wrong Host").into_response();
    }
    next.run(req).await
}

/// `<label>.localhost:<port>`, the label of letters, digits and dashes.
fn is_frame_host(host: &str, port: u16) -> bool {
    host.strip_suffix(&format!(".localhost:{port}"))
        .is_some_and(|l| !l.is_empty() && l.len() <= 63 && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
}

fn cookie_name(port: u16) -> String {
    // Cookies are per host, not per port: two servers on different ports must not clobber.
    format!("rdsh_{port}")
}

/// Compares in time independent of where the strings differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn has_cookie(s: &Shared, headers: &HeaderMap) -> bool {
    let name = cookie_name(s.port);
    headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).any(|kv| {
        kv.trim().split_once('=').is_some_and(|(k, v)| k == name && same(v, &s.token))
    })
}

#[derive(Deserialize)]
struct Login {
    t: Option<String>,
}

async fn index(State(s): State<Arc<Shared>>, Query(q): Query<Login>, headers: HeaderMap) -> Response {
    if let Some(t) = q.t {
        if !same(&t, &s.token) {
            return (StatusCode::FORBIDDEN, "stale link: open the URL `rdsh web` printed").into_response();
        }
        // Trade the token in the URL for a cookie, and drop it from the address bar and history.
        let cookie = format!("{}={}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000", cookie_name(s.port), s.token);
        let mut r = Redirect::to("/").into_response();
        if let Ok(v) = HeaderValue::from_str(&cookie) {
            r.headers_mut().insert(header::SET_COOKIE, v);
        }
        return r;
    }
    if !has_cookie(&s, &headers) {
        return (StatusCode::FORBIDDEN, "not logged in: open the URL `rdsh web` printed").into_response();
    }
    let port = s.port;
    with_csp(asset(State(s), "index.html").await, &page_csp(port))
}

async fn asset(State(s): State<Arc<Shared>>, name: &'static str) -> Response {
    let body: Vec<u8> = match &s.settings.assets_dir {
        Some(dir) => match tokio::fs::read(dir.join(name)).await {
            Ok(b) => b,
            Err(e) => return (StatusCode::NOT_FOUND, format!("{name}: {e}")).into_response(),
        },
        None => match name {
            "index.html" => include_bytes!("../web/dist/index.html").to_vec(),
            "app.js" => include_bytes!("../web/dist/app.js").to_vec(),
            "app.css" => include_bytes!("../web/dist/app.css").to_vec(),
            "frame.html" => include_bytes!("../web/dist/frame.html").to_vec(),
            "frame.js" => include_bytes!("../web/dist/frame.js").to_vec(),
            "d3.js" => include_bytes!("../web/dist/d3.js").to_vec(),
            _ => return StatusCode::NOT_FOUND.into_response(),
        },
    };
    let kind = match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        _ => "application/octet-stream",
    };
    ([(header::CONTENT_TYPE, kind), (header::CACHE_CONTROL, "no-cache"), (header::X_CONTENT_TYPE_OPTIONS, "nosniff")], body).into_response()
}

async fn ws(State(s): State<Arc<Shared>>, headers: HeaderMap, up: WebSocketUpgrade) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|h| h.to_str().ok()).unwrap_or("");
    let origin_ok = allowed_hosts(s.port).iter().any(|h| origin == format!("http://{h}"));
    if !origin_ok || !has_cookie(&s, &headers) {
        return (StatusCode::FORBIDDEN, "not allowed").into_response();
    }
    up.on_upgrade(move |socket| relay(socket, s))
}

/// Hub connections of one page, by host index; `None` until connected or after it ended.
type Links = Arc<Mutex<Vec<Option<UnboundedSender<Request>>>>>;

fn lock_links(links: &Links) -> MutexGuard<'_, Vec<Option<UnboundedSender<Request>>>> {
    links.lock().unwrap_or_else(|e| e.into_inner())
}

fn restart_matching_hubs(links: &Links, hosts: &[HostSpec], local_only: bool) {
    let senders: Vec<UnboundedSender<Request>> = lock_links(links)
        .iter()
        .enumerate()
        .filter_map(|(i, tx)| {
            let h = hosts.get(i)?;
            if !local_only || h.local { tx.clone() } else { None }
        })
        .collect();
    for tx in senders {
        let _ = tx.send(Request::Restart);
    }
}

/// One page: hub notices out, requests in, until the page goes away.
async fn relay(socket: WebSocket, s: Arc<Shared>) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer = tokio::spawn(async move {
        while let Some(text) = out_rx.recv().await {
            if sink.send(WsMessage::Text(text.into())).await.is_err() {
                break;
            }
        }
    });
    let mut events_rx = s.events.subscribe();
    let mut hosts = s.settings.hosts.clone();
    let links: Links = Arc::new(Mutex::new(vec![None; hosts.len()]));
    let asset_hash = s.current_asset_hash();
    let _ = out_tx.send(encode(&Out::Welcome {
        version: env!("CARGO_PKG_VERSION"),
        build_id: self_update::BUILD_ID,
        asset_hash: &asset_hash,
        cwd: &s.settings.cwd,
        effort: s.settings.effort,
        models: &s.settings.models,
        hosts: &hosts,
    }));
    let mut tasks = Vec::new();
    for (i, h) in hosts.iter().enumerate() {
        tasks.push(tokio::spawn(link_host(i, h.clone(), s.connector.clone(), links.clone(), out_tx.clone())));
    }
    loop {
        tokio::select! {
            _ = s.shutdown.cancelled() => break,
            ev = events_rx.recv() => match ev {
                Ok(ControlEvent::ReloadAssets(asset_hash)) => {
                    let _ = out_tx.send(encode(&Out::ReloadAssets { asset_hash }));
                }
                Ok(ControlEvent::Restarting { scope }) => {
                    let _ = out_tx.send(encode(&Out::Restarting { scope }));
                }
                Ok(ControlEvent::RestartLocalHub) => {
                    restart_matching_hubs(&links, &hosts, true);
                }
                Ok(ControlEvent::RestartAllHubs) => {
                    restart_matching_hubs(&links, &hosts, false);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
            msg = stream.next() => match msg {
                Some(Ok(WsMessage::Text(text))) => match serde_json::from_str::<In>(&text) {
                    Ok(In::Request { host, request }) => {
                        let tx = lock_links(&links).get(host).cloned().flatten();
                        let sent = tx.is_some_and(|tx| tx.send(request).is_ok());
                        if !sent {
                            let name = hosts.get(host).map_or("that host", |h| h.name.as_str());
                            let _ = out_tx.send(encode(&Out::Error { message: format!("not connected to {name}") }));
                        }
                    }
                    Ok(In::AddHost { spec }) => match HostConfig::parse(&spec) {
                        Ok(h) if hosts.iter().any(|x| x.name == h.name) => {
                            let _ = out_tx.send(encode(&Out::Error { message: format!("host {} is already in the rail", h.name) }));
                        }
                        Ok(h) => {
                            let spec = HostSpec::remote(&h);
                            let i = hosts.len();
                            hosts.push(spec.clone());
                            lock_links(&links).push(None);
                            let _ = out_tx.send(encode(&Out::HostAdded { host: &spec }));
                            tasks.push(tokio::spawn(link_host(i, spec, s.connector.clone(), links.clone(), out_tx.clone())));
                        }
                        Err(e) => {
                            let _ = out_tx.send(encode(&Out::Error { message: format!(":host — {e:#}") }));
                        }
                    },
                    Ok(In::Restart { scope }) => match scope {
                        RestartScope::Host(host) => {
                            let tx = lock_links(&links).get(host).cloned().flatten();
                            let sent = tx.is_some_and(|tx| tx.send(Request::Restart).is_ok());
                            if !sent {
                                let name = hosts.get(host).map_or("that host", |h| h.name.as_str());
                                let _ = out_tx.send(encode(&Out::Error { message: format!("not connected to {name}") }));
                            }
                        }
                        RestartScope::Local => {
                            restart_matching_hubs(&links, &hosts, true);
                            s.trigger_web_restart("local", RestartHubs::Local);
                        }
                        RestartScope::Web => {
                            s.trigger_web_restart("web", RestartHubs::None);
                        }
                        RestartScope::All => {
                            restart_matching_hubs(&links, &hosts, false);
                            s.trigger_web_restart("all", RestartHubs::All);
                        }
                    },
                    Err(e) => {
                        let _ = out_tx.send(encode(&Out::Error { message: format!("unreadable message from the page: {e}") }));
                    }
                },
                Some(Ok(_)) => continue,
                Some(Err(_)) | None => break,
            },
        }
    }
    // The page is gone (or server shutting down): dropping senders closes hub connections.
    lock_links(&links).clear();
    for t in tasks {
        t.abort();
    }
    writer.abort();
}

/// Connects host `i` and forwards its notices until the connection ends.
/// Delays between reconnect attempts after a hub connection ends (a `:restart`, a crash,
/// or an initial failure when a host is temporarily unreachable).
const RECONNECT_DELAYS_MS: [u64; 4] = [200, 500, 1000, 2000];
const RECONNECT_ATTEMPTS: usize = 32;

fn handle_hub_notice(
    i: usize,
    n: &Notice,
    tx: &UnboundedSender<Request>,
    restart_asked: &mut bool,
    out: &UnboundedSender<String>,
) -> bool {
    // A hub with a strictly older semver than this binary is asked to drain and restart.
    // Never compare `build_id` across hosts: per-host binary watching prevents cross-machine loops.
    if let Notice::Hello { version, .. } = n
        && !*restart_asked
        && crate::util::compare_versions(version, env!("CARGO_PKG_VERSION")).is_lt()
    {
        *restart_asked = true;
        let _ = tx.send(Request::Restart);
    }
    out.send(encode(&Out::Notice { host: i, notice: n })).is_ok()
}

async fn reconnect_host(
    i: usize,
    spec: &HostSpec,
    connector: &Connector,
    out: &UnboundedSender<String>,
) -> Option<(UnboundedSender<Request>, Receiver<Notice>, Notice)> {
    let mut last = String::new();
    for attempt in 0..RECONNECT_ATTEMPTS {
        tokio::time::sleep(Duration::from_millis(RECONNECT_DELAYS_MS[attempt.min(RECONNECT_DELAYS_MS.len() - 1)])).await;
        if out.is_closed() {
            return None;
        }
        match connector(spec.clone()).await {
            // A command that starts but never reaches a hub closes without a notice.
            Ok((t, mut n)) => match tokio::time::timeout(Duration::from_secs(15), n.recv()).await {
                Ok(Some(first)) => return Some((t, n, first)),
                Ok(None) => last = "the hub closed the connection".into(),
                Err(_) => last = "no answer from the hub".into(),
            },
            Err(e) => last = format!("{e:#}"),
        }
    }
    let _ = out.send(encode(&Out::Disconnected { host: i, reason: Some(format!("could not reconnect: {last}")) }));
    None
}

async fn link_host(i: usize, spec: HostSpec, connector: Connector, links: Links, out: UnboundedSender<String>) {
    let mut restart_asked = false;
    let mut first_notice: Option<Notice> = None;

    let (mut tx, mut notices) = match connector(spec.clone()).await {
        Ok(link) => link,
        Err(e) => {
            if out.send(encode(&Out::Disconnected { host: i, reason: Some(format!("{e:#}")) })).is_err() {
                return;
            }
            match reconnect_host(i, &spec, &connector, &out).await {
                Some((t, n, first)) => {
                    first_notice = Some(first);
                    (t, n)
                }
                None => return,
            }
        }
    };

    loop {
        let _ = tx.send(Request::List);
        if let Some(slot) = lock_links(&links).get_mut(i) {
            *slot = Some(tx.clone());
        }
        if let Some(first) = first_notice.take()
            && !handle_hub_notice(i, &first, &tx, &mut restart_asked, &out)
        {
            return;
        }
        while let Some(n) = notices.recv().await {
            if !handle_hub_notice(i, &n, &tx, &mut restart_asked, &out) {
                return;
            }
        }
        if let Some(slot) = lock_links(&links).get_mut(i) {
            *slot = None;
        }
        if out.send(encode(&Out::Disconnected { host: i, reason: None })).is_err() {
            return;
        }
        // Reconnect; the browser reopens its sessions when the new hub says hello.
        let Some((t, n, first)) = reconnect_host(i, &spec, &connector, &out).await else {
            return;
        };
        first_notice = Some(first);
        (tx, notices) = (t, n);
    }
}

/// The page: its own scripts and styles, the fonts, its WebSocket, and diagram frames.
fn page_csp(port: u16) -> String {
    let [a, b] = allowed_hosts(port);
    format!(
        "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; \
         img-src 'self' data:; connect-src ws://{a} ws://{b}; frame-src http://*.localhost:{port}/frame; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    )
}

fn with_csp(mut r: Response, csp: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(csp) {
        r.headers_mut().insert(header::CONTENT_SECURITY_POLICY, v);
    }
    r
}

/// A diagram frame. The page loads each from its own `<label>.localhost` name, so each is its
/// own site, so the browser runs it in its own process and a runaway script freezes neither the
/// page nor the other diagrams. Its CSP allows D3 and the bootstrap
/// script from this server, `eval` for the diagram itself, and no network at all; only the
/// page may embed it.
async fn frame(State(s): State<Arc<Shared>>, headers: HeaderMap) -> Response {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let [a, b] = allowed_hosts(s.port);
    let csp = format!(
        "default-src 'none'; script-src http://{host}/d3.js http://{host}/frame.js 'unsafe-eval'; style-src 'unsafe-inline'; \
         font-src http://{host}/fonts/; img-src data: blob:; base-uri 'none'; form-action 'none'; frame-ancestors http://{a} http://{b}"
    );
    with_csp(asset(State(s), "frame.html").await, &csp)
}

/// DejaVu Sans Mono (license in `web/dist/fonts/LICENSE`), for the page and the diagram frames.
/// Frames have an opaque origin, so fonts are fetched cross-origin and need CORS.
async fn font(State(s): State<Arc<Shared>>, axum::extract::Path(name): axum::extract::Path<String>) -> Response {
    let embedded: Option<&'static [u8]> = match name.as_str() {
        "DejaVuSansMono.woff2" => Some(include_bytes!("../web/dist/fonts/DejaVuSansMono.woff2")),
        "DejaVuSansMono-Bold.woff2" => Some(include_bytes!("../web/dist/fonts/DejaVuSansMono-Bold.woff2")),
        "DejaVuSansMono-Oblique.woff2" => Some(include_bytes!("../web/dist/fonts/DejaVuSansMono-Oblique.woff2")),
        "DejaVuSansMono-BoldOblique.woff2" => Some(include_bytes!("../web/dist/fonts/DejaVuSansMono-BoldOblique.woff2")),
        "LICENSE" => Some(include_bytes!("../web/dist/fonts/LICENSE")),
        _ => None,
    };
    let Some(embedded) = embedded else { return StatusCode::NOT_FOUND.into_response() };
    let body = match &s.settings.assets_dir {
        Some(dir) => match tokio::fs::read(dir.join("fonts").join(&name)).await {
            Ok(b) => b,
            Err(e) => return (StatusCode::NOT_FOUND, format!("{name}: {e}")).into_response(),
        },
        None => embedded.to_vec(),
    };
    let kind = if name.ends_with(".woff2") { "font/woff2" } else { "text/plain; charset=utf-8" };
    (
        [
            (header::CONTENT_TYPE, kind),
            (header::CACHE_CONTROL, "max-age=86400"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::{
        client::IntoClientRequest,
        http::HeaderValue as TungsteniteHeader,
        protocol::Message as Ws,
    };

    use super::*;

    type WsClient = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
    type RecordedRequests = Arc<Mutex<Vec<(String, Request)>>>;

    async fn connect_ws(port: u16, token: &str) -> WsClient {
        let mut req = format!("ws://127.0.0.1:{port}/ws").into_client_request().unwrap();
        req.headers_mut()
            .insert("Origin", TungsteniteHeader::from_str(&format!("http://127.0.0.1:{port}")).unwrap());
        req.headers_mut()
            .insert("Cookie", TungsteniteHeader::from_str(&format!("rdsh_{port}={token}")).unwrap());
        tokio_tungstenite::connect_async(req).await.unwrap().0
    }

    async fn next_json(w: &mut WsClient) -> Value {
        loop {
            let msg = tokio::time::timeout(Duration::from_secs(5), w.next())
                .await
                .expect("ws message in time")
                .expect("ws open")
                .unwrap();
            if let Ws::Text(t) = msg {
                return serde_json::from_str(&t).unwrap();
            }
        }
    }

    fn fake_hub_connector(version: &'static str, build_id: Option<&'static str>) -> (Connector, RecordedRequests) {
        let received: RecordedRequests = Arc::new(Mutex::new(Vec::new()));
        let rec = received.clone();
        let connector: Connector = Arc::new(move |spec: HostSpec| {
            let rec = rec.clone();
            Box::pin(async move {
                let (req_tx, mut req_rx) = mpsc::unbounded_channel::<Request>();
                let (ntx, nrx) = mpsc::channel::<Notice>(32);
                let _ = ntx.try_send(Notice::Hello {
                    version: version.to_owned(),
                    build_id: build_id.map(str::to_owned),
                });
                let host_name = spec.name.clone();
                tokio::spawn(async move {
                    while let Some(r) = req_rx.recv().await {
                        let is_restart = matches!(r, Request::Restart);
                        rec.lock().unwrap_or_else(|e| e.into_inner()).push((host_name.clone(), r));
                        if is_restart {
                            let _ = ntx.send(Notice::Restarting).await;
                        }
                    }
                });
                Ok((req_tx, nrx))
            })
        });
        (connector, received)
    }

    #[tokio::test]
    async fn welcome_includes_build_id_and_asset_hash_and_reload_assets_fires_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let assets = dir.path().join("dist");
        std::fs::create_dir_all(&assets).unwrap();
        for name in ["index.html", "app.js", "app.css", "frame.html", "frame.js"] {
            std::fs::write(assets.join(name), format!("v1-{name}")).unwrap();
        }
        let expected_hash = self_update::asset_hash_dir(&assets);
        let (connector, _) = fake_hub_connector(env!("CARGO_PKG_VERSION"), Some(self_update::BUILD_ID));
        let settings = Settings {
            cwd: dir.path().display().to_string(),
            effort: Effort::Low,
            models: vec!["m".into()],
            hosts: vec![HostSpec { name: "local".into(), local: true, dir: None, ssh: None }],
            assets_dir: Some(assets.clone()),
        };
        let token = load_token(dir.path()).unwrap();
        let listener = bind(0, false).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_with_watchers(
            listener,
            settings,
            connector,
            token.clone(),
            None,
            Duration::from_millis(50),
            Duration::from_secs(60),
        ));

        let mut w = connect_ws(port, &token).await;
        let welcome = next_json(&mut w).await;
        assert_eq!(welcome["type"], "welcome");
        assert_eq!(welcome["build_id"], self_update::BUILD_ID);
        assert_eq!(welcome["asset_hash"], expected_hash);

        // Modify an asset file on disk; server must broadcast `reload_assets` with the new hash.
        std::fs::write(assets.join("app.js"), "console.log('v2');").unwrap();
        let new_hash = self_update::asset_hash_dir(&assets);
        assert_ne!(new_hash, expected_hash);

        let reload = loop {
            let v = next_json(&mut w).await;
            if v["type"] == "reload_assets" {
                break v;
            }
        };
        assert_eq!(reload["asset_hash"], new_hash);

        server.abort();
    }

    #[tokio::test]
    async fn link_host_retries_after_initial_failure_and_checks_version_without_build_id_loops() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let restarts = Arc::new(AtomicUsize::new(0));
        let (attempts_c, restarts_c) = (attempts.clone(), restarts.clone());
        let connector: Connector = Arc::new(move |_spec: HostSpec| {
            let attempts = attempts_c.clone();
            let restarts = restarts_c.clone();
            Box::pin(async move {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    anyhow::bail!("temporary ssh outage");
                }
                let (req_tx, mut req_rx) = mpsc::unbounded_channel::<Request>();
                let (ntx, nrx) = mpsc::channel::<Notice>(16);
                // First successful connect reports an older semver (triggers 1 restart).
                // Subsequent connect reports same semver with a DIFFERENT build_id (must NOT restart).
                let (ver, bid) = if n == 1 {
                    ("0.1.0", "0.1.0-old-1")
                } else {
                    (env!("CARGO_PKG_VERSION"), "0.2.0-other-machine-99999")
                };
                let _ = ntx.try_send(Notice::Hello {
                    version: ver.to_owned(),
                    build_id: Some(bid.to_owned()),
                });
                tokio::spawn(async move {
                    while let Some(r) = req_rx.recv().await {
                        if matches!(r, Request::Restart) {
                            restarts.fetch_add(1, Ordering::SeqCst);
                            // Simulate old hub exiting so link_host reconnects.
                            break;
                        }
                    }
                });
                Ok((req_tx, nrx))
            })
        });

        let links: Links = Arc::new(Mutex::new(vec![None]));
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let spec = HostSpec { name: "box".into(), local: false, dir: None, ssh: Some("box".into()) };
        let task = tokio::spawn(link_host(0, spec, connector, links, out_tx));

        // 1. Initial failure sends Disconnected with reason, then retries.
        let first: Value = serde_json::from_str(&tokio::time::timeout(Duration::from_secs(2), out_rx.recv()).await.unwrap().unwrap()).unwrap();
        assert_eq!(first["type"], "disconnected");
        assert!(first["reason"].as_str().unwrap().contains("temporary ssh outage"));

        // 2. Retry succeeds, receives Hello 0.1.0 -> sends Request::Restart -> disconnects -> reconnects to 0.2.0 (different build_id).
        let mut hellos = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while hellos.len() < 2 {
            let line = tokio::time::timeout_at(deadline, out_rx.recv()).await.unwrap().unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["type"] == "notice" && v["notice"]["type"] == "hello" {
                hellos.push(v["notice"]["version"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(hellos, ["0.1.0", env!("CARGO_PKG_VERSION")]);

        // Wait briefly to confirm different build_id on same version does NOT trigger a second restart.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(restarts.load(Ordering::SeqCst), 1, "only older semver triggered restart; differing build_id must never loop");
        assert_eq!(attempts.load(Ordering::SeqCst), 3);

        task.abort();
    }

    #[tokio::test]
    async fn restart_scopes_forward_to_expected_hubs_and_return_restart_web() {
        for (scope, expect_local, expect_remote) in [
            ("web", false, false),
            ("local", true, false),
            ("all", true, true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (connector, received) = fake_hub_connector(env!("CARGO_PKG_VERSION"), Some(self_update::BUILD_ID));
            let settings = Settings {
                cwd: dir.path().display().to_string(),
                effort: Effort::Low,
                models: vec!["m".into()],
                hosts: vec![
                    HostSpec { name: "local".into(), local: true, dir: None, ssh: None },
                    HostSpec { name: "box".into(), local: false, dir: None, ssh: Some("box".into()) },
                ],
                assets_dir: None,
            };
            let token = load_token(dir.path()).unwrap();
            let listener = bind(0, false).await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(serve_managed(listener, settings, connector, token.clone(), false));

            let mut w = connect_ws(port, &token).await;
            let _welcome = next_json(&mut w).await;
            // Wait until both hosts say hello so both links are populated.
            let mut hellos = 0;
            while hellos < 2 {
                let v = next_json(&mut w).await;
                if v["type"] == "notice" && v["notice"]["type"] == "hello" {
                    hellos += 1;
                }
            }

            w.send(Ws::Text(json!({"type": "restart", "scope": scope}).to_string().into())).await.unwrap();
            let restarting = loop {
                let v = next_json(&mut w).await;
                if v["type"] == "restarting" {
                    break v;
                }
            };
            assert_eq!(restarting["scope"], scope);

            let exit = tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap().unwrap();
            assert_eq!(exit, ServeExit::RestartWeb, "scope {scope}");

            let reqs = received.lock().unwrap_or_else(|e| e.into_inner());
            let local_restarted = reqs.iter().any(|(h, r)| h == "local" && matches!(r, Request::Restart));
            let remote_restarted = reqs.iter().any(|(h, r)| h == "box" && matches!(r, Request::Restart));
            assert_eq!(local_restarted, expect_local, "scope {scope} local hub");
            assert_eq!(remote_restarted, expect_remote, "scope {scope} remote hub");
        }
    }

    #[tokio::test]
    async fn executable_stamp_change_restarts_web_and_local_hub() {
        let dir = tempfile::tempdir().unwrap();
        let fake_exe = dir.path().join("rdsh");
        std::fs::write(&fake_exe, b"exe-v1").unwrap();
        let stamp = ExecutableStamp::capture(&fake_exe).unwrap();

        let (connector, received) = fake_hub_connector(env!("CARGO_PKG_VERSION"), Some(self_update::BUILD_ID));
        let settings = Settings {
            cwd: dir.path().display().to_string(),
            effort: Effort::Low,
            models: vec!["m".into()],
            hosts: vec![
                HostSpec { name: "local".into(), local: true, dir: None, ssh: None },
                HostSpec { name: "box".into(), local: false, dir: None, ssh: Some("box".into()) },
            ],
            assets_dir: None,
        };
        let token = load_token(dir.path()).unwrap();
        let listener = bind(0, false).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(serve_with_watchers(
            listener,
            settings,
            connector,
            token.clone(),
            Some(stamp),
            Duration::from_secs(60),
            Duration::from_millis(50),
        ));

        let mut w = connect_ws(port, &token).await;
        let _welcome = next_json(&mut w).await;
        let mut hellos = 0;
        while hellos < 2 {
            let v = next_json(&mut w).await;
            if v["type"] == "notice" && v["notice"]["type"] == "hello" {
                hellos += 1;
            }
        }

        // Replace binary on disk.
        let staged = dir.path().join("rdsh.new");
        std::fs::write(&staged, b"exe-v2").unwrap();
        std::fs::rename(&staged, &fake_exe).unwrap();

        let restarting = loop {
            let v = next_json(&mut w).await;
            if v["type"] == "restarting" {
                break v;
            }
        };
        assert_eq!(restarting["scope"], "local");

        let exit = tokio::time::timeout(Duration::from_secs(2), server).await.unwrap().unwrap().unwrap();
        assert_eq!(exit, ServeExit::RestartWeb);

        let reqs = received.lock().unwrap_or_else(|e| e.into_inner());
        assert!(reqs.iter().any(|(h, r)| h == "local" && matches!(r, Request::Restart)));
        assert!(!reqs.iter().any(|(h, r)| h == "box" && matches!(r, Request::Restart)), "binary watch never restarts remote hubs");
    }

    #[test]
    fn proto_ts_is_up_to_date() {
        use ts_rs::{Config, TS};

        let cfg = Config::default().with_large_int("number");
        let export = |d: String| if d.starts_with("export ") { d } else { format!("export {d}") };

        let sections = [
            "// AUTO-GENERATED by cargo test proto_ts_is_up_to_date — do not edit by hand\n\
             // Regenerate with: UPDATE_PROTO_TS=1 cargo test proto_ts_is_up_to_date".to_owned(),
            export(crate::llm::Effort::decl(&cfg)),
            "export const EFFORTS: Effort[] = [\"off\", \"low\", \"high\", \"max\"];".to_owned(),
            "export interface SystemTime { secs_since_epoch: number; nanos_since_epoch: number; }\n\
             export const millis = (t: SystemTime) => t.secs_since_epoch * 1000 + Math.floor(t.nanos_since_epoch / 1e6);".to_owned(),
            export(crate::trace::SessionInfo::decl(&cfg)),
            export(crate::llm::ToolCall::decl(&cfg)),
            export(crate::llm::Message::decl(&cfg)),
            export(crate::llm::Usage::decl(&cfg)),
            export(crate::length::Routing::decl(&cfg)),
            export(crate::tools::ToolOutput::decl(&cfg)),
            export(crate::agent::AgentEvent::decl(&cfg)),
            export(crate::hub::proto::QueuedTurn::decl(&cfg)),
            export(crate::hub::proto::Snapshot::decl(&cfg)),
            export(crate::hub::proto::Notice::decl(&cfg)),
            export(crate::hub::proto::Request::decl(&cfg)),
            export(HostSpec::decl(&cfg)),
            export(Out::<'static>::decl(&cfg)),
            export(RestartScope::decl(&cfg)),
            export(In::decl(&cfg)),
            export(crate::tools::ask::Ask::decl(&cfg)),
            export(crate::tools::ask::Form::decl(&cfg)),
            export(crate::tools::ask::Choice::decl(&cfg)),
            export(crate::tools::ask::Kind::decl(&cfg)),
            export(crate::tools::ask::Field::decl(&cfg)),
            "export type Value = string | number | boolean | string[];".to_owned(),
            export(crate::tools::ask::Answer::decl(&cfg)),
            export(crate::diff::Base::decl(&cfg)),
            export(crate::diff::Kind::decl(&cfg)),
            export(crate::diff::Status::decl(&cfg)),
            export(crate::diff::DiffLine::decl(&cfg)),
            export(crate::diff::FileDiff::decl(&cfg)),
        ];
        let generated = format!("{}\n", sections.join("\n\n"));
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("web/src/proto.ts");
        if std::env::var_os("UPDATE_PROTO_TS").is_some() {
            std::fs::write(&path, &generated).unwrap();
            return;
        }
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(
            existing, generated,
            "web/src/proto.ts is out of sync with Rust protocol types; run `UPDATE_PROTO_TS=1 cargo test proto_ts_is_up_to_date`"
        );
    }
}
