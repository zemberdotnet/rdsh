//! Assembles an agent (provider, tools, subagents, trace) for a new or resumed session.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};

use crate::{
    agent::{Agent, AgentOptions},
    config::{Config, McpServerConfig},
    decision::SystemOne,
    length::LengthRouter,
    llm::Provider,
    mcp::McpManager,
    prompt,
    title::Titler,
    tools::{
        self,
        task::Task,
        web::{Kagi, WebFetch, WebSearch},
    },
    trace::{self, Trace},
    util::new_session_id,
};

pub enum Start<'a> {
    New,
    /// Session id, unique prefix, or `last`.
    Resume(&'a str),
}

pub fn build(
    cfg: &Config,
    cwd: &Path,
    provider: Arc<dyn Provider>,
    start: Start<'_>,
    questions: Option<Arc<tools::ask::Questions>>,
) -> Result<Agent> {
    let mcp = connect_mcp_sync(&cfg.mcp_servers);
    build_inner(cfg, cwd, provider, start, questions, mcp)
}

pub async fn build_async(
    cfg: &Config,
    cwd: &Path,
    provider: Arc<dyn Provider>,
    start: Start<'_>,
    questions: Option<Arc<tools::ask::Questions>>,
) -> Result<Agent> {
    let mcp = if cfg.mcp_servers.values().any(|s| !s.disabled) {
        let manager = McpManager::connect_all(&cfg.mcp_servers).await;
        (!manager.is_empty()).then(|| Arc::new(manager))
    } else {
        None
    };
    build_inner(cfg, cwd, provider, start, questions, mcp)
}

fn connect_mcp_sync(servers: &BTreeMap<String, McpServerConfig>) -> Option<Arc<McpManager>> {
    if servers.values().all(|s| s.disabled) {
        return None;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        eprintln!("rdsh: skipping MCP servers (no active async runtime)");
        return None;
    };
    if handle.runtime_flavor() != tokio::runtime::RuntimeFlavor::MultiThread {
        eprintln!("rdsh: skipping MCP servers in sync session::build on single-threaded runtime");
        return None;
    }
    let servers = servers.clone();
    let manager = tokio::task::block_in_place(|| {
        std::thread::scope(|s| {
            s.spawn(move || handle.block_on(McpManager::connect_all(&servers)))
                .join()
                .ok()
        })
    })?;
    (!manager.is_empty()).then(|| Arc::new(manager))
}

fn build_inner(
    cfg: &Config,
    cwd: &Path,
    provider: Arc<dyn Provider>,
    start: Start<'_>,
    questions: Option<Arc<tools::ask::Questions>>,
    mcp: Option<Arc<McpManager>>,
) -> Result<Agent> {
    let dir = cfg.sessions_dir();
    let effective_cwd = cfg
        .workspace
        .as_ref()
        .and_then(crate::workspace::WorkspaceConfig::default_cwd)
        .unwrap_or(cwd);
    let (session_id, trace, history, turn_model, last_checkpoint) = match start {
        Start::New => {
            let id = new_session_id();
            let t = Trace::create(&dir, &id, provider.model(), effective_cwd, None)?;
            (id, t, None, None, None)
        }
        Start::Resume(query) => {
            let path = trace::find_session(&dir, query)?;
            let loaded = trace::load(&path).with_context(|| format!("loading session {}", path.display()))?;
            let t = Trace::open_append(&path, &loaded.session_id)?;
            // Only a model switched to mid-session (`:model`) outlives the run; otherwise the
            // session follows the configured model.
            let switched = loaded.turn_model.filter(|m| *m != loaded.model);
            (loaded.session_id, t, Some(loaded.messages), switched, loaded.last_checkpoint)
        }
    };
    let bash_timeout = Duration::from_secs(cfg.bash_timeout_secs);
    let workspace = crate::workspace::build(
        cfg.workspace.as_ref(),
        &cfg.ssh_program,
        last_checkpoint,
    );
    let mut base = tools::builtin_with_workspace(workspace.clone());
    if let Some(key) = &cfg.kagi_api_key {
        let kagi = Kagi::new(key.clone(), cfg.kagi_base_url.clone().unwrap_or_else(|| tools::web::DEFAULT_BASE_URL.into()))?;
        base.add(Arc::new(WebSearch(kagi.clone())));
        base.add(Arc::new(WebFetch(kagi)));
    }
    if let Some(manager) = mcp {
        tools::mcp::register(&mut base, manager);
    }
    let base = Arc::new(base);
    let mut registry = (*base).clone();
    registry.add(Arc::new(Task::new(
        provider.clone(),
        base,
        cfg.subagent_max_steps,
        bash_timeout,
        cfg.max_tool_output_chars,
        Some(dir),
        session_id.clone(),
    )));
    let local_jobs = if workspace.is_remote() {
        registry.add(Arc::new(tools::bash::Bash::with_workspace(workspace.clone(), true)));
        registry.add(Arc::new(tools::jobs::JobOutput::with_workspace(workspace.clone())));
        registry.add(Arc::new(tools::jobs::JobKill::with_workspace(workspace.clone())));
        None
    } else {
        let jobs = tools::jobs::Jobs::new(std::env::temp_dir().join("rdsh-jobs").join(&session_id));
        registry.add(Arc::new(tools::bash::Bash::with_jobs(jobs.clone())));
        registry.add(Arc::new(tools::jobs::JobOutput::new(jobs.clone())));
        registry.add(Arc::new(tools::jobs::JobKill::new(jobs.clone())));
        Some(jobs)
    };
    if let Some(q) = &questions {
        registry.add(Arc::new(tools::ask::AskTool::new(q.clone())));
    }
    let system_prompt = prompt::main(provider.model(), &registry);
    let provider_for_titles = provider.clone();
    let length = match cfg.length_routing {
        true => SystemOne::from_config(cfg)?.map(|d| Arc::new(LengthRouter::new(Arc::new(d)))),
        false => None,
    };
    let opts = AgentOptions {
        provider,
        tools: Arc::new(registry),
        system_prompt,
        max_steps: cfg.max_steps,
        cwd: effective_cwd.to_owned(),
        bash_timeout,
        max_tool_output: cfg.max_tool_output_chars,
        trace: Some(trace),
        length,
        titler: cfg.session_titles.then(|| Arc::new(Titler::new(provider_for_titles.clone()))),
    };
    let mut agent = match history {
        Some(h) => Agent::resume(opts, h),
        None => Agent::new(opts),
    };
    agent.model = turn_model;
    agent.enable_workspace(workspace);
    if let Some(jobs) = local_jobs {
        agent.enable_jobs(jobs);
    }
    if let Some(q) = questions {
        agent.set_questions(q);
    }
    Ok(agent)
}
