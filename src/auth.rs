//! `rdsh login` / `rdsh logout`: credentials in `~/.config/rdsh/credentials.json` (mode 0600).
//! It holds a DeepSeek API key, one OpenAI login (an API key or a ChatGPT subscription), and the
//! model of the last login, which is the default when the config names none. Environment and
//! `.env` keys take precedence over stored ones.

use std::{
    io::{BufRead, IsTerminal, Write},
    path::PathBuf,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use serde::{Deserialize, Serialize};

use crate::{
    chatgpt,
    config::{Config, config_dir},
    decision::KeySource,
    providers::ProviderKind,
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Credentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deepseek_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<OpenAiAuth>,
    /// Model of the provider logged into last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

/// How requests to OpenAI are authorized.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OpenAiAuth {
    /// A platform API key, billed per token at api.openai.com.
    ApiKey { key: String },
    /// Sign in with ChatGPT: the subscription's Codex allowance at chatgpt.com.
    Chatgpt(chatgpt::Token),
}

pub fn credentials_path() -> PathBuf {
    config_dir().join("credentials.json")
}

/// Reads stored credentials; empty when the user has not logged in.
pub fn load() -> Result<Credentials> {
    let path = credentials_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Credentials::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let mut c: Credentials = serde_json::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
    c.deepseek_api_key = c.deepseek_api_key.filter(|k| !k.is_empty());
    Ok(c)
}

/// Writes credentials with owner-only permissions.
pub fn save(c: &Credentials) -> Result<PathBuf> {
    let path = credentials_path();
    std::fs::create_dir_all(config_dir()).context("creating config directory")?;
    let body = serde_json::to_string_pretty(c)?;
    // Write a sibling and rename, so a process refreshing a token never leaves a torn file.
    let tmp = path.with_extension(format!("json.{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(body.as_bytes())?;
    f.write_all(b"\n")?;
    drop(f);
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

/// Applies `change` to the stored credentials and saves them.
pub fn update(change: impl FnOnce(&mut Credentials)) -> Result<PathBuf> {
    let mut c = load()?;
    change(&mut c);
    save(&c)
}

/// Removes one provider's login (`deepseek`, `openai`/`chatgpt`), or everything when `None`.
/// Returns whether anything was removed.
pub fn logout(provider: Option<&str>) -> Result<bool> {
    let Some(p) = provider else {
        return match std::fs::remove_file(credentials_path()) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).context("removing credentials"),
        };
    };
    let mut c = load()?;
    let kind = ProviderKind::from_login_name(p)
        .ok_or_else(|| anyhow!("unknown provider {p:?}: use deepseek, openai or chatgpt"))?;
    let removed = match kind {
        ProviderKind::DeepSeek => c.deepseek_api_key.take().is_some(),
        ProviderKind::OpenAi => c.openai.take().is_some(),
    };
    if c.default_model.as_deref().is_some_and(|m| ProviderKind::for_model(m, &[]) == kind) {
        c.default_model = None;
    }
    if removed {
        save(&c)?;
    }
    Ok(removed)
}

/// Reads a secret from the terminal without echoing it, or one line from piped stdin.
fn read_secret(prompt: &str) -> Result<String> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut line = String::new();
        stdin.lock().read_line(&mut line)?;
        return Ok(line.trim().to_owned());
    }
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let result = (|| -> Result<Option<String>> {
        let mut key = String::new();
        loop {
            let Event::Key(k) = event::read()? else { continue };
            if k.kind == KeyEventKind::Release {
                continue;
            }
            match k.code {
                KeyCode::Enter => return Ok(Some(key)),
                KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => return Ok(None),
                KeyCode::Esc => return Ok(None),
                KeyCode::Backspace => {
                    key.pop();
                }
                KeyCode::Char(c) => key.push(c),
                _ => {}
            }
        }
    })();
    crossterm::terminal::disable_raw_mode()?;
    eprintln!();
    match result? {
        Some(k) => Ok(k.trim().to_owned()),
        None => bail!("login cancelled"),
    }
}

/// Checks a key with `GET {base_url}/models`.
async fn verify(base_url: &str, key: &str) -> Result<()> {
    let client = crate::http::shared_client()?;
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .bearer_auth(key)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .with_context(|| format!("contacting {url}"))?;
    let status = resp.status();
    if status.as_u16() == 401 || status.as_u16() == 403 {
        bail!("the API rejected this key ({status})");
    }
    if !status.is_success() {
        let body = resp.text().await.unwrap_or_default();
        bail!("could not verify the key: {status} {}", body.trim());
    }
    Ok(())
}

async fn read_key(env: &str, url: &str, label: &str, base_url: &str) -> Result<String> {
    if std::env::var(env).is_ok_and(|v| !v.is_empty()) {
        eprintln!("note: {env} is set in the environment and takes precedence over the stored key");
    }
    eprintln!("Create a key at {url}");
    let key = read_secret(&format!("{label} API key: "))?;
    if key.is_empty() {
        bail!("no key entered");
    }
    eprint!("verifying… ");
    verify(base_url, &key).await?;
    eprintln!("ok");
    Ok(key)
}

/// Asks which provider to log into when `rdsh auth login` names none.
fn choose() -> Result<(&'static str, bool)> {
    if !std::io::stdin().is_terminal() {
        bail!("name a provider: rdsh auth login deepseek | chatgpt [--device] | openai");
    }
    eprintln!("Log in to:");
    eprintln!("  1) ChatGPT subscription (opens a browser)");
    eprintln!("  2) ChatGPT subscription with a device code (for SSH or no browser)");
    eprintln!("  3) OpenAI API key");
    eprintln!("  4) DeepSeek API key");
    eprint!("> ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(match line.trim() {
        "1" => ("chatgpt", false),
        "2" => ("chatgpt", true),
        "3" => ("openai", false),
        "4" => ("deepseek", false),
        _ => bail!("login cancelled"),
    })
}

/// Interactive login.
///
/// @param provider `deepseek`, `chatgpt` or `openai`; `None` asks.
/// @param device ChatGPT only: use a device code instead of a browser redirect.
/// @returns process exit code.
pub async fn login(cfg: &Config, provider: Option<&str>, device: bool) -> Result<i32> {
    let (provider, device) = match provider {
        Some(p) => (p, device),
        None => choose()?,
    };
    let (path, model) = match provider {
        "deepseek" => {
            let key = read_key("DEEPSEEK_API_KEY", "https://platform.deepseek.com/api_keys", "DeepSeek", &cfg.base_url).await?;
            let model = ProviderKind::DeepSeek.default_model();
            (update(|c| (c.deepseek_api_key, c.default_model) = (Some(key), Some(model.into())))?, model)
        }
        "openai" => {
            let key = read_key("OPENAI_API_KEY", "https://platform.openai.com/api-keys", "OpenAI", &cfg.openai_base_url).await?;
            let model = ProviderKind::OpenAi.default_model();
            (update(|c| (c.openai, c.default_model) = (Some(OpenAiAuth::ApiKey { key }), Some(model.into())))?, model)
        }
        "chatgpt" => {
            if std::env::var("OPENAI_API_KEY").is_ok_and(|v| !v.is_empty()) {
                eprintln!("note: OPENAI_API_KEY is set in the environment and takes precedence over this login");
            }
            let token = if device { chatgpt::login_device().await? } else { chatgpt::login_browser().await? };
            let model = ProviderKind::OpenAi.default_model();
            (update(|c| (c.openai, c.default_model) = (Some(OpenAiAuth::Chatgpt(token)), Some(model.into())))?, model)
        }
        other => bail!("unknown provider {other:?}: use deepseek, chatgpt or openai"),
    };
    eprintln!("Saved to {}; new sessions default to {model}", path.display());
    Ok(0)
}

/// Formats a human-readable summary of DeepSeek and OpenAI/ChatGPT login state,
/// environment overrides, ChatGPT account/token expiry, and effective default model.
///
/// Raw API keys and OAuth tokens are never included in the output.
pub fn format_status(cfg: &Config) -> Result<String> {
    let creds = load()?;
    Ok(format_status_with_creds(cfg, &creds, crate::util::now_ms()))
}

fn format_token_expiry(expires_ms: u64, now_ms: u64) -> String {
    if expires_ms <= now_ms {
        return "expired (will refresh on next request)".into();
    }
    let remaining_secs = (expires_ms - now_ms) / 1000;
    if remaining_secs < 60 {
        return "expiring soon (<1m)".into();
    }
    let hours = remaining_secs / 3600;
    let mins = (remaining_secs % 3600) / 60;
    if hours > 0 {
        format!("valid (expires in {hours}h {mins}m)")
    } else {
        format!("valid (expires in {mins}m)")
    }
}

fn format_status_with_creds(cfg: &Config, creds: &Credentials, now_ms: u64) -> String {
    let mut lines = Vec::new();
    lines.push(format!("default model: {}", cfg.model));

    let deepseek_line = match (&cfg.api_key, cfg.api_key_from_env) {
        (Some(_), true) => {
            if creds.deepseek_api_key.is_some() {
                "deepseek:      configured via DEEPSEEK_API_KEY (overrides stored API key)"
            } else {
                "deepseek:      configured via DEEPSEEK_API_KEY"
            }
        }
        (Some(_), false) => "deepseek:      logged in (stored API key)",
        (None, _) => "deepseek:      not logged in",
    };
    lines.push(deepseek_line.to_owned());

    let openai_line = match (&cfg.openai, cfg.openai_from_env) {
        (Some(OpenAiAuth::ApiKey { .. }), true) => match &creds.openai {
            Some(OpenAiAuth::Chatgpt(tok)) => format!(
                "openai:        configured via OPENAI_API_KEY (overrides stored ChatGPT subscription, account {})",
                tok.account_id
            ),
            Some(OpenAiAuth::ApiKey { .. }) => {
                "openai:        configured via OPENAI_API_KEY (overrides stored API key)".into()
            }
            None => "openai:        configured via OPENAI_API_KEY".into(),
        },
        (Some(OpenAiAuth::ApiKey { .. }), false) => "openai:        logged in (stored API key)".into(),
        (Some(OpenAiAuth::Chatgpt(tok)), _) => format!(
            "openai:        ChatGPT subscription (account: {}, token: {})",
            tok.account_id,
            format_token_expiry(tok.expires_ms, now_ms)
        ),
        (None, _) => "openai:        not logged in".into(),
    };
    lines.push(openai_line);

    if cfg.kagi_api_key.is_some() {
        lines.push("kagi:          configured via KAGI_API_KEY".into());
    }
    if cfg.decision_api_key.is_some() {
        let source = match cfg.decision_key_source {
            Some(KeySource::TypeSafe) => "TYPESAFE_API_KEY",
            Some(KeySource::OpenRouter) => "OPENROUTER_API_KEY",
            None => "configured",
        };
        lines.push(format!("decisions:     configured via {source}"));
    }

    lines.push(format!("credentials:   {}", credentials_path().display()));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static CONFIG_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn save_load_logout_roundtrip() {
        let _guard = CONFIG_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: guarded by CONFIG_ENV_LOCK so no other auth test mutates XDG_CONFIG_HOME concurrently.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };
        assert_eq!(load().unwrap(), Credentials::default());
        // The original single-key file still loads.
        std::fs::create_dir_all(config_dir()).unwrap();
        std::fs::write(credentials_path(), r#"{"deepseek_api_key": "sk-old"}"#).unwrap();
        assert_eq!(load().unwrap().deepseek_api_key.as_deref(), Some("sk-old"));

        let token = chatgpt::Token { access: "a".into(), refresh: "r".into(), expires_ms: 1, account_id: "acct".into() };
        let p = update(|c| {
            c.openai = Some(OpenAiAuth::Chatgpt(token.clone()));
            c.default_model = Some("gpt-6.2-sol".into());
        })
        .unwrap();
        let c = load().unwrap();
        assert_eq!((c.deepseek_api_key.as_deref(), c.openai), (Some("sk-old"), Some(OpenAiAuth::Chatgpt(token))));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Logging out of OpenAI keeps DeepSeek and drops OpenAI's default model.
        assert!(logout(Some("chatgpt")).unwrap());
        let c = load().unwrap();
        assert_eq!((c.openai, c.default_model, c.deepseek_api_key.is_some()), (None, None, true));
        assert!(logout(None).unwrap());
        assert!(!logout(None).unwrap());
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }

    #[test]
    fn format_status_reports_state_and_never_leaks_secrets() {
        let _guard = CONFIG_ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("XDG_CONFIG_HOME", dir.path()) };

        let ds_secret = "sk-deepseek-SUPER-SECRET-9999";
        let oa_secret = "sk-openai-SUPER-SECRET-8888";
        let access_secret = "eyJ.chatgpt-access-SECRET-7777";
        let refresh_secret = "rt-chatgpt-refresh-SECRET-6666";
        let kagi_secret = "kagi-SECRET-5555";
        let decision_secret = "or-SECRET-4444";

        // ChatGPT subscription (valid) + DeepSeek env override over stored key.
        let now = 1_000_000_000_000;
        let tok = chatgpt::Token {
            access: access_secret.into(),
            refresh: refresh_secret.into(),
            expires_ms: now + 90 * 60 * 1000, // 1h 30m
            account_id: "acct_abc123".into(),
        };
        let creds = Credentials {
            deepseek_api_key: Some(ds_secret.into()),
            openai: Some(OpenAiAuth::Chatgpt(tok.clone())),
            default_model: Some("gpt-6.2-sol".into()),
        };
        let cfg = Config {
            model: "gpt-6.2-sol".into(),
            api_key: Some(ds_secret.into()),
            api_key_from_env: true,
            openai: Some(OpenAiAuth::Chatgpt(tok)),
            openai_from_env: false,
            kagi_api_key: Some(kagi_secret.into()),
            decision_api_key: Some(decision_secret.into()),
            decision_key_source: Some(KeySource::OpenRouter),
            ..Config::default()
        };

        let out = format_status_with_creds(&cfg, &creds, now);
        assert!(out.contains("default model: gpt-6.2-sol"), "{out}");
        assert!(out.contains("DEEPSEEK_API_KEY (overrides stored API key)"), "{out}");
        assert!(out.contains("ChatGPT subscription (account: acct_abc123, token: valid (expires in 1h 30m))"), "{out}");
        assert!(out.contains("KAGI_API_KEY"), "{out}");
        assert!(out.contains("OPENROUTER_API_KEY"), "{out}");
        for secret in [ds_secret, oa_secret, access_secret, refresh_secret, kagi_secret, decision_secret] {
            assert!(!out.contains(secret), "secret {secret} leaked in status output:\n{out}");
        }

        // Expired ChatGPT token + OPENAI_API_KEY override.
        let expired_tok = chatgpt::Token {
            access: access_secret.into(),
            refresh: refresh_secret.into(),
            expires_ms: now - 1000,
            account_id: "acct_expired".into(),
        };
        let expired_cfg = Config {
            model: "deepseek-flash".into(),
            openai: Some(OpenAiAuth::Chatgpt(expired_tok.clone())),
            ..Config::default()
        };
        let expired_out = format_status_with_creds(&expired_cfg, &Credentials::default(), now);
        assert!(expired_out.contains("expired (will refresh on next request)"), "{expired_out}");
        assert!(!expired_out.contains(access_secret));
        assert!(!expired_out.contains(refresh_secret));

        // Save real credentials to disk and verify public `format_status(&cfg)` end-to-end.
        save(&Credentials {
            deepseek_api_key: Some(ds_secret.into()),
            openai: Some(OpenAiAuth::Chatgpt(expired_tok)),
            default_model: Some("gpt-6.2-sol".into()),
        })
        .unwrap();
        let env_override_cfg = Config {
            model: "gpt-6.2-sol".into(),
            api_key: Some(ds_secret.into()),
            api_key_from_env: false,
            openai: Some(OpenAiAuth::ApiKey { key: oa_secret.into() }),
            openai_from_env: true,
            ..Config::default()
        };
        let public_out = format_status(&env_override_cfg).unwrap();
        assert!(public_out.contains("logged in (stored API key)"), "{public_out}");
        assert!(public_out.contains("OPENAI_API_KEY (overrides stored ChatGPT subscription, account acct_expired)"), "{public_out}");
        for secret in [ds_secret, oa_secret, access_secret, refresh_secret] {
            assert!(!public_out.contains(secret), "secret {secret} leaked:\n{public_out}");
        }

        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }
}
