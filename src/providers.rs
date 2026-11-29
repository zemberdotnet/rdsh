//! Which backend serves which model. A session can switch models per turn (`:model`), so the
//! provider handed to agents routes each request by model id: OpenAI ids (`gpt-…`, `o3`,
//! `codex-…`, or anything in `openai_models`) go to OpenAI, the rest to the DeepSeek endpoint,
//! which also serves other OpenAI-compatible APIs through `DEEPSEEK_BASE_URL`.

use std::sync::Arc;

use anyhow::{Result, bail};

use crate::{
    config::Config,
    deepseek::DeepSeek,
    llm::{BoxFuture, Completion, DeltaSink, Effort, Provider, Request},
    openai::OpenAi,
};

pub const DEEPSEEK_DEFAULT_MODEL: &str = "deepseek-flash";
pub const DEEPSEEK_MODELS: [&str; 2] = ["deepseek-flash", "deepseek-v4-pro"];
pub const OPENAI_DEFAULT_MODEL: &str = "gpt-6.2-sol";
/// Models a ChatGPT login can use through Codex (and an API key through the API).
pub const OPENAI_MODELS: [&str; 10] = [
    "gpt-6.2-sol", "gpt-6.2-astra", "gpt-6.1-sol", "gpt-6.1-terra", "gpt-6-sol", "gpt-6-astra", "gpt-6-luna",
    "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna",
];

/// Supported LLM provider backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    DeepSeek,
    OpenAi,
}

impl ProviderKind {
    /// Classifies `model`, accounting for user-configured `openai_models`.
    pub fn for_model(model: &str, openai_models: &[String]) -> Self {
        if is_openai(model) || openai_models.iter().any(|m| m == model) {
            Self::OpenAi
        } else {
            Self::DeepSeek
        }
    }

    /// Maps a `rdsh login`/`rdsh logout` provider name to its backend.
    pub fn from_login_name(name: &str) -> Option<Self> {
        match name {
            "deepseek" => Some(Self::DeepSeek),
            "openai" | "chatgpt" => Some(Self::OpenAi),
            _ => None,
        }
    }

    /// Default model id for this provider.
    pub fn default_model(self) -> &'static str {
        match self {
            Self::DeepSeek => DEEPSEEK_DEFAULT_MODEL,
            Self::OpenAi => OPENAI_DEFAULT_MODEL,
        }
    }

    /// Built-in models offered in the picker for this provider.
    pub fn builtin_models(self) -> &'static [&'static str] {
        match self {
            Self::DeepSeek => &DEEPSEEK_MODELS,
            Self::OpenAi => &OPENAI_MODELS,
        }
    }

    /// Maps a provider-neutral [`Effort`] to the wire reasoning-effort label for `model`.
    /// Returns `None` when thinking is disabled (DeepSeek `Effort::Off`).
    pub fn effort_level(self, model: &str, effort: Effort) -> Option<&'static str> {
        match self {
            Self::DeepSeek => deepseek_effort(effort),
            Self::OpenAi => Some(openai_effort(model, effort)),
        }
    }
}

/// Whether `model` names a built-in OpenAI model id.
pub fn is_openai(model: &str) -> bool {
    model.starts_with("gpt-")
        || model.starts_with("codex-")
        || (model.starts_with('o') && model[1..].starts_with(|c: char| c.is_ascii_digit()))
}

/// DeepSeek reasoning effort label; `None` means thinking is disabled.
pub fn deepseek_effort(effort: Effort) -> Option<&'static str> {
    match effort {
        Effort::Off => None,
        other => Some(other.name()),
    }
}

/// OpenAI's reasoning effort for `effort` on `model`. Some models cannot turn reasoning off and
/// take their lowest level instead; the newest ones have `max` above `xhigh`.
pub fn openai_effort(model: &str, effort: Effort) -> &'static str {
    const NO_REASONING: [&str; 12] = [
        "gpt-5.1", "gpt-5.2", "gpt-5.3-codex", "gpt-5.4", "gpt-5.4-mini", "gpt-5.4-nano", "gpt-5.5",
        "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna", "gpt-6-sol", "gpt-6-luna",
    ];
    match effort {
        Effort::Off if NO_REASONING.contains(&model) => "none",
        Effort::Off | Effort::Low => "low",
        Effort::High => "high",
        Effort::Max if model.contains("gpt-5.6") || model.contains("gpt-6") => "max",
        Effort::Max if ["gpt-5.2", "gpt-5.3", "gpt-5.4", "gpt-5.5"].iter().any(|v| model.contains(v)) => "xhigh",
        Effort::Max => "high",
    }
}

/// Picks the default model when neither config nor environment names one: the last login's model
/// if its provider still has credentials, else whichever provider does.
pub fn resolve_default_model(
    has_deepseek: bool,
    has_openai: bool,
    last_login: Option<&str>,
    openai_models: &[String],
) -> String {
    let usable = |m: &str| match ProviderKind::for_model(m, openai_models) {
        ProviderKind::OpenAi => has_openai,
        ProviderKind::DeepSeek => has_deepseek,
    };
    match last_login.filter(|m| usable(m)) {
        Some(m) => m.to_owned(),
        None if !has_deepseek && has_openai => ProviderKind::OpenAi.default_model().to_owned(),
        None => ProviderKind::DeepSeek.default_model().to_owned(),
    }
}

/// Builds the `:model` picker list from the providers that have credentials, always including
/// `active_model`.
pub fn resolve_model_list(
    has_deepseek: bool,
    has_openai: bool,
    active_model: &str,
    openai_models: &[String],
) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    if has_deepseek || !has_openai {
        models.extend(ProviderKind::DeepSeek.builtin_models().iter().map(|&s| s.to_owned()));
    }
    if has_openai {
        models.extend(ProviderKind::OpenAi.builtin_models().iter().map(|&s| s.to_owned()));
        models.extend(openai_models.iter().cloned());
    }
    if !models.iter().any(|m| m == active_model) {
        models.insert(0, active_model.to_owned());
    }
    models
}

pub struct Router {
    model: String,
    deepseek: DeepSeek,
    openai: OpenAi,
    /// Extra ids routed to OpenAI (`openai_models` in the config).
    openai_models: Vec<String>,
}

impl Router {
    fn pick(&self, model: &str) -> &dyn Provider {
        match ProviderKind::for_model(model, &self.openai_models) {
            ProviderKind::OpenAi => &self.openai,
            ProviderKind::DeepSeek => &self.deepseek,
        }
    }
}

impl Provider for Router {
    fn model(&self) -> &str {
        &self.model
    }

    fn complete<'a>(&'a self, req: Request<'a>, on_delta: DeltaSink<'a>) -> BoxFuture<'a, Result<Completion>> {
        let model = req.model.unwrap_or(&self.model);
        self.pick(model).complete(Request { model: Some(model), ..req }, on_delta)
    }
}

/// Builds the provider for `cfg`; fails up front when nothing can serve the default model.
/// Both backends are always wired symmetrically so a login made while the hub runs takes effect
/// without a restart.
pub fn build(cfg: &Config) -> Result<Arc<dyn Provider>> {
    let router = Router {
        model: cfg.model.clone(),
        deepseek: DeepSeek::new(cfg)?,
        openai: OpenAi::new(cfg, cfg.model.clone())?,
        openai_models: cfg.openai_models.clone(),
    };
    match ProviderKind::for_model(&cfg.model, &cfg.openai_models) {
        ProviderKind::OpenAi if cfg.openai.is_none() => {
            bail!(
                "{} needs an OpenAI login: run `rdsh login chatgpt` (subscription) or `rdsh login openai` (API key)",
                cfg.model
            );
        }
        ProviderKind::DeepSeek if cfg.api_key.is_none() => {
            bail!("no API key: run `rdsh login deepseek` (or set DEEPSEEK_API_KEY)");
        }
        _ => {}
    }
    Ok(Arc::new(router))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_ids_are_recognized() {
        for m in ["gpt-6.2-sol", "o3", "o4-mini", "codex-mini"] {
            assert!(is_openai(m), "{m}");
            assert_eq!(ProviderKind::for_model(m, &[]), ProviderKind::OpenAi);
        }
        for m in ["deepseek-flash", "qwen3", "openrouter/x", "o"] {
            assert!(!is_openai(m), "{m}");
            assert_eq!(ProviderKind::for_model(m, &[]), ProviderKind::DeepSeek);
        }
        let custom = vec!["my-openai-alias".to_owned()];
        assert_eq!(ProviderKind::for_model("my-openai-alias", &custom), ProviderKind::OpenAi);
    }

    #[test]
    fn provider_kind_maps_login_names_defaults_and_effort() {
        assert_eq!(ProviderKind::from_login_name("deepseek"), Some(ProviderKind::DeepSeek));
        assert_eq!(ProviderKind::from_login_name("openai"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::from_login_name("chatgpt"), Some(ProviderKind::OpenAi));
        assert_eq!(ProviderKind::from_login_name("other"), None);

        assert_eq!(ProviderKind::DeepSeek.default_model(), DEEPSEEK_DEFAULT_MODEL);
        assert_eq!(ProviderKind::OpenAi.default_model(), OPENAI_DEFAULT_MODEL);

        assert_eq!(ProviderKind::DeepSeek.effort_level("deepseek-flash", Effort::Off), None);
        assert_eq!(ProviderKind::DeepSeek.effort_level("deepseek-flash", Effort::Max), Some("max"));
        assert_eq!(ProviderKind::OpenAi.effort_level("gpt-6-sol", Effort::Off), Some("none"));
        assert_eq!(ProviderKind::OpenAi.effort_level("gpt-6.2-sol", Effort::Max), Some("max"));
        assert_eq!(ProviderKind::OpenAi.effort_level("gpt-5.4", Effort::Max), Some("xhigh"));
    }

    #[test]
    fn resolve_default_and_list_respect_credentials() {
        assert_eq!(resolve_default_model(true, false, None, &[]), "deepseek-flash");
        assert_eq!(resolve_default_model(false, true, None, &[]), "gpt-6.2-sol");
        assert_eq!(resolve_default_model(true, true, Some("gpt-6-sol"), &[]), "gpt-6-sol");
        assert_eq!(resolve_default_model(true, false, Some("gpt-6-sol"), &[]), "deepseek-flash");

        let custom = vec!["custom-oa".to_owned()];
        let list = resolve_model_list(true, true, "qwen3", &custom);
        assert_eq!(list[0], "qwen3");
        assert!(list.contains(&"deepseek-flash".to_owned()));
        assert!(list.contains(&"gpt-6.2-sol".to_owned()));
        assert!(list.contains(&"custom-oa".to_owned()));
    }

    #[test]
    fn build_needs_a_login_for_the_default_model() {
        let cfg = Config { model: "gpt-6.2-sol".into(), ..Config::default() };
        assert!(build(&cfg).err().unwrap().to_string().contains("rdsh login chatgpt"));
        let cfg = Config { model: "deepseek-flash".into(), ..Config::default() };
        assert!(build(&cfg).err().unwrap().to_string().contains("rdsh login"));
        let cfg = Config { api_key: Some("k".into()), ..Config::default() };
        assert!(build(&cfg).is_ok());
    }
}
