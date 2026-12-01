//! Structured command-line interface built with `clap` (derive).
//!
//! Bare `rdsh` prints the help menu. Subcommands group the browser UI (`ui`), headless turns
//! (`run`), authentication (`auth`), session inspection (`session`), hub control (`hub`), and
//! configuration (`config`). Legacy top-level commands (`web`, `serve`, `connect`, `login`,
//! `logout`, `sessions`, `trace`) remain as hidden aliases so existing scripts and remote SSH
//! configs keep working.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

const ENV_HELP: &str = "\
ENVIRONMENT:
    RDSH_MODEL             Default model id
    DEEPSEEK_API_KEY       DeepSeek API key; overrides `rdsh auth login` (also read from ./.env)
    DEEPSEEK_BASE_URL      DeepSeek API base URL (default https://api.deepseek.com)
    OPENAI_API_KEY         OpenAI API key; overrides `rdsh auth login chatgpt|openai`
    OPENAI_BASE_URL        OpenAI API base URL (default https://api.openai.com/v1)
    KAGI_API_KEY           Enables the web_search and web_fetch tools (also read from ./.env)

Config file: ~/.config/rdsh/config.json (see `rdsh config path`).";

/// Coding agent for DeepSeek and OpenAI models, in the browser.
#[derive(Parser, Debug, PartialEq, Eq)]
#[command(
    name = "rdsh",
    version,
    about = "Coding agent for DeepSeek and OpenAI models, in the browser",
    after_help = ENV_HELP,
    arg_required_else_help = true,
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

impl Cli {
    /// Normalizes hidden backwards-compatible aliases into canonical commands.
    pub fn into_command(self) -> Command {
        match self.command {
            Command::Serve(args) => Command::Hub(HubCmd::Serve(args)),
            Command::Connect(args) => Command::Hub(HubCmd::Connect(args)),
            Command::Login(args) => Command::Auth(AuthCmd::Login(args)),
            Command::Logout(args) => Command::Auth(AuthCmd::Logout(args)),
            Command::Sessions(args) => Command::Session(SessionCmd::List(args)),
            Command::Trace(args) => Command::Session(SessionCmd::Trace(args)),
            other => other,
        }
    }
}

/// Top-level subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Open the browser UI.
    #[command(alias = "web")]
    Ui(UiArgs),

    /// Run one turn headless (stdout: answer, stderr: progress).
    Run(RunArgs),

    /// Manage provider logins and credentials.
    #[command(subcommand)]
    Auth(AuthCmd),

    /// List, inspect, and prune recorded sessions.
    #[command(subcommand)]
    Session(SessionCmd),

    /// Control the background session hub.
    #[command(subcommand)]
    Hub(HubCmd),

    /// Inspect effective configuration and storage paths.
    #[command(subcommand)]
    Config(ConfigCmd),

    /// Backwards-compatible alias for `rdsh hub serve`.
    #[command(hide = true)]
    Serve(HubServeArgs),

    /// Backwards-compatible alias for `rdsh hub connect`.
    #[command(hide = true)]
    Connect(HubConnectArgs),

    /// Backwards-compatible alias for `rdsh auth login`.
    #[command(hide = true)]
    Login(AuthLoginArgs),

    /// Backwards-compatible alias for `rdsh auth logout`.
    #[command(hide = true)]
    Logout(AuthLogoutArgs),

    /// Backwards-compatible alias for `rdsh session list`.
    #[command(hide = true)]
    Sessions(SessionListArgs),

    /// Backwards-compatible alias for `rdsh session trace`.
    #[command(hide = true)]
    Trace(SessionTraceArgs),
}

/// Optional `agentvm` microVM workspace overrides (`--vm <BRANCH>`).
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct VmArgs {
    /// Run workspace & tools inside an `agentvm` microVM branch.
    #[arg(long = "vm", value_name = "BRANCH")]
    pub vm_branch: Option<String>,

    /// Worker target for `--vm` (repeatable: `local` or SSH dest like `niwo@niwo`).
    #[arg(long = "vm-worker", value_name = "DEST")]
    pub vm_workers: Vec<String>,

    /// Optional parent branch to CoW-fork/seed from when hydrating `--vm`.
    #[arg(long = "vm-seed", value_name = "BRANCH")]
    pub vm_seed: Option<String>,

    /// Layer 1 VM image profile when creating a new `--vm` branch (default: fullstack).
    #[arg(long = "vm-image", value_name = "NAME")]
    pub vm_image: Option<String>,

    /// Shell command executed to provision/locate a replacement spot worker on failover.
    #[arg(long = "vm-provider-cmd", value_name = "CMD")]
    pub vm_provider_cmd: Option<String>,
}

impl VmArgs {
    /// Serializes populated VM flags back into CLI arguments for forwarding to `rdsh serve`.
    pub fn to_cli_args(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(branch) = &self.vm_branch {
            out.push("--vm".into());
            out.push(branch.clone());
        }
        for w in &self.vm_workers {
            out.push("--vm-worker".into());
            out.push(w.clone());
        }
        if let Some(seed) = &self.vm_seed {
            out.push("--vm-seed".into());
            out.push(seed.clone());
        }
        if let Some(image) = &self.vm_image {
            out.push("--vm-image".into());
            out.push(image.clone());
        }
        if let Some(cmd) = &self.vm_provider_cmd {
            out.push("--vm-provider-cmd".into());
            out.push(cmd.clone());
        }
        out
    }
}

/// Options for launching the browser UI.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct UiArgs {
    /// Directory for new sessions (default: current directory).
    #[arg(short = 'C', long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Open an existing session by id, prefix, or `last`.
    #[arg(short = 'r', long, value_name = "ID")]
    pub resume: Option<String>,

    /// Model id for new sessions (default: the last login's).
    #[arg(short = 'm', long, env = "RDSH_MODEL", value_name = "MODEL")]
    pub model: Option<String>,

    /// Also attach to the hub on an SSH host (repeatable; `DEST[:DIR]` or a config host name).
    #[arg(long = "host", value_name = "DEST[:DIR]")]
    pub hosts: Vec<String>,

    #[command(flatten)]
    pub vm: VmArgs,

    /// Hub socket path (default: $XDG_RUNTIME_DIR/rdsh/hub.sock).
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,

    /// Port for the local web server (default: 7357; another free port when taken).
    #[arg(long, value_name = "N")]
    pub port: Option<u16>,

    /// Print the URL instead of opening a browser.
    #[arg(long)]
    pub no_open: bool,
}

/// Options for one-shot headless execution.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct RunArgs {
    /// Working directory for the session (default: current directory).
    #[arg(short = 'C', long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Resume an existing session by id, prefix, or `last`.
    #[arg(short = 'r', long, value_name = "ID")]
    pub resume: Option<String>,

    /// Model id (default: the last login's).
    #[arg(short = 'm', long, env = "RDSH_MODEL", value_name = "MODEL")]
    pub model: Option<String>,

    #[command(flatten)]
    pub vm: VmArgs,

    /// Prompt to send to the agent.
    #[arg(required = true, num_args = 1.., value_name = "PROMPT")]
    pub prompt: Vec<String>,
}

/// Authentication subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum AuthCmd {
    /// Log in to ChatGPT (subscription), OpenAI (API key), or DeepSeek (API key).
    Login(AuthLoginArgs),
    /// Remove stored credentials for one provider or all providers.
    Logout(AuthLogoutArgs),
    /// Inspect active logins, environment overrides, and effective default model.
    Status,
}

/// Arguments for `rdsh auth login`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct AuthLoginArgs {
    /// Provider (`chatgpt`, `openai`, or `deepseek`); asks interactively when omitted.
    #[arg(value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// ChatGPT only: sign in with a device code instead of a browser redirect.
    #[arg(long)]
    pub device: bool,

    /// Hub socket path to check for a running hub.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

/// Arguments for `rdsh auth logout`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct AuthLogoutArgs {
    /// Provider to remove (`deepseek`, `openai`, or `chatgpt`); omit to remove all.
    #[arg(value_name = "PROVIDER")]
    pub provider: Option<String>,

    /// Remove all stored logins.
    #[arg(long, conflicts_with = "provider")]
    pub all: bool,
}

/// Session inspection and maintenance subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum SessionCmd {
    /// List recorded sessions.
    List(SessionListArgs),
    /// Print a session trace as readable text or JSON.
    Trace(SessionTraceArgs),
    /// Prune empty session traces that never received user input.
    Prune,
}

/// Arguments for `rdsh session list`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct SessionListArgs {
    /// Include subagent sessions.
    #[arg(long)]
    pub all: bool,

    /// Filter sessions to those rooted in this working directory.
    #[arg(short = 'C', long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
}

/// Arguments for `rdsh session trace`.
#[derive(Args, Debug, Clone, PartialEq, Eq)]
pub struct SessionTraceArgs {
    /// Session id, unique prefix, or `last`.
    #[arg(default_value = "last", value_name = "ID")]
    pub id: String,

    /// Output the trace as JSON.
    #[arg(long)]
    pub json: bool,
}

/// Session hub subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum HubCmd {
    /// Run the session hub in the foreground (`rdsh` starts it on demand).
    Serve(HubServeArgs),
    /// Relay stdin/stdout to the local hub (used over SSH).
    Connect(HubConnectArgs),
    /// Report whether the hub is running, its version, and open/running sessions.
    Status(HubSocketArgs),
    /// Ask the hub to drain and restart on the next connection.
    Restart(HubSocketArgs),
    /// Ask the hub to drain and stop.
    Stop(HubSocketArgs),
}

/// Arguments for `rdsh hub serve`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct HubServeArgs {
    /// Unix socket path (default: $XDG_RUNTIME_DIR/rdsh/hub.sock).
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,

    /// Default working directory for new sessions (default: current directory).
    #[arg(short = 'C', long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Default model id for new sessions.
    #[arg(short = 'm', long, env = "RDSH_MODEL", value_name = "MODEL")]
    pub model: Option<String>,

    #[command(flatten)]
    pub vm: VmArgs,
}

/// Arguments for `rdsh hub connect`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct HubConnectArgs {
    /// Unix socket path (default: $XDG_RUNTIME_DIR/rdsh/hub.sock).
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

/// Socket selector for hub control commands (`status`, `restart`, `stop`).
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct HubSocketArgs {
    /// Unix socket path (default: $XDG_RUNTIME_DIR/rdsh/hub.sock).
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

/// Configuration inspection subcommands.
#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum ConfigCmd {
    /// Print the effective merged configuration as JSON (with secrets redacted).
    Show(ConfigShowArgs),
    /// Print config file, credentials file, sessions dir, and default socket paths.
    Path(ConfigPathArgs),
}

/// Arguments for `rdsh config show`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfigShowArgs {
    /// Working directory whose `.env` is consulted (default: current directory).
    #[arg(short = 'C', long, value_name = "DIR")]
    pub cwd: Option<PathBuf>,
}

/// Arguments for `rdsh config path`.
#[derive(Args, Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfigPathArgs {
    /// Override hub socket path.
    #[arg(long, value_name = "PATH")]
    pub socket: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use clap::CommandFactory;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os("RDSH_MODEL");
        // SAFETY: serialized by ENV_LOCK across all CLI parser tests.
        unsafe { std::env::remove_var("RDSH_MODEL") };
        let res = Cli::try_parse_from(args);
        if let Some(v) = saved {
            unsafe { std::env::set_var("RDSH_MODEL", v) };
        }
        res
    }

    #[test]
    fn clap_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn bare_rdsh_prints_help_and_ui_flags_parse() {
        let err = parse(&["rdsh"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand);

        let cli = parse(&[
            "rdsh",
            "ui",
            "-C",
            "/tmp/proj",
            "-r",
            "last",
            "-m",
            "gpt-6.2-sol",
            "--host",
            "me@box:/srv",
            "--host",
            "build",
            "--socket",
            "/tmp/h.sock",
            "--port",
            "8080",
            "--no-open",
        ])
        .unwrap();
        assert_eq!(
            cli.into_command(),
            Command::Ui(UiArgs {
                cwd: Some(PathBuf::from("/tmp/proj")),
                resume: Some("last".into()),
                model: Some("gpt-6.2-sol".into()),
                hosts: vec!["me@box:/srv".into(), "build".into()],
                socket: Some(PathBuf::from("/tmp/h.sock")),
                port: Some(8080),
                no_open: true,
                vm: VmArgs::default(),
            })
        );
    }

    #[test]
    fn ui_and_hidden_web_alias() {
        let ui = parse(&["rdsh", "ui", "--port", "9000", "--no-open"]).unwrap().into_command();
        let web = parse(&["rdsh", "web", "--port", "9000", "--no-open"]).unwrap().into_command();
        assert_eq!(ui, web);
        assert_eq!(
            ui,
            Command::Ui(UiArgs { port: Some(9000), no_open: true, ..UiArgs::default() })
        );
    }

    #[test]
    fn run_subcommand() {
        let cmd = parse(&["rdsh", "run", "-C", "/work", "-r", "abc", "-m", "deepseek-flash", "fix", "tests"])
            .unwrap()
            .into_command();
        assert_eq!(
            cmd,
            Command::Run(RunArgs {
                cwd: Some(PathBuf::from("/work")),
                resume: Some("abc".into()),
                model: Some("deepseek-flash".into()),
                prompt: vec!["fix".into(), "tests".into()],
                vm: VmArgs::default(),
            })
        );
        assert!(parse(&["rdsh", "run"]).is_err(), "run requires a prompt");
    }

    #[test]
    fn auth_subcommands_and_aliases() {
        assert_eq!(
            parse(&["rdsh", "auth", "login", "chatgpt", "--device", "--socket", "/tmp/s"])
                .unwrap()
                .into_command(),
            Command::Auth(AuthCmd::Login(AuthLoginArgs {
                provider: Some("chatgpt".into()),
                device: true,
                socket: Some(PathBuf::from("/tmp/s")),
            }))
        );
        assert_eq!(
            parse(&["rdsh", "login", "chatgpt", "--device"]).unwrap().into_command(),
            Command::Auth(AuthCmd::Login(AuthLoginArgs {
                provider: Some("chatgpt".into()),
                device: true,
                socket: None,
            }))
        );
        assert_eq!(
            parse(&["rdsh", "auth", "logout", "--all"]).unwrap().into_command(),
            Command::Auth(AuthCmd::Logout(AuthLogoutArgs { provider: None, all: true }))
        );
        assert_eq!(
            parse(&["rdsh", "auth", "logout", "deepseek"]).unwrap().into_command(),
            Command::Auth(AuthCmd::Logout(AuthLogoutArgs { provider: Some("deepseek".into()), all: false }))
        );
        assert_eq!(
            parse(&["rdsh", "logout", "openai"]).unwrap().into_command(),
            Command::Auth(AuthCmd::Logout(AuthLogoutArgs { provider: Some("openai".into()), all: false }))
        );
        assert_eq!(
            parse(&["rdsh", "auth", "status"]).unwrap().into_command(),
            Command::Auth(AuthCmd::Status)
        );
    }

    #[test]
    fn session_subcommands_and_aliases() {
        assert_eq!(
            parse(&["rdsh", "session", "list", "--all", "-C", "/repo"]).unwrap().into_command(),
            Command::Session(SessionCmd::List(SessionListArgs {
                all: true,
                cwd: Some(PathBuf::from("/repo")),
            }))
        );
        assert_eq!(
            parse(&["rdsh", "sessions", "--all"]).unwrap().into_command(),
            Command::Session(SessionCmd::List(SessionListArgs { all: true, cwd: None }))
        );
        assert_eq!(
            parse(&["rdsh", "session", "trace"]).unwrap().into_command(),
            Command::Session(SessionCmd::Trace(SessionTraceArgs { id: "last".into(), json: false }))
        );
        assert_eq!(
            parse(&["rdsh", "session", "trace", "2026", "--json"]).unwrap().into_command(),
            Command::Session(SessionCmd::Trace(SessionTraceArgs { id: "2026".into(), json: true }))
        );
        assert_eq!(
            parse(&["rdsh", "trace", "abc123", "--json"]).unwrap().into_command(),
            Command::Session(SessionCmd::Trace(SessionTraceArgs { id: "abc123".into(), json: true }))
        );
        assert_eq!(
            parse(&["rdsh", "session", "prune"]).unwrap().into_command(),
            Command::Session(SessionCmd::Prune)
        );
    }

    #[test]
    fn hub_subcommands_and_aliases() {
        assert_eq!(
            parse(&["rdsh", "hub", "serve", "--socket", "/tmp/h", "-C", "/dir", "-m", "m1"])
                .unwrap()
                .into_command(),
            Command::Hub(HubCmd::Serve(HubServeArgs {
                socket: Some(PathBuf::from("/tmp/h")),
                cwd: Some(PathBuf::from("/dir")),
                model: Some("m1".into()),
                vm: VmArgs::default(),
            }))
        );
        assert_eq!(
            parse(&["rdsh", "serve", "--socket", "/tmp/h"]).unwrap().into_command(),
            Command::Hub(HubCmd::Serve(HubServeArgs {
                socket: Some(PathBuf::from("/tmp/h")),
                cwd: None,
                model: None,
                vm: VmArgs::default(),
            }))
        );
        assert_eq!(
            parse(&["rdsh", "hub", "connect", "--socket", "/tmp/h"]).unwrap().into_command(),
            Command::Hub(HubCmd::Connect(HubConnectArgs { socket: Some(PathBuf::from("/tmp/h")) }))
        );
        assert_eq!(
            parse(&["rdsh", "connect"]).unwrap().into_command(),
            Command::Hub(HubCmd::Connect(HubConnectArgs { socket: None }))
        );
        assert_eq!(
            parse(&["rdsh", "hub", "status", "--socket", "/tmp/h"]).unwrap().into_command(),
            Command::Hub(HubCmd::Status(HubSocketArgs { socket: Some(PathBuf::from("/tmp/h")) }))
        );
        assert_eq!(
            parse(&["rdsh", "hub", "restart"]).unwrap().into_command(),
            Command::Hub(HubCmd::Restart(HubSocketArgs { socket: None }))
        );
        assert_eq!(
            parse(&["rdsh", "hub", "stop", "--socket", "/tmp/h"]).unwrap().into_command(),
            Command::Hub(HubCmd::Stop(HubSocketArgs { socket: Some(PathBuf::from("/tmp/h")) }))
        );
    }

    #[test]
    fn config_subcommands() {
        assert_eq!(
            parse(&["rdsh", "config", "show", "-C", "/proj"]).unwrap().into_command(),
            Command::Config(ConfigCmd::Show(ConfigShowArgs { cwd: Some(PathBuf::from("/proj")) }))
        );
        assert_eq!(
            parse(&["rdsh", "config", "path", "--socket", "/tmp/h"]).unwrap().into_command(),
            Command::Config(ConfigCmd::Path(ConfigPathArgs { socket: Some(PathBuf::from("/tmp/h")) }))
        );
    }

    #[test]
    fn rejects_invalid_flag_combinations() {
        assert!(parse(&["rdsh", "auth", "logout", "--port", "8080"]).is_err());
        assert!(parse(&["rdsh", "session", "list", "--device"]).is_err());
        assert!(parse(&["rdsh", "auth", "logout", "deepseek", "--all"]).is_err());
        assert!(parse(&["rdsh", "--port", "8080", "auth", "logout"]).is_err());
        assert!(parse(&["rdsh", "hub", "status", "--no-open"]).is_err());
        assert!(parse(&["rdsh", "config", "show", "--port", "7357"]).is_err());
        assert!(parse(&["rdsh", "unexpected-positional"]).is_err());
    }

    #[test]
    fn hidden_aliases_are_omitted_from_help() {
        let mut cmd = Cli::command();
        let help = cmd.render_help().to_string();
        for visible in ["ui", "run", "auth", "session", "hub", "config"] {
            assert!(help.contains(visible), "expected {visible} in help:\n{help}");
        }
        for hidden in ["serve", "connect", "login", "logout", "sessions", "trace", "web"] {
            let line_found = help.lines().any(|l| l.trim_start().starts_with(hidden));
            assert!(!line_found, "hidden alias {hidden} should not appear as top-level command in help:\n{help}");
        }
    }

    #[test]
    fn subcommands_work_when_rdsh_model_env_is_set() {
        let _guard = ENV_LOCK.lock().unwrap();
        let saved = std::env::var_os("RDSH_MODEL");
        // SAFETY: serialized by ENV_LOCK across all CLI parser tests.
        unsafe { std::env::set_var("RDSH_MODEL", "gpt-6.2-sol") };
        let res = Cli::try_parse_from(["rdsh", "auth", "status"]);
        let ui_res = Cli::try_parse_from(["rdsh", "ui"]);
        let serve_res = Cli::try_parse_from(["rdsh", "hub", "serve"]);
        match saved {
            Some(v) => unsafe { std::env::set_var("RDSH_MODEL", v) },
            None => unsafe { std::env::remove_var("RDSH_MODEL") },
        }
        assert_eq!(res.unwrap().into_command(), Command::Auth(AuthCmd::Status));
        assert_eq!(
            ui_res.unwrap().into_command(),
            Command::Ui(UiArgs { model: Some("gpt-6.2-sol".into()), ..UiArgs::default() })
        );
        assert_eq!(
            serve_res.unwrap().into_command(),
            Command::Hub(HubCmd::Serve(HubServeArgs {
                model: Some("gpt-6.2-sol".into()),
                ..HubServeArgs::default()
            }))
        );
    }

    #[test]
    fn vm_flags_parse() {
        let expected_vm = VmArgs {
            vm_branch: Some("feat-1".into()),
            vm_workers: vec!["niwo@niwo".into(), "ec2-user@10.0.0.2".into()],
            vm_seed: Some("rdsh-base".into()),
            vm_image: Some("rust".into()),
            vm_provider_cmd: Some("coder ssh spot -- echo 10.0.0.2".into()),
        };
        let ui = parse(&[
            "rdsh",
            "ui",
            "--vm",
            "feat-1",
            "--vm-worker",
            "niwo@niwo",
            "--vm-worker",
            "ec2-user@10.0.0.2",
            "--vm-seed",
            "rdsh-base",
            "--vm-image",
            "rust",
            "--vm-provider-cmd",
            "coder ssh spot -- echo 10.0.0.2",
        ])
        .unwrap()
        .into_command();
        assert_eq!(ui, Command::Ui(UiArgs { vm: expected_vm, ..UiArgs::default() }));

        let run = parse(&[
            "rdsh",
            "run",
            "--vm",
            "feat-1",
            "--vm-worker",
            "niwo@niwo",
            "check",
            "status",
        ])
        .unwrap()
        .into_command();
        assert_eq!(
            run,
            Command::Run(RunArgs {
                cwd: None,
                resume: None,
                model: None,
                prompt: vec!["check".into(), "status".into()],
                vm: VmArgs {
                    vm_branch: Some("feat-1".into()),
                    vm_workers: vec!["niwo@niwo".into()],
                    ..VmArgs::default()
                },
            })
        );

        let serve = parse(&["rdsh", "hub", "serve", "--vm", "feat-1", "--vm-image", "rust"])
            .unwrap()
            .into_command();
        assert_eq!(
            serve,
            Command::Hub(HubCmd::Serve(HubServeArgs {
                vm: VmArgs {
                    vm_branch: Some("feat-1".into()),
                    vm_image: Some("rust".into()),
                    ..VmArgs::default()
                },
                ..HubServeArgs::default()
            }))
        );
    }
}
