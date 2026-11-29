use std::{path::PathBuf, process::ExitCode, sync::Arc};

use anyhow::{Context, Result, bail};
use rdsh::{
    config::{Config, HostConfig},
    hub::{Factory, Hub, OpenKind, net},
    headless,
    llm::{Message, Provider},
    providers,
    session::{self, Start},
    trace,
    webview::{self, Connector, HostSpec, Settings},
};

const HELP: &str = "\
rdsh — coding agent for DeepSeek and OpenAI models, in the browser

USAGE:
    rdsh [OPTIONS]                 the browser UI: serves it on 127.0.0.1 and opens it
    rdsh run [OPTIONS] <PROMPT>    run one turn headless (stdout: answer, stderr: progress)
    rdsh login [PROVIDER]          log in: chatgpt (subscription; --device for a code), openai
                                   (API key) or deepseek (API key); asks when PROVIDER is omitted
    rdsh logout [PROVIDER]         remove one provider's login, or all of them
    rdsh web                       the same as `rdsh`
    rdsh serve [--socket PATH]     run the session hub in the foreground (rdsh starts it on demand)
    rdsh connect [--socket PATH]   relay stdin/stdout to the local hub (used over SSH)
    rdsh sessions [--all]          list recorded sessions
    rdsh trace [ID|last]           print a session trace as readable text

OPTIONS:
    -m, --model <MODEL>    model id (default: the last login's, env RDSH_MODEL)
    -r, --resume <ID>      open a session by id, prefix, or `last`
    -C, --cwd <DIR>        directory for new sessions (default: current)
        --host <DEST[:DIR]>  also attach to the hub on an SSH host (repeatable; or a config host name)
        --socket <PATH>    hub socket (default $XDG_RUNTIME_DIR/rdsh/hub.sock)
        --port <N>         port (default 7357; another free one when taken)
        --no-open          print the URL instead of opening a browser
        --device           `rdsh login chatgpt`: sign in with a code instead of a redirect
    -h, --help             show this help
    -V, --version          show version

ENVIRONMENT:
    DEEPSEEK_API_KEY       API key; overrides `rdsh login` (also read from ./.env)
    DEEPSEEK_BASE_URL      API base URL (default https://api.deepseek.com)
    OPENAI_API_KEY         OpenAI API key; overrides `rdsh login chatgpt|openai`
    OPENAI_BASE_URL        OpenAI API base URL (default https://api.openai.com/v1)
    KAGI_API_KEY           enables the web_search and web_fetch tools (also read from ./.env)

Config file: ~/.config/rdsh/config.json (see README).";

struct Args {
    command: Option<String>,
    positional: Vec<String>,
    model: Option<String>,
    resume: Option<String>,
    cwd: Option<PathBuf>,
    all: bool,
    hosts: Vec<String>,
    socket: Option<PathBuf>,
    port: Option<u16>,
    no_open: bool,
    device: bool,
}

fn parse_args() -> Result<Option<Args>> {
    let mut a = Args {
        command: None,
        positional: Vec::new(),
        model: None,
        resume: None,
        cwd: None,
        all: false,
        hosts: Vec::new(),
        socket: None,
        port: None,
        no_open: false,
        device: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("rdsh {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "-m" | "--model" => a.model = Some(value("--model")?),
            "-r" | "--resume" => a.resume = Some(value("--resume")?),
            "-C" | "--cwd" => a.cwd = Some(PathBuf::from(value("--cwd")?)),
            "--all" => a.all = true,
            "--host" => a.hosts.push(value("--host")?),
            "--socket" => a.socket = Some(PathBuf::from(value("--socket")?)),
            "--port" => a.port = Some(value("--port")?.parse().context("--port needs a number")?),
            "--no-open" => a.no_open = true,
            "--device" => a.device = true,
            "--" => a.positional.extend(it.by_ref()),
            s if s.starts_with('-') && s.len() > 1 => bail!("unknown option {s} (see --help)"),
            "run" | "sessions" | "trace" | "login" | "logout" | "serve" | "connect" | "web" if a.command.is_none() && a.positional.is_empty() => {
                a.command = Some(arg.clone())
            }
            _ => a.positional.push(arg.clone()),
        }
    }
    Ok(Some(a))
}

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
    let Some(args) = parse_args()? else { return Ok(0) };
    let cwd = match &args.cwd {
        Some(d) => d.canonicalize().with_context(|| format!("--cwd {}", d.display()))?,
        None => std::env::current_dir()?,
    };
    let mut cfg = Config::load(&cwd)?;
    if let Some(m) = &args.model {
        cfg.model = m.clone();
    }
    match args.command.as_deref() {
        Some("login") => {
            let provider = args.positional.first().map(String::as_str);
            let socket = args.socket.clone().unwrap_or_else(net::default_socket);
            runtime()?.block_on(async {
                let code = rdsh::auth::login(&cfg, provider, args.device).await?;
                // A running hub keeps the default model it started with.
                if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                    eprintln!("The session hub is running with its old default model; `:restart` in the browser picks up this login.");
                }
                Ok(code)
            })
        }
        Some("logout") => {
            if rdsh::auth::logout(args.positional.first().map(String::as_str))? {
                eprintln!("logged out ({})", rdsh::auth::credentials_path().display());
            } else {
                eprintln!("not logged in");
            }
            Ok(0)
        }
        Some("sessions") => {
            for s in trace::list_sessions(&cfg.sessions_dir()) {
                if !s.has_input || (s.parent.is_some() && !args.all) {
                    continue;
                }
                println!("{}  {}", s.id, s.title);
            }
            Ok(0)
        }
        Some("trace") => {
            let q = args.positional.first().map_or("last", String::as_str);
            print_trace(&trace::find_session(&cfg.sessions_dir(), q)?)?;
            Ok(0)
        }
        Some("run") => {
            let prompt = args.positional.join(" ");
            if prompt.trim().is_empty() {
                bail!("rdsh run needs a prompt");
            }
            // Headless output usually feeds a script or another agent: no length routing.
            cfg.length_routing = false;
            runtime()?.block_on(async {
                let provider: Arc<dyn Provider> = providers::build(&cfg)?;
                let start = args.resume.as_deref().map_or(Start::New, Start::Resume);
                let mut agent = session::build(&cfg, &cwd, provider, start, None)?;
                agent.effort = cfg.effort;
                if args.model.is_some() {
                    // An explicit `-m` wins over a model the resumed session was switched to.
                    agent.model = None;
                }
                Ok(headless::run(agent, prompt).await)
            })
        }
        Some("serve") => {
            let socket = args.socket.clone().unwrap_or_else(net::default_socket);
            let provider: Arc<dyn Provider> = providers::build(&cfg)?;
            let idle = (cfg.serve_idle_secs > 0).then(|| std::time::Duration::from_secs(cfg.serve_idle_secs));
            let sessions_dir = cfg.sessions_dir();
            let factory = factory(cfg, cwd, provider);
            runtime()?.block_on(async {
                net::serve_with_watch(Hub::new(factory, Some(sessions_dir)), &socket, idle, true).await?;
                Ok(0)
            })
        }
        Some("connect") => {
            let socket = args.socket.clone().unwrap_or_else(net::default_socket);
            let exe = std::env::current_exe().context("locating the rdsh binary")?;
            runtime()?.block_on(async {
                net::bridge(&socket, &exe).await?;
                Ok(0)
            })
        }
        // `rdsh` and `rdsh web`: the browser UI.
        _ => {
            if let Some(p) = args.positional.first() {
                bail!("unexpected argument {p:?} (did you mean `rdsh run`?)");
            }
            // A session to resume opens in the page (it fails here when it does not exist).
            let session = match args.resume.as_deref() {
                Some(q) => {
                    let path = trace::find_session(&cfg.sessions_dir(), q)?;
                    path.file_stem().map(|s| s.to_string_lossy().into_owned())
                }
                None => None,
            };
            let socket = args.socket.clone().unwrap_or_else(net::default_socket);
            let exe = std::env::current_exe().context("locating the rdsh binary")?;
            let mut hosts = vec![HostSpec { name: "local".into(), local: true, dir: None, ssh: None }];
            hosts.extend(remote_hosts(&cfg, &args)?.iter().map(HostSpec::remote));
            let settings = Settings {
                cwd: cwd.display().to_string(),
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
                    let (socket, exe) = (socket.clone(), exe.clone());
                    let (ssh_program, remote_command) = (ssh_program.clone(), remote_command.clone());
                    Box::pin(async move {
                        match spec.ssh {
                            None => {
                                net::ensure_server(&socket, &exe).await?;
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
    }
}

/// Rebuilds `rdsh web` CLI arguments for in-place `exec`, pinning the bound port and `--no-open`.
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

/// Remote hosts from the config plus `--host` flags (config names or `DEST[:DIR]`).
fn remote_hosts(cfg: &Config, args: &Args) -> Result<Vec<HostConfig>> {
    let mut remotes = cfg.hosts.clone();
    for spec in &args.hosts {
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

/// Builds agents for a hub: new sessions in the requested directory (default `default_cwd`),
/// resumed ones in the directory recorded in their trace.
fn factory(cfg: Config, default_cwd: PathBuf, provider: Arc<dyn Provider>) -> Factory {
    Arc::new(move |kind| {
        let questions = Some(Arc::new(rdsh::tools::ask::Questions::default()));
        match kind {
            OpenKind::New(dir) => {
                let dir = dir.unwrap_or_else(|| default_cwd.clone());
                if !dir.is_dir() {
                    bail!("{} is not a directory on this host", dir.display());
                }
                session::build(&cfg, &dir, provider.clone(), Start::New, questions)
            }
            OpenKind::Resume(id) => {
                let path = trace::find_session(&cfg.sessions_dir(), &id)?;
                let recorded = trace::load(&path)?.cwd;
                let dir = if recorded.is_empty() { default_cwd.clone() } else { PathBuf::from(recorded) };
                session::build(&cfg, &dir, provider.clone(), Start::Resume(&id), questions)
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

fn print_trace(path: &std::path::Path) -> Result<()> {
    let loaded = trace::load(path)?;
    println!("session {}  model {}  cwd {}", loaded.session_id, loaded.model, loaded.cwd);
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
