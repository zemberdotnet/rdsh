use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use clap::Parser;
use rdsh::{
    cli::{AuthCmd, Cli, Command, ConfigCmd, HubCmd, SessionCmd, UiArgs, VmArgs},
    config::{Config, HostConfig},
    headless,
    hub::{Factory, Hub, Notice, OpenKind, Request, net},
    llm::{Message, Provider},
    providers,
    session::{self, Start},
    trace,
    webview::{self, Connector, HostSpec, Settings},
};

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("rdsh: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> Result<i32> {
    let cli = Cli::parse();
    match cli.into_command() {
        Command::Ui(args) => run_ui(args),
        Command::Run(args) => {
            let prompt = args.prompt.join(" ");
            if prompt.trim().is_empty() {
                bail!("rdsh run needs a prompt");
            }
            let cwd = resolve_cwd(args.cwd.as_deref())?;
            let mut cfg = load_config(&cwd, args.model.as_deref(), &args.vm)?;
            // Headless output usually feeds a script or another agent: no length routing.
            cfg.length_routing = false;
            runtime()?.block_on(async {
                let provider: Arc<dyn Provider> = providers::build(&cfg)?;
                let workspaces = cfg.build_workspace_registry();
                let start = match args.resume.as_deref() {
                    Some(id) => Start::Resume(id),
                    None => Start::New { workspace: None },
                };
                let mut agent = session::build(&cfg, &cwd, provider, workspaces, start, None)?;
                agent.effort = cfg.effort;
                if args.model.is_some() {
                    // An explicit `-m` wins over a model the resumed session was switched to.
                    agent.model = None;
                }
                Ok(headless::run(agent, prompt).await)
            })
        }
        Command::Auth(cmd) => match cmd {
            AuthCmd::Login(args) => {
                let cwd = std::env::current_dir()?;
                let cfg = Config::load(&cwd)?;
                let socket = args.socket.unwrap_or_else(net::default_socket);
                runtime()?.block_on(async {
                    let code = rdsh::auth::login(&cfg, args.provider.as_deref(), args.device).await?;
                    if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                        eprintln!(
                            "The session hub is running with its old default model; `rdsh hub restart` or `:restart` in the browser picks up this login."
                        );
                    }
                    Ok(code)
                })
            }
            AuthCmd::Logout(args) => {
                let provider = if args.all { None } else { args.provider.as_deref() };
                if rdsh::auth::logout(provider)? {
                    eprintln!("logged out ({})", rdsh::auth::credentials_path().display());
                } else {
                    eprintln!("not logged in");
                }
                Ok(0)
            }
            AuthCmd::Status => {
                let cwd = std::env::current_dir()?;
                let cfg = Config::load(&cwd)?;
                println!("{}", rdsh::auth::format_status(&cfg)?);
                Ok(0)
            }
        },
        Command::Session(cmd) => match cmd {
            SessionCmd::List(args) => {
                let filter_cwd = args.cwd.as_deref().map(|d| resolve_cwd(Some(d))).transpose()?;
                let cwd = match &filter_cwd {
                    Some(d) => d.clone(),
                    None => std::env::current_dir()?,
                };
                let cfg = Config::load(&cwd)?;
                for s in trace::list_sessions(&cfg.sessions_dir()) {
                    if !s.has_input || (s.parent.is_some() && !args.all) {
                        continue;
                    }
                    if let Some(dir) = &filter_cwd {
                        let matches = Path::new(&s.cwd) == dir.as_path()
                            || std::fs::canonicalize(&s.cwd).ok().as_deref() == Some(dir.as_path());
                        if !matches {
                            continue;
                        }
                    }
                    println!("{}  {}", s.id, s.title);
                }
                Ok(0)
            }
            SessionCmd::Trace(args) => {
                let cwd = std::env::current_dir()?;
                let cfg = Config::load(&cwd)?;
                let path = trace::find_session(&cfg.sessions_dir(), &args.id)?;
                if args.json {
                    print_trace_json(&path)?;
                } else {
                    print_trace(&path)?;
                }
                Ok(0)
            }
            SessionCmd::Prune => {
                let cwd = std::env::current_dir()?;
                let cfg = Config::load(&cwd)?;
                let removed = trace::prune_empty_sessions(&cfg.sessions_dir());
                match removed {
                    0 => println!("no empty sessions to prune"),
                    1 => println!("pruned 1 empty session"),
                    n => println!("pruned {n} empty sessions"),
                }
                Ok(0)
            }
        },
        Command::Hub(cmd) => match cmd {
            HubCmd::Serve(args) => {
                let cwd = resolve_cwd(args.cwd.as_deref())?;
                let cfg = load_config(&cwd, args.model.as_deref(), &args.vm)?;
                let socket = args.socket.unwrap_or_else(net::default_socket);
                let provider: Arc<dyn Provider> = providers::build(&cfg)?;
                let idle = (cfg.serve_idle_secs > 0).then(|| Duration::from_secs(cfg.serve_idle_secs));
                let sessions_dir = cfg.sessions_dir();
                let workspaces = cfg.build_workspace_registry();
                let factory = factory(cfg, cwd, provider, workspaces.clone());
                runtime()?.block_on(async {
                    net::serve_with_watch(
                        Hub::with_workspaces(factory, Some(sessions_dir), workspaces),
                        &socket,
                        idle,
                        true,
                    )
                    .await?;
                    Ok(0)
                })
            }
            HubCmd::Connect(args) => {
                let socket = args.socket.unwrap_or_else(net::default_socket);
                let exe = std::env::current_exe().context("locating the rdsh binary")?;
                runtime()?.block_on(async {
                    net::bridge(&socket, &exe).await?;
                    Ok(0)
                })
            }
            HubCmd::Status(args) => {
                let socket = args.socket.unwrap_or_else(net::default_socket);
                runtime()?.block_on(hub_status(&socket))
            }
            HubCmd::Restart(args) => {
                let socket = args.socket.unwrap_or_else(net::default_socket);
                runtime()?.block_on(hub_restart(&socket, "restarting"))
            }
            HubCmd::Stop(args) => {
                let socket = args.socket.unwrap_or_else(net::default_socket);
                runtime()?.block_on(hub_restart(&socket, "stopping"))
            }
        },
        Command::Config(cmd) => match cmd {
            ConfigCmd::Show(args) => {
                let cwd = resolve_cwd(args.cwd.as_deref())?;
                let cfg = Config::load(&cwd)?;
                println!("{}", cfg.format_redacted());
                Ok(0)
            }
            ConfigCmd::Path(args) => {
                let cwd = std::env::current_dir()?;
                let sessions = Config::load(&cwd)
                    .map(|c| c.sessions_dir())
                    .unwrap_or_else(|_| Config::default().sessions_dir());
                let socket = args.socket.unwrap_or_else(net::default_socket);
                println!("config:      {}", rdsh::config::config_file_path().display());
                println!("credentials: {}", rdsh::auth::credentials_path().display());
                println!("sessions:    {}", sessions.display());
                println!("socket:      {}", socket.display());
                Ok(0)
            }
        },
        Command::Serve(_)
        | Command::Connect(_)
        | Command::Login(_)
        | Command::Logout(_)
        | Command::Sessions(_)
        | Command::Trace(_) => unreachable!("normalized by Cli::into_command"),
    }
}

fn run_ui(args: UiArgs) -> Result<i32> {
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let cfg = load_config(&cwd, args.model.as_deref(), &args.vm)?;
    let session = match args.resume.as_deref() {
        Some(q) => {
            let path = trace::find_session(&cfg.sessions_dir(), q)?;
            path.file_stem().map(|s| s.to_string_lossy().into_owned())
        }
        None => None,
    };
    let socket = args.socket.clone().unwrap_or_else(net::default_socket);
    let mut serve_args = args.vm.to_cli_args();
    if let Some(m) = &args.model {
        serve_args.push("--model".into());
        serve_args.push(m.clone());
    }
    let exe = std::env::current_exe().context("locating the rdsh binary")?;
    let mut hosts = vec![HostSpec { name: "local".into(), local: true, dir: None, ssh: None }];
    hosts.extend(remote_hosts(&cfg, &args.hosts)?.iter().map(HostSpec::remote));
    let ui_cwd = cfg
        .default_workspace
        .as_ref()
        .and_then(|w| {
            w.cwd.clone().or_else(|| {
                cfg.build_workspace_registry()
                    .default_cwd(&w.provider)
                    .map(|p| p.display().to_string())
            })
        })
        .unwrap_or_else(|| cwd.display().to_string());
    let settings = Settings {
        cwd: ui_cwd,
        effort: cfg.effort,
        models: cfg.models.clone(),
        hosts,
        assets_dir: std::env::var_os("RDSH_WEB_DIR").map(PathBuf::from),
    };
    let (ssh_program, remote_command) = (cfg.ssh_program.clone(), cfg.remote_command.clone());
    let token_dir = socket.parent().map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let exe_for_exec = exe.clone();
    let (exit, bound_port) = runtime()?.block_on(async move {
        if net::connect_socket(&socket).await.is_err() {
            // Starting the hub: check the key here so the error is readable.
            providers::build(&cfg)?;
        }
        let connector: Connector = Arc::new(move |spec: HostSpec| {
            let (socket, exe, serve_args) = (socket.clone(), exe.clone(), serve_args.clone());
            let (ssh_program, remote_command) = (ssh_program.clone(), remote_command.clone());
            Box::pin(async move {
                match spec.ssh {
                    None => {
                        net::ensure_server_with_args(&socket, &exe, &serve_args).await?;
                        net::connect_socket(&socket).await
                    }
                    Some(dest) => {
                        let mut ssh_args = vec!["-T".to_owned(), dest];
                        ssh_args.extend(remote_command);
                        net::connect_command(&ssh_program, &ssh_args)
                    }
                }
            })
        });
        let token = webview::load_token(&token_dir)?;
        let listener = webview::bind(args.port.unwrap_or(7357), args.port.is_none()).await?;
        let bound_port = listener.local_addr()?.port();
        let mut url = webview::login_url(&listener, &token)?;
        if let Some(id) = &session {
            url.push_str(&format!("#local/{id}"));
        }
        eprintln!("rdsh web: {url}");
        if !args.no_open {
            rdsh::util::open_browser(&url);
        }
        let exit = webview::serve_managed(listener, settings, connector, token, true).await?;
        Ok::<_, anyhow::Error>((exit, bound_port))
    })?;
    if exit == webview::ServeExit::RestartWeb {
        let raw_args: Vec<String> = std::env::args().skip(1).collect();
        let reexec_args = reexec_web_args(&raw_args, bound_port);
        eprintln!("rdsh web: restarting in-place on port {bound_port}…");
        rdsh::self_update::exec_self(&exe_for_exec, &reexec_args)?;
    }
    Ok(0)
}

fn resolve_cwd(cwd: Option<&Path>) -> Result<PathBuf> {
    match cwd {
        Some(d) => d.canonicalize().with_context(|| format!("--cwd {}", d.display())),
        None => std::env::current_dir().context("reading current directory"),
    }
}

fn load_config(cwd: &Path, model: Option<&str>, vm: &VmArgs) -> Result<Config> {
    let mut cfg = Config::load(cwd)?;
    if let Some(m) = model {
        cfg.model = m.to_owned();
    }
    rdsh::workspace::apply_vm_args(
        &mut cfg.workspace_providers,
        &mut cfg.default_workspace,
        &cfg.ssh_program,
        vm,
    );
    Ok(cfg)
}

async fn hub_status(socket: &Path) -> Result<i32> {
    let Ok((tx, mut rx)) = net::connect_socket(socket).await else {
        println!("hub: stopped");
        println!("socket: {}", socket.display());
        return Ok(0);
    };
    tx.send(Request::List).context("sending List to hub")?;
    let mut version: Option<String> = None;
    let mut build_id: Option<String> = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let notice = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .context("timed out waiting for hub status")?
            .context("hub closed connection before replying")?;
        match notice {
            Notice::Hello { version: v, build_id: b } => {
                version = Some(v);
                build_id = b;
            }
            Notice::Sessions { recorded, open, running } => {
                let ver = version.as_deref().unwrap_or("unknown");
                match build_id.as_deref() {
                    Some(b) => println!("hub: running (version {ver}, build {b})"),
                    None => println!("hub: running (version {ver})"),
                }
                println!("socket: {}", socket.display());
                println!("open sessions: {}", format_session_ids(&open));
                println!("running sessions: {}", format_session_ids(&running));
                println!("recorded sessions: {}", recorded.len());
                return Ok(0);
            }
            Notice::Error { message, .. } => bail!("hub error: {message}"),
            _ => {}
        }
    }
}

fn format_session_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        "0".into()
    } else {
        format!("{} ({})", ids.len(), ids.join(", "))
    }
}

async fn hub_restart(socket: &Path, action: &str) -> Result<i32> {
    let Ok((tx, mut rx)) = net::connect_socket(socket).await else {
        eprintln!("hub is not running ({})", socket.display());
        return Ok(0);
    };
    tx.send(Request::Restart).context("sending Restart to hub")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let notice = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .context("timed out waiting for hub acknowledgement")?;
        match notice {
            Some(Notice::Restarting) => {
                println!("hub is draining and {action} ({})", socket.display());
                return Ok(0);
            }
            Some(Notice::Error { message, .. }) => bail!("hub error: {message}"),
            Some(_) => {}
            None => {
                println!("hub closed connection ({})", socket.display());
                return Ok(0);
            }
        }
    }
}

fn reexec_web_args(orig: &[String], port: u16) -> Vec<String> {
    let mut out = Vec::with_capacity(orig.len() + 3);
    let mut it = orig.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--port" => {
                let _ = it.next();
            }
            "--no-open" => {}
            _ => out.push(arg.clone()),
        }
    }
    out.push("--port".into());
    out.push(port.to_string());
    out.push("--no-open".into());
    out
}

fn remote_hosts(cfg: &Config, host_flags: &[String]) -> Result<Vec<HostConfig>> {
    let mut remotes = cfg.hosts.clone();
    for spec in host_flags {
        let h = match cfg.hosts.iter().find(|h| h.name == *spec) {
            Some(known) => known.clone(),
            None => HostConfig::parse(spec)?,
        };
        if !remotes.iter().any(|r| r.name == h.name) {
            remotes.push(h);
        }
    }
    Ok(remotes)
}

fn factory(
    cfg: Config,
    default_cwd: PathBuf,
    provider: Arc<dyn Provider>,
    workspaces: Arc<rdsh::workspace::WorkspaceRegistry>,
) -> Factory {
    Arc::new(move |kind| {
        let questions = Some(Arc::new(rdsh::tools::ask::Questions::default()));
        match kind {
            OpenKind::New { cwd: dir, workspace } => {
                let is_remote = match &workspace {
                    Some(w) => w.provider != "local",
                    None => cfg
                        .default_workspace
                        .as_ref()
                        .is_some_and(|w| w.provider != "local"),
                };
                let dir = dir.unwrap_or_else(|| default_cwd.clone());
                if !is_remote && !dir.is_dir() {
                    bail!("{} is not a directory on this host", dir.display());
                }
                session::build(
                    &cfg,
                    &dir,
                    provider.clone(),
                    workspaces.clone(),
                    Start::New { workspace },
                    questions,
                )
            }
            OpenKind::Resume(id) => {
                let path = trace::find_session(&cfg.sessions_dir(), &id)?;
                let recorded = trace::load(&path)?.cwd;
                let dir = if recorded.is_empty() { default_cwd.clone() } else { PathBuf::from(recorded) };
                session::build(
                    &cfg,
                    &dir,
                    provider.clone(),
                    workspaces.clone(),
                    Start::Resume(&id),
                    questions,
                )
            }
        }
    })
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("starting async runtime")
}

fn print_trace_json(path: &Path) -> Result<()> {
    let loaded = trace::load(path)?;
    let out = serde_json::json!({
        "session_id": loaded.session_id,
        "model": loaded.model,
        "turn_model": loaded.turn_model,
        "cwd": loaded.cwd,
        "parent": loaded.parent,
        "workspace": loaded.workspace,
        "records": loaded.records,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn print_trace(path: &Path) -> Result<()> {
    let loaded = trace::load(path)?;
    println!("session {}  model {}  cwd {}", loaded.session_id, loaded.model, loaded.cwd);
    if let Some(ws) = &loaded.workspace {
        println!("workspace {}/{}", ws.provider, ws.id);
    }
    if let Some(p) = &loaded.parent {
        println!("parent {p}");
    }
    for r in &loaded.records {
        match &r.event {
            trace::TraceEvent::Message { message } => match message {
                Message::System { .. } => println!("\n[system prompt]"),
                Message::User { content } => println!("\n› user\n{content}"),
                Message::Context { content } => {
                    println!("\n[runtime context] {}", content.lines().skip(2).collect::<Vec<_>>().join(" · "))
                }
                Message::Directive { content } => println!("  [directive] {content}"),
                Message::Assistant { content, reasoning, tool_calls, .. } => {
                    if let Some(r) = reasoning {
                        println!("\n∴ reasoning ({} chars)", r.len());
                    }
                    if !content.is_empty() {
                        println!("\n● assistant\n{content}");
                    }
                    for c in tool_calls {
                        println!("  ▸ {} {}", c.name, rdsh::tools::summarize(&c.name, &c.arguments));
                    }
                }
                Message::Tool { name, content, .. } => {
                    let lines = content.lines().count();
                    let first = content.lines().next().unwrap_or("");
                    let more = if lines > 1 { format!("  (+{} lines)", lines - 1) } else { String::new() };
                    println!("    ↳ {name}: {first}{more}");
                }
            },
            trace::TraceEvent::Usage { usage } => {
                println!("    [tokens {} in / {} out]", usage.prompt_tokens, usage.completion_tokens)
            }
            trace::TraceEvent::Error { message } => println!("\n✗ error: {message}"),
            trace::TraceEvent::Cancelled => println!("\n⨯ interrupted"),
            trace::TraceEvent::Turn { model, effort } => println!("\n── turn: {model}, thinking {}", effort.name()),
            trace::TraceEvent::WorkspaceCheckpoint { checkpoint } => {
                println!(
                    "    [checkpoint {} ({}) -> {} via {}]",
                    checkpoint.workspace_id, checkpoint.tier, checkpoint.snapshot_id, checkpoint.node
                )
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::reexec_web_args;

    #[test]
    fn reexec_web_args_pins_port_and_no_open() {
        let orig: Vec<String> = ["web", "--host", "box", "--port", "7357", "--no-open", "-C", "/tmp"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            reexec_web_args(&orig, 9912),
            vec!["web", "--host", "box", "-C", "/tmp", "--port", "9912", "--no-open"]
        );
        assert_eq!(reexec_web_args(&[], 7357), vec!["--port", "7357", "--no-open"]);
    }
}
