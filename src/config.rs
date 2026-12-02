//! Runtime configuration: defaults, `~/.config/rdsh/config.json`, then environment.
//!
//! Precedence (later wins): built-in defaults, config file, `.env` in the working
//! directory, process environment. The API key falls back to `rdsh login` credentials.
//! Invalid config files fail loudly at startup.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::{auth::OpenAiAuth, decision::KeySource, llm::Effort};

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Default model for new sessions (`RDSH_MODEL` overrides). Unset: the model of the last
    /// `rdsh login`, else one the stored keys can use.
    pub model: String,
    /// Models offered by `:model`; any other id can still be typed after it. Unset: the models
    /// of every provider logged into.
    pub models: Vec<String>,
    /// Thinking effort new turns start with (`off`, `low`, `high`, `max`); Shift-Tab cycles it.
    pub effort: Effort,
    /// OpenAI-compatible base URL (`DEEPSEEK_BASE_URL` overrides).
    pub base_url: String,
    /// OpenAI API base for API-key logins (`OPENAI_BASE_URL` overrides).
    pub openai_base_url: String,
    /// ChatGPT backend for subscription logins; requests go to `{this}/codex/responses`.
    pub chatgpt_base_url: String,
    /// Model ids beyond `gpt-…`, `o3`-style and `codex-…` that go to OpenAI.
    pub openai_models: Vec<String>,
    /// Maximum model requests per user turn in the main agent; 0 is unlimited.
    pub max_steps: usize,
    /// Maximum model requests per subagent task; 0 (the default) is unlimited.
    pub subagent_max_steps: usize,
    /// Tool output is truncated (head and tail kept) beyond this many characters.
    pub max_tool_output_chars: usize,
    /// Seconds a `bash` command runs in the foreground before it moves to the background (in
    /// subagents: before it is killed), unless the model passes its own timeout.
    pub bash_timeout_secs: u64,
    /// Retries for 429/5xx/connect failures before any output streamed.
    pub max_retries: u32,
    pub stream_idle_timeout_secs: u64,
    /// Where session traces are written; defaults to `$XDG_DATA_HOME/rdsh/sessions`.
    pub sessions_dir: Option<PathBuf>,
    /// Ask the decision model how long each reply should be (top-level turns only, not subagents or `rdsh run`).
    pub length_routing: bool,
    pub session_titles: bool,
    /// Remote machines whose hubs the browser UI also attaches to (over SSH).
    pub hosts: Vec<HostConfig>,
    /// Named remote workspace providers (`"local"` is always registered implicitly).
    #[serde(default)]
    pub workspace_providers: BTreeMap<String, crate::workspace::ProviderConfig>,
    /// Optional default workspace for new sessions (when unset, sessions run locally).
    #[serde(default)]
    pub default_workspace: Option<crate::workspace::WorkspaceRef>,
    /// MCP servers launched over stdio and exposed as tools (keyed by server name).
    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub ssh_program: String,
    pub remote_command: Vec<String>,
    /// `rdsh serve` exits after this long with no clients and no running turns; 0 never exits.
    pub serve_idle_secs: u64,
    /// System One decisions endpoint; defaults to OpenRouter's, or TypeSafe's for a TypeSafe key.
    pub decision_url: Option<String>,
    /// Decision model id; defaults to Jev for the chosen endpoint.
    pub decision_model: Option<String>,
    /// A decision that takes longer is skipped.
    pub decision_timeout_ms: u64,
    /// Decision key from `TYPESAFE_API_KEY` or `OPENROUTER_API_KEY`; never read from the config file.
    #[serde(skip)]
    pub decision_api_key: Option<String>,
    #[serde(skip)]
    pub decision_key_source: Option<KeySource>,
    /// API key from `DEEPSEEK_API_KEY` or `rdsh login deepseek`; never read from the config file.
    #[serde(skip)]
    pub api_key: Option<String>,
    /// `api_key` came from `DEEPSEEK_API_KEY` (or `.env`); never reloaded from disk.
    #[serde(skip)]
    pub api_key_from_env: bool,
    /// OpenAI login from `OPENAI_API_KEY` or `rdsh login chatgpt|openai`; never read from the
    /// config file.
    #[serde(skip)]
    pub openai: Option<OpenAiAuth>,
    #[serde(skip)]
    pub openai_from_env: bool,
    /// Kagi key from `KAGI_API_KEY`; enables `web_search` and `web_fetch`. Never read from the
    /// config file.
    #[serde(skip)]
    pub kagi_api_key: Option<String>,
    #[serde(skip)]
    pub kagi_base_url: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpMode {
    #[default]
    Tools,
    /// Reserved for future Code Mode execution engine.
    Code,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub mode: McpMode,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub name: String,
    pub ssh: String,
    /// Directory for new sessions there; only sessions from it are listed. Default: all.
    #[serde(default)]
    pub dir: Option<String>,
}

impl HostConfig {
    /// Parses `--host DEST[:DIR]` (`me@box:/srv/app`); the name is the host part of DEST.
    pub fn parse(spec: &str) -> Result<Self> {
        let (dest, dir) = match spec.split_once(':') {
            Some((d, dir)) if !dir.is_empty() => (d, Some(dir.to_owned())),
            _ => (spec.trim_end_matches(':'), None),
        };
        if dest.is_empty() {
            bail!("--host needs an SSH destination, like me@box or me@box:/path");
        }
        let name = dest.rsplit('@').next().unwrap_or(dest).to_owned();
        Ok(Self { name, ssh: dest.to_owned(), dir })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: crate::providers::ProviderKind::DeepSeek.default_model().into(),
            models: Vec::new(),
            effort: Effort::High,
            base_url: "https://api.deepseek.com".into(),
            openai_base_url: "https://api.openai.com/v1".into(),
            chatgpt_base_url: "https://chatgpt.com/backend-api".into(),
            openai_models: Vec::new(),
            max_steps: 200,
            subagent_max_steps: 0,
            max_tool_output_chars: 30_000,
            bash_timeout_secs: 120,
            max_retries: 3,
            stream_idle_timeout_secs: 180,
            sessions_dir: None,
            length_routing: true,
            session_titles: true,
            hosts: Vec::new(),
            workspace_providers: BTreeMap::new(),
            default_workspace: None,
            mcp_servers: BTreeMap::new(),
            ssh_program: "ssh".into(),
            remote_command: vec!["rdsh".into(), "connect".into()],
            serve_idle_secs: 1800,
            decision_url: None,
            decision_model: None,
            decision_timeout_ms: 2500,
            decision_api_key: None,
            decision_key_source: None,
            api_key: None,
            api_key_from_env: false,
            openai: None,
            openai_from_env: false,
            kagi_api_key: None,
            kagi_base_url: None,
        }
    }
}

impl Config {
    pub fn load(cwd: &Path) -> Result<Self> {
        let (mut cfg, mut explicit_model) = match config_path() {
            Some(path) if path.exists() => {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let raw: serde_json::Value = serde_json::from_str(&text)
                    .with_context(|| format!("invalid config file {}", path.display()))?;
                let explicit = raw.get("model").is_some();
                let cfg = serde_json::from_value(raw)
                    .with_context(|| format!("invalid config file {}", path.display()))?;
                (cfg, explicit)
            }
            _ => (Config::default(), false),
        };
        let dotenv = read_dotenv(&cwd.join(".env"));
        let var = |key: &str| {
            std::env::var(key)
                .ok()
                .filter(|v| !v.is_empty())
                .or_else(|| dotenv.get(key).cloned())
        };
        if let Some(v) = var("DEEPSEEK_BASE_URL") {
            cfg.base_url = v;
        }
        if let Some(v) = var("OPENAI_BASE_URL") {
            cfg.openai_base_url = v;
        }
        if let Some(v) = var("RDSH_MODEL") {
            cfg.model = v;
            explicit_model = true;
        }
        (cfg.decision_api_key, cfg.decision_key_source) = match (var("TYPESAFE_API_KEY"), var("OPENROUTER_API_KEY")) {
            (Some(k), _) => (Some(k), Some(KeySource::TypeSafe)),
            (None, Some(k)) => (Some(k), Some(KeySource::OpenRouter)),
            (None, None) => (None, None),
        };
        cfg.kagi_api_key = var("KAGI_API_KEY");
        cfg.kagi_base_url = var("KAGI_BASE_URL");
        let creds = crate::auth::load()?;
        let env_deepseek = var("DEEPSEEK_API_KEY");
        cfg.api_key_from_env = env_deepseek.is_some();
        cfg.api_key = env_deepseek.or(creds.deepseek_api_key.clone());
        let env_openai = var("OPENAI_API_KEY");
        cfg.openai_from_env = env_openai.is_some();
        cfg.openai = match env_openai {
            Some(key) => Some(OpenAiAuth::ApiKey { key }),
            None => creds.openai.clone(),
        };
        cfg.resolve_models(creds.default_model.as_deref(), explicit_model);
        cfg.validate()?;
        Ok(cfg)
    }

    fn resolve_models(&mut self, last_login: Option<&str>, explicit: bool) {
        let has_deepseek = self.api_key.is_some();
        let has_openai = self.openai.is_some();
        if !explicit {
            self.model = crate::providers::resolve_default_model(
                has_deepseek,
                has_openai,
                last_login,
                &self.openai_models,
            );
        }
        if self.models.is_empty() {
            self.models = crate::providers::resolve_model_list(
                has_deepseek,
                has_openai,
                &self.model,
                &self.openai_models,
            );
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.model.trim().is_empty() {
            bail!("config: `model` must not be empty");
        }
        if self.remote_command.is_empty() {
            bail!("config: `remote_command` must name a program");
        }
        if let Some(h) = self.hosts.iter().find(|h| h.name.is_empty() || h.ssh.is_empty() || h.name == "local") {
            bail!("config: host entries need a `name` (not \"local\") and an `ssh` destination: {h:?}");
        }
        if self.max_tool_output_chars < 1000 {
            bail!("config: `max_tool_output_chars` must be at least 1000");
        }
        if self.bash_timeout_secs == 0 || self.stream_idle_timeout_secs == 0 || self.decision_timeout_ms == 0 {
            bail!("config: timeouts must be at least 1 second");
        }
        for (name, srv) in &self.mcp_servers {
            if name.trim().is_empty() {
                bail!("config: mcp_servers key must not be empty");
            }
            if !srv.disabled && srv.command.trim().is_empty() {
                bail!("config: mcp_servers.{name}.command must not be empty");
            }
            if srv.timeout_secs == Some(0) {
                bail!("config: mcp_servers.{name}.timeout_secs must be at least 1");
            }
        }
        for name in self.workspace_providers.keys() {
            if name.trim().is_empty() {
                bail!("config: workspace_providers key must not be empty");
            }
        }
        if let Some(ws) = &self.default_workspace {
            if ws.provider.trim().is_empty() {
                bail!("config: default_workspace.provider must not be empty");
            }
            if ws.provider != "local" && !self.workspace_providers.contains_key(&ws.provider) {
                bail!(
                    "config: default_workspace references unknown provider `{}`",
                    ws.provider
                );
            }
        }
        Ok(())
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.sessions_dir
            .clone()
            .unwrap_or_else(|| data_home().join("rdsh").join("sessions"))
    }

    pub fn has_remote_providers(&self) -> bool {
        self.workspace_providers
            .values()
            .any(|p| !matches!(p, crate::workspace::ProviderConfig::Local))
    }

    pub fn build_workspace_registry(&self) -> std::sync::Arc<crate::workspace::WorkspaceRegistry> {
        std::sync::Arc::new(crate::workspace::WorkspaceRegistry::from_config(
            &self.workspace_providers,
            &self.ssh_program,
        ))
    }

    pub fn format_redacted(&self) -> String {
        let deepseek_auth = self.api_key.as_ref().map(|_| {
            if self.api_key_from_env { "[redacted (env)]" } else { "[redacted (stored)]" }
        });
        let openai_auth = match &self.openai {
            None => serde_json::Value::Null,
            Some(OpenAiAuth::ApiKey { .. }) => serde_json::json!(if self.openai_from_env {
                "[redacted (env)]"
            } else {
                "[redacted (stored)]"
            }),
            Some(OpenAiAuth::Chatgpt(tok)) => serde_json::json!({
                "type": "chatgpt",
                "account_id": tok.account_id,
                "access": "[redacted]",
                "refresh": "[redacted]",
            }),
        };
        let decision_auth = self.decision_api_key.as_ref().map(|_| match self.decision_key_source {
            Some(KeySource::TypeSafe) => "[redacted (TYPESAFE_API_KEY)]",
            Some(KeySource::OpenRouter) => "[redacted (OPENROUTER_API_KEY)]",
            None => "[redacted]",
        });
        let kagi_auth = self.kagi_api_key.as_ref().map(|_| "[redacted (KAGI_API_KEY)]");
        let mcp_servers: BTreeMap<&str, serde_json::Value> = self
            .mcp_servers
            .iter()
            .map(|(name, srv)| {
                let env: BTreeMap<&str, &str> = srv.env.keys().map(|k| (k.as_str(), "[redacted]")).collect();
                (
                    name.as_str(),
                    serde_json::json!({
                        "command": srv.command,
                        "args": srv.args,
                        "env": env,
                        "disabled": srv.disabled,
                        "mode": srv.mode,
                        "timeout_secs": srv.timeout_secs,
                    }),
                )
            })
            .collect();

        let view = serde_json::json!({
            "model": self.model,
            "models": self.models,
            "effort": self.effort,
            "base_url": self.base_url,
            "openai_base_url": self.openai_base_url,
            "chatgpt_base_url": self.chatgpt_base_url,
            "openai_models": self.openai_models,
            "max_steps": self.max_steps,
            "subagent_max_steps": self.subagent_max_steps,
            "max_tool_output_chars": self.max_tool_output_chars,
            "bash_timeout_secs": self.bash_timeout_secs,
            "max_retries": self.max_retries,
            "stream_idle_timeout_secs": self.stream_idle_timeout_secs,
            "sessions_dir": self.sessions_dir(),
            "length_routing": self.length_routing,
            "session_titles": self.session_titles,
            "hosts": self.hosts,
            "workspace_providers": self.workspace_providers,
            "default_workspace": self.default_workspace,
            "mcp_servers": mcp_servers,
            "ssh_program": self.ssh_program,
            "remote_command": self.remote_command,
            "serve_idle_secs": self.serve_idle_secs,
            "decision_url": self.decision_url,
            "decision_model": self.decision_model,
            "decision_timeout_ms": self.decision_timeout_ms,
            "kagi_base_url": self.kagi_base_url,
            "api_key": deepseek_auth,
            "openai": openai_auth,
            "decision_api_key": decision_auth,
            "kagi_api_key": kagi_auth,
        });
        serde_json::to_string_pretty(&view).expect("serializing redacted config view")
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_dir() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
        .join("rdsh")
}

pub fn config_file_path() -> PathBuf {
    config_dir().join("config.json")
}

fn config_path() -> Option<PathBuf> {
    Some(config_file_path())
}

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local").join("share"))
}

pub fn read_dotenv(path: &Path) -> HashMap<String, String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashMap::new();
    };
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let line = line.strip_prefix("export ").unwrap_or(line);
            let (k, v) = line.split_once('=')?;
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|v| v.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
                .unwrap_or(v);
            Some((k.trim().to_owned(), v.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".env");
        std::fs::write(&p, "# c\nA=1\nexport B=\"two\"\nC='3'\n\nbad\n").unwrap();
        let m = read_dotenv(&p);
        assert_eq!(m["A"], "1");
        assert_eq!(m["B"], "two");
        assert_eq!(m["C"], "3");
        assert_eq!(m.len(), 3);
    }

    #[test]
    fn default_model_follows_the_last_login() {
        let chatgpt = || Some(OpenAiAuth::ApiKey { key: "k".into() });
        let resolved = |api_key: Option<&str>, openai, last: Option<&str>, explicit: Option<&str>| {
            let mut c = Config { api_key: api_key.map(String::from), openai, ..Config::default() };
            if let Some(m) = explicit {
                c.model = m.into();
            }
            c.resolve_models(last, explicit.is_some());
            (c.model, c.models)
        };
        let (m, ms) = resolved(Some("k"), None, None, None);
        assert_eq!((m.as_str(), ms.len()), ("deepseek-flash", 2));
        let (m, ms) = resolved(None, chatgpt(), None, None);
        assert_eq!(m, "gpt-6.2-sol");
        assert!(ms.iter().all(|m| m.starts_with("gpt-")), "{ms:?}");
        let (m, ms) = resolved(Some("k"), chatgpt(), Some("gpt-6-sol"), None);
        assert_eq!((m.as_str(), ms.len()), ("gpt-6-sol", 12));
        assert_eq!(resolved(Some("k"), None, Some("gpt-6-sol"), None).0, "deepseek-flash");
        let (m, ms) = resolved(Some("k"), chatgpt(), Some("gpt-6-sol"), Some("qwen3"));
        assert_eq!((m.as_str(), ms[0].as_str()), ("qwen3", "qwen3"));
    }

    #[test]
    fn host_specs() {
        let h = HostConfig::parse("me@build:/srv/app").unwrap();
        assert_eq!((h.name.as_str(), h.ssh.as_str(), h.dir.as_deref()), ("build", "me@build", Some("/srv/app")));
        let h = HostConfig::parse("box").unwrap();
        assert_eq!((h.name.as_str(), h.dir), ("box", None));
        assert!(HostConfig::parse(":/x").is_err());
    }

    #[test]
    fn validation_rejects_tiny_tool_output() {
        let cfg = Config { max_tool_output_chars: 10, ..Config::default() };
        assert!(cfg.validate().is_err());
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn format_redacted_outputs_valid_json_without_leaking_secrets() {
        let ds_key = "sk-deepseek-RAW-SECRET-1111";
        let oa_key = "sk-openai-RAW-SECRET-2222";
        let access_tok = "eyJ.access-RAW-SECRET-3333";
        let refresh_tok = "rt-refresh-RAW-SECRET-4444";
        let kagi_key = "kagi-RAW-SECRET-5555";
        let dec_key = "ts-decision-RAW-SECRET-6666";

        let cfg = Config {
            model: "gpt-6.2-sol".into(),
            models: vec!["gpt-6.2-sol".into(), "deepseek-flash".into()],
            api_key: Some(ds_key.into()),
            api_key_from_env: true,
            openai: Some(OpenAiAuth::Chatgpt(crate::chatgpt::Token {
                access: access_tok.into(),
                refresh: refresh_tok.into(),
                expires_ms: 9_999_999_999_999,
                account_id: "acct_xyz".into(),
            })),
            kagi_api_key: Some(kagi_key.into()),
            decision_api_key: Some(dec_key.into()),
            decision_key_source: Some(KeySource::TypeSafe),
            ..Config::default()
        };
        let out = cfg.format_redacted();
        let parsed: serde_json::Value = serde_json::from_str(&out).expect("valid JSON");
        assert_eq!(parsed["model"], "gpt-6.2-sol");
        assert_eq!(parsed["api_key"], "[redacted (env)]");
        assert_eq!(parsed["openai"]["type"], "chatgpt");
        assert_eq!(parsed["openai"]["account_id"], "acct_xyz");
        assert_eq!(parsed["openai"]["access"], "[redacted]");
        assert_eq!(parsed["openai"]["refresh"], "[redacted]");
        assert_eq!(parsed["kagi_api_key"], "[redacted (KAGI_API_KEY)]");
        assert_eq!(parsed["decision_api_key"], "[redacted (TYPESAFE_API_KEY)]");
        for secret in [ds_key, oa_key, access_tok, refresh_tok, kagi_key, dec_key] {
            assert!(!out.contains(secret), "secret {secret} leaked in redacted config:\n{out}");
        }

        let cfg_oa = Config {
            openai: Some(OpenAiAuth::ApiKey { key: oa_key.into() }),
            openai_from_env: false,
            ..Config::default()
        };
        let out_oa = cfg_oa.format_redacted();
        let parsed_oa: serde_json::Value = serde_json::from_str(&out_oa).expect("valid JSON");
        assert_eq!(parsed_oa["openai"], "[redacted (stored)]");
        assert!(!out_oa.contains(oa_key));
    }

    #[test]
    fn mcp_servers_config_deserializes_validates_and_redacts_env() {
        let raw = r#"{
            "mcp_servers": {
                "demo": {
                    "command": "echo-mcp",
                    "args": ["--stdio"],
                    "env": { "API_TOKEN": "super-secret-token-999" },
                    "mode": "code",
                    "timeout_secs": 45
                },
                "off": {
                    "command": "",
                    "disabled": true
                }
            }
        }"#;
        let cfg: Config = serde_json::from_str(raw).expect("valid mcp config");
        cfg.validate().expect("disabled empty command is allowed");
        assert_eq!(cfg.mcp_servers["demo"].mode, McpMode::Code);
        assert_eq!(cfg.mcp_servers["demo"].timeout_secs, Some(45));
        assert_eq!(cfg.mcp_servers["off"].mode, McpMode::Tools);

        let redacted = cfg.format_redacted();
        assert!(!redacted.contains("super-secret-token-999"));
        let parsed: serde_json::Value = serde_json::from_str(&redacted).unwrap();
        assert_eq!(parsed["mcp_servers"]["demo"]["env"]["API_TOKEN"], "[redacted]");

        let mut bad = cfg.clone();
        bad.mcp_servers.get_mut("demo").unwrap().timeout_secs = Some(0);
        assert!(bad.validate().is_err());

        let mut bad_cmd = cfg;
        bad_cmd.mcp_servers.get_mut("off").unwrap().disabled = false;
        assert!(bad_cmd.validate().is_err());
    }
}
