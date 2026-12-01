//! The hub protocol over byte streams: newline-delimited JSON, one [`Request`] or [`Notice`]
//! per line.
//!
//! - [`serve`] listens on a Unix socket and attaches every connection to a [`Hub`].
//! - [`connect_socket`] and [`connect_command`] give a client the same channel pair that
//!   [`Hub::connect`] gives in-process clients. A command's stdin/stdout carry the protocol, so
//!   `ssh host rdsh connect` reaches a hub on another machine.
//! - [`bridge`] is `rdsh connect`: it relays its stdin/stdout to the local hub's socket.
//!
//! The socket's directory is private to the user (0700); that is the access control for local
//! clients. Remote access goes through SSH, so the hub never listens on the network.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::mpsc::{self, Receiver, UnboundedSender},
};

use super::{Hub, NOTICE_CHANNEL_CAPACITY, Notice, Request};
use crate::self_update::{ExecutableStamp, clean_exe_path};

/// Where the local hub listens: `$XDG_RUNTIME_DIR/rdsh/hub.sock`, or `/tmp/rdsh-<uid>/hub.sock`.
pub fn default_socket() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("rdsh")).unwrap_or_else(|| {
        #[cfg(unix)]
        let uid = unsafe { libc::getuid() };
        #[cfg(not(unix))]
        let uid = 0;
        std::env::temp_dir().join(format!("rdsh-{uid}"))
    });
    base.join("hub.sock")
}

/// Serves `hub` on `socket` until `idle` passes with no clients and no running turns
/// (`None` serves forever), or until a restart is requested.
///
/// Fails when another hub already answers on `socket`; a stale socket file is replaced.
pub async fn serve(hub: Hub, socket: &Path, idle: Option<Duration>) -> Result<()> {
    serve_with_watch(hub, socket, idle, false).await
}

/// Like [`serve`], and when `watch_exe` is `true`, checks the hub's own binary every 2 seconds
/// and triggers a graceful restart as soon as the executable on disk changes.
pub async fn serve_with_watch(hub: Hub, socket: &Path, idle: Option<Duration>, watch_exe: bool) -> Result<()> {
    let stamp = if watch_exe { ExecutableStamp::current_exe().ok() } else { None };
    serve_with_stamp(hub, socket, idle, stamp, Duration::from_secs(2)).await
}

async fn serve_with_stamp(
    hub: Hub,
    socket: &Path,
    idle: Option<Duration>,
    stamp: Option<ExecutableStamp>,
    poll_interval: Duration,
) -> Result<()> {
    // sockaddr_un holds 108 bytes including the terminator.
    let len = socket.as_os_str().len();
    if len > 107 {
        bail!("socket path is {len} bytes, the limit is 107: {} (pass --socket or set XDG_RUNTIME_DIR to a shorter directory)", socket.display());
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    if socket.exists() {
        if UnixStream::connect(socket).await.is_ok() {
            bail!("a hub is already running on {}", socket.display());
        }
        std::fs::remove_file(socket).with_context(|| format!("removing stale {}", socket.display()))?;
    }
    let listener = UnixListener::bind(socket).with_context(|| format!("listening on {}", socket.display()))?;
    eprintln!("rdsh hub listening on {}", socket.display());
    let mut tick = tokio::time::interval(poll_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut idle_since = tokio::time::Instant::now();
    loop {
        if hub.restart_requested() || stamp.as_ref().is_some_and(ExecutableStamp::has_changed) {
            break;
        }
        tokio::select! {
            accepted = listener.accept() => {
                let (stream, _) = accepted.context("accepting a client")?;
                let (r, w) = stream.into_split();
                tokio::spawn(attach(hub.clone(), r, w));
            }
            _ = hub.wait_state_change() => {
                if hub.restart_requested() {
                    break;
                }
            }
            _ = tick.tick() => {
                if hub.restart_requested() || stamp.as_ref().is_some_and(ExecutableStamp::has_changed) {
                    break;
                }
                if hub.clients() > 0 || hub.busy() {
                    idle_since = tokio::time::Instant::now();
                } else if idle.is_some_and(|d| idle_since.elapsed() >= d) {
                    drop(listener);
                    let _ = std::fs::remove_file(socket);
                    return Ok(());
                }
            }
        }
    }
    // 1. Broadcast Notice::Restarting once and mark restart flag.
    hub.request_restart();
    // 2. Stop accepting new connections immediately so a fresh hub can bind right away.
    drop(listener);
    let _ = std::fs::remove_file(socket);
    // 3. Wait only until active/pending turns drain (woken immediately on turn end).
    while hub.has_active_turns() {
        hub.wait_state_change().await;
    }
    // 4. Terminate running background jobs across all sessions before exiting.
    hub.kill_all_jobs();
    // Give connected socket writers a brief window to flush `Notice::Restarting` before exit.
    if hub.clients() > 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// Runs one client connection: lines in become requests, notices go out as lines.
pub async fn attach<R, W>(hub: Hub, reader: R, mut writer: W)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    // When the reader ends it drops `req_tx`; the hub then drops this client and `notices`
    // closes, which ends the write loop below.
    let (req_tx, mut notices) = hub.connect();
    let (err_tx, mut err_rx) = mpsc::channel::<Notice>(32);
    let reader_task = tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Request>(&line) {
                Ok(req) => {
                    if req_tx.send(req).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = err_tx.try_send(Notice::Error {
                        session_id: None,
                        message: format!("invalid request JSON: {e}"),
                    });
                }
            }
        }
    });
    let mut err_open = true;
    loop {
        let n = tokio::select! {
            n = notices.recv() => match n {
                Some(n) => n,
                None => break,
            },
            e = err_rx.recv(), if err_open => match e {
                Some(e) => e,
                None => {
                    err_open = false;
                    continue;
                }
            },
        };
        let Ok(mut line) = serde_json::to_string(&n) else { continue };
        line.push('\n');
        if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
    reader_task.abort();
}

/// Client side of a byte stream: requests are written as lines, notice lines are parsed.
///
/// @returns the same channel pair as [`Hub::connect`]; the notice receiver closes when the
/// stream ends.
pub fn client<R, W>(reader: R, mut writer: W) -> (UnboundedSender<Request>, Receiver<Notice>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (req_tx, mut req_rx) = mpsc::unbounded_channel::<Request>();
    let (ntx, nrx) = mpsc::channel::<Notice>(NOTICE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        while let Some(req) = req_rx.recv().await {
            let Ok(mut line) = serde_json::to_string(&req) else { continue };
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            match serde_json::from_str::<Notice>(&line) {
                Ok(n) => {
                    if ntx.send(n).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let message = format!("unreadable message from the hub: {e}");
                    if ntx.send(Notice::Error { session_id: None, message }).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    (req_tx, nrx)
}

/// Connects to a hub's socket.
pub async fn connect_socket(socket: &Path) -> Result<(UnboundedSender<Request>, Receiver<Notice>)> {
    let stream = UnixStream::connect(socket).await.with_context(|| format!("connecting to {}", socket.display()))?;
    let (r, w) = stream.into_split();
    Ok(client(r, w))
}

/// Runs `program args…` and speaks the protocol over its stdin/stdout (for `ssh host rdsh
/// connect`). The process is killed when the connection is dropped.
pub fn connect_command(program: &str, args: &[String]) -> Result<(UnboundedSender<Request>, Receiver<Notice>)> {
    let mut child = tokio::process::Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("starting {program}"))?;
    let stdin = child.stdin.take().context("child stdin")?;
    let stdout = child.stdout.take().context("child stdout")?;
    let mut stderr = child.stderr.take().context("child stderr")?;
    let (req_tx, mut inner) = client(stdout, stdin);
    let (ntx, nrx) = mpsc::channel(NOTICE_CHANNEL_CAPACITY);
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<String>();
    // Owns the child for the connection's lifetime; reports why it ended if it failed.
    tokio::spawn(async move {
        let mut err = Vec::new();
        let _ = tokio::io::AsyncReadExt::read_to_end(&mut stderr, &mut err).await;
        let status = child.wait().await;
        let text = String::from_utf8_lossy(&err);
        let tail: Vec<&str> = text.lines().rev().take(3).collect();
        let reason = match status {
            Ok(s) if s.success() => String::new(),
            Ok(s) => format!("{s}: {}", tail.into_iter().rev().collect::<Vec<_>>().join(" / ")),
            Err(e) => e.to_string(),
        };
        let _ = done_tx.send(reason);
    });
    tokio::spawn(async move {
        while let Some(n) = inner.recv().await {
            if ntx.send(n).await.is_err() {
                return;
            }
        }
        if let Ok(reason) = done_rx.await
            && !reason.is_empty()
        {
            let _ = ntx.send(Notice::Error { session_id: None, message: format!("connection ended ({reason})") }).await;
        }
    });
    Ok((req_tx, nrx))
}

#[cfg(unix)]
struct FileLock(std::fs::File);

#[cfg(unix)]
impl Drop for FileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
impl FileLock {
    async fn acquire(path: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            use std::os::unix::io::AsRawFd;
            let file = std::fs::File::options()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("opening lockfile {}", path.display()))?;
            loop {
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if rc == 0 {
                    return Ok(Self(file));
                }
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err).with_context(|| format!("locking {}", path.display()));
            }
        })
        .await
        .context("lock task failed")?
    }
}

/// Makes sure a hub answers on `socket`, starting `rdsh serve` in the background if not.
///
/// Serialized with an advisory `flock` on `hub.lock` beside `socket` so concurrent callers
/// never race to spawn duplicate hubs.
///
/// @param exe the rdsh binary to start.
pub async fn ensure_server(socket: &Path, exe: &Path) -> Result<()> {
    ensure_server_with_args(socket, exe, &[]).await
}

/// Like [`ensure_server`], forwarding additional CLI arguments (e.g. `--vm`, `--vm-worker`)
/// to `rdsh serve`.
pub async fn ensure_server_with_args(socket: &Path, exe: &Path, extra_args: &[String]) -> Result<()> {
    if UnixStream::connect(socket).await.is_ok() {
        return Ok(());
    }
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(unix)]
    let _lock = FileLock::acquire(socket.with_file_name("hub.lock")).await?;

    // Re-check under the lock in case another caller just finished starting the hub.
    if UnixStream::connect(socket).await.is_ok() {
        return Ok(());
    }

    let exe = clean_exe_path(exe);
    let log = socket.with_file_name("hub.log");
    let log_file = std::fs::File::options().create(true).append(true).open(&log)?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("serve")
        .arg("--socket")
        .arg(socket)
        .args(extra_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log_file);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own session, so closing the terminal does not stop the hub.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    cmd.spawn().with_context(|| format!("starting {} serve", exe.display()))?;
    for _ in 0..100 {
        if UnixStream::connect(socket).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!("the hub did not start; see {}", log.display())
}

/// `rdsh connect`: relays stdin/stdout to the hub on `socket`, starting it if needed.
pub async fn bridge(socket: &Path, exe: &Path) -> Result<()> {
    ensure_server(socket, exe).await?;
    let stream = UnixStream::connect(socket).await?;
    let (mut r, mut w) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let up = async {
        let _ = tokio::io::copy(&mut stdin, &mut w).await;
        let _ = w.shutdown().await;
    };
    let down = async {
        let _ = tokio::io::copy(&mut r, &mut stdout).await;
    };
    // Either side closing ends the relay.
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::sync::Semaphore;

    use super::*;
    use crate::{
        agent::{Agent, AgentEvent, AgentOptions},
        hub::{Factory, OpenKind},
        llm::{self, Effort, Message, Provider, ScriptedProvider, ToolCall},
        tools, trace,
    };

    struct GatedProvider {
        scripted: Arc<ScriptedProvider>,
        permits: Semaphore,
    }

    impl Provider for GatedProvider {
        fn model(&self) -> &str {
            self.scripted.model()
        }

        fn complete<'a>(&'a self, req: llm::Request<'a>, on_delta: llm::DeltaSink<'a>) -> llm::BoxFuture<'a, Result<llm::Completion>> {
            Box::pin(async move {
                self.permits.acquire().await.unwrap().forget();
                self.scripted.complete(req, on_delta).await
            })
        }
    }

    fn test_hub(provider: Arc<dyn Provider>, dir: PathBuf, with_jobs: bool) -> Hub {
        let n = Arc::new(AtomicUsize::new(0));
        let d = dir.clone();
        let factory: Factory = Arc::new(move |kind| {
            let cwd = match &kind {
                OpenKind::New(Some(c)) => c.clone(),
                _ => d.clone(),
            };
            let id = format!("t{}", n.fetch_add(1, Ordering::SeqCst) + 1);
            let t = trace::Trace::create(&d, &id, "scripted", &cwd, None)?;
            let mut reg = tools::builtin();
            let jobs = with_jobs.then(|| {
                let j = tools::jobs::Jobs::new(d.join("jobs").join(&id));
                reg.add(Arc::new(tools::bash::Bash::with_jobs(j.clone())));
                j
            });
            let mut agent = Agent::new(AgentOptions {
                provider: provider.clone(),
                tools: Arc::new(reg),
                system_prompt: "sys".into(),
                max_steps: 4,
                cwd,
                bash_timeout: Duration::from_secs(5),
                max_tool_output: 30_000,
                trace: Some(t),
                length: None,
                titler: None,
            });
            if let Some(j) = jobs {
                agent.enable_jobs(j);
            }
            Ok(agent)
        });
        Hub::new(factory, Some(dir))
    }

    async fn wait_socket(socket: &Path) {
        for _ in 0..200 {
            if UnixStream::connect(socket).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("socket did not come up");
    }

    async fn next_notice(rx: &mut Receiver<Notice>) -> Notice {
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("notice in time")
                .expect("stream open");
            if !matches!(n, Notice::Sessions { .. } | Notice::Hello { .. }) {
                return n;
            }
        }
    }

    #[tokio::test]
    async fn restart_drain_wakes_immediately_and_stops_accepting_new_clients() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/hub.sock");
        let scripted = Arc::new(ScriptedProvider::new([Message::assistant("finished", vec![])]));
        let provider = Arc::new(GatedProvider { scripted, permits: Semaphore::new(0) });
        let hub = test_hub(provider.clone(), dir.path().join("sessions"), false);

        let server = tokio::spawn({
            let (hub, socket) = (hub.clone(), socket.clone());
            async move { serve(hub, &socket, None).await }
        });
        wait_socket(&socket).await;

        let (tx, mut rx) = connect_socket(&socket).await.unwrap();
        // Verify Hello carries build_id.
        match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap() {
            Notice::Hello { version, build_id } => {
                assert_eq!(version, env!("CARGO_PKG_VERSION"));
                assert_eq!(build_id.as_deref(), Some(crate::self_update::BUILD_ID));
            }
            other => panic!("expected Hello, got {other:?}"),
        }

        tx.send(Request::New { cwd: None }).unwrap();
        let Notice::Opened { snapshot } = next_notice(&mut rx).await else { panic!("opened") };
        tx.send(Request::Send {
            session_id: snapshot.session_id.clone(),
            text: "work".into(),
            effort: Effort::Low,
            model: None,
            diagrams: false,
        })
        .unwrap();
        assert!(matches!(next_notice(&mut rx).await, Notice::Event { event: AgentEvent::TurnStarted { .. }, .. }));

        // Request restart while the turn is active: socket must stop accepting new clients immediately.
        tx.send(Request::Restart).unwrap();
        assert!(matches!(next_notice(&mut rx).await, Notice::Restarting));

        // Socket should be unlinked immediately while the active turn is still draining.
        for _ in 0..50 {
            if !socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!socket.exists(), "socket removed immediately on restart while draining");
        assert!(UnixStream::connect(&socket).await.is_err(), "new clients refused while draining");
        assert!(!server.is_finished(), "hub waits for the active turn to drain");

        // Unblock the active turn: serve() must exit immediately (<500ms, NOT 5s!).
        let start = tokio::time::Instant::now();
        provider.permits.add_permits(1);
        tokio::time::timeout(Duration::from_millis(500), server)
            .await
            .expect("serve exited immediately after active turn ended")
            .unwrap()
            .unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn restart_kills_running_background_jobs_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/hub.sock");
        let call = ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "sleep 30", "run_in_background": true }).to_string(),
        };
        let provider = Arc::new(ScriptedProvider::new([
            Message::assistant("", vec![call]),
            Message::assistant("started bg job", vec![]),
        ]));
        let hub = test_hub(provider, dir.path().join("sessions"), true);

        let server = tokio::spawn({
            let (hub, socket) = (hub.clone(), socket.clone());
            async move { serve(hub, &socket, None).await }
        });
        wait_socket(&socket).await;

        let (tx, mut rx) = connect_socket(&socket).await.unwrap();
        tx.send(Request::New { cwd: None }).unwrap();
        let Notice::Opened { snapshot } = next_notice(&mut rx).await else { panic!("opened") };
        tx.send(Request::Send {
            session_id: snapshot.session_id.clone(),
            text: "launch".into(),
            effort: Effort::Low,
            model: None,
            diagrams: false,
        })
        .unwrap();
        loop {
            if let Notice::Event { event: AgentEvent::TurnEnd { .. }, .. } = next_notice(&mut rx).await {
                break;
            }
        }
        // Wait until slot records running = false.
        for _ in 0..50 {
            if !hub.has_active_turns() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!hub.has_active_turns());
        assert!(hub.has_background_jobs(), "background job is running");
        assert!(hub.busy(), "busy() still counts background jobs for idle timeout");

        // Request restart: must NOT wait for sleep 30; kills jobs and exits in <500ms.
        let start = tokio::time::Instant::now();
        tx.send(Request::Restart).unwrap();
        assert!(matches!(next_notice(&mut rx).await, Notice::Restarting));
        tokio::time::timeout(Duration::from_millis(500), server)
            .await
            .expect("serve killed background job and exited immediately")
            .unwrap()
            .unwrap();
        assert!(start.elapsed() < Duration::from_millis(500));

        // Background job should now be terminated.
        for _ in 0..100 {
            if !hub.has_background_jobs() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!hub.has_background_jobs(), "background jobs were killed on restart");
    }

    #[tokio::test]
    async fn executable_stamp_change_triggers_hub_restart() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/hub.sock");
        let fake_exe = dir.path().join("rdsh-fake");
        std::fs::write(&fake_exe, b"bin-v1").unwrap();
        let stamp = ExecutableStamp::capture(&fake_exe).unwrap();

        let provider = Arc::new(ScriptedProvider::new([]));
        let hub = test_hub(provider, dir.path().join("sessions"), false);

        let server = tokio::spawn({
            let (hub, socket) = (hub.clone(), socket.clone());
            async move { serve_with_stamp(hub, &socket, None, Some(stamp), Duration::from_millis(50)).await }
        });
        wait_socket(&socket).await;

        let (_tx, mut rx) = connect_socket(&socket).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();

        // Replace binary atomically; hub must detect and broadcast Restarting + exit cleanly.
        let staged = dir.path().join("rdsh-fake.new");
        std::fs::write(&staged, b"bin-v2").unwrap();
        std::fs::rename(&staged, &fake_exe).unwrap();

        assert!(matches!(next_notice(&mut rx).await, Notice::Restarting));
        tokio::time::timeout(Duration::from_secs(2), server).await.expect("server exited").unwrap().unwrap();
        assert!(!socket.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_server_flock_prevents_concurrent_spawn_races() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("run/hub.sock");
        let spawn_log = dir.path().join("spawns.log");
        let script = dir.path().join("fake-rdsh.sh");
        // Fake `rdsh serve --socket <path>` that logs each spawn; the test binds the Unix socket
        // shortly after the first spawn so all concurrent callers contend on `hub.lock`.
        let body = format!("#!/bin/sh\necho $$ >> \"{}\"\n", spawn_log.display());
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let binder = tokio::spawn({
            let socket = socket.clone();
            let spawn_log = spawn_log.clone();
            async move {
                for _ in 0..200 {
                    if spawn_log.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                // Keep the socket unbound briefly while concurrent callers queue behind `flock`.
                tokio::time::sleep(Duration::from_millis(120)).await;
                let listener = UnixListener::bind(&socket).unwrap();
                let _ = tokio::time::timeout(Duration::from_secs(2), async {
                    loop {
                        let _ = listener.accept().await;
                    }
                })
                .await;
            }
        });

        // Launch 6 concurrent ensure_server calls simultaneously.
        let mut tasks = Vec::new();
        for _ in 0..6 {
            let (s, e) = (socket.clone(), script.clone());
            tasks.push(tokio::spawn(async move { ensure_server(&s, &e).await }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }
        binder.abort();

        let lines: Vec<String> = std::fs::read_to_string(&spawn_log)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "flock must serialize concurrent ensure_server calls so only 1 hub spawns; got {lines:?}"
        );
        assert!(socket.with_file_name("hub.lock").exists());
    }
}
