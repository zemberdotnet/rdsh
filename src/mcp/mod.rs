//! MCP server lifecycle manager, tool catalog, and Code-Mode-ready call dispatch.

pub mod client;
pub mod transport;

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use anyhow::{Result, anyhow};
use futures_util::future::join_all;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    config::{McpMode, McpServerConfig},
    tools::ToolOutput,
};
use client::{DEFAULT_CALL_TIMEOUT, DEFAULT_INIT_TIMEOUT, McpClient};
use transport::StdioTransport;

/// Cached metadata for one tool exposed by a connected MCP server.
#[derive(Debug, Clone, PartialEq)]
pub struct McpToolEntry {
    pub server: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct ConnectedServer {
    client: Arc<McpClient>,
    mode: McpMode,
    timeout: Duration,
}

/// Owns connected MCP clients and their cached tool catalog.
///
/// Designed to back both direct tool registration (`McpMode::Tools`) and future
/// Code Mode discovery/execution (`search_tools` / `call_tool`).
#[derive(Default)]
pub struct McpManager {
    servers: BTreeMap<String, ConnectedServer>,
    tools: Vec<McpToolEntry>,
    errors: BTreeMap<String, String>,
}

impl McpManager {
    /// Connects to all enabled MCP servers concurrently, best-effort per server.
    ///
    /// A failing server is logged and recorded in `errors()` without failing startup.
    pub async fn connect_all(configs: &BTreeMap<String, McpServerConfig>) -> Self {
        let mut manager = Self::default();
        let enabled: Vec<(&String, &McpServerConfig)> = configs
            .iter()
            .filter(|(_, cfg)| !cfg.disabled)
            .collect();

        let results = join_all(enabled.into_iter().map(|(name, cfg)| async move {
            if cfg.mode == McpMode::Code {
                eprintln!(
                    "rdsh: mcp server `{name}` is configured with mode `code` (reserved for future Code Mode; exposing tools directly)"
                );
            }
            let res = connect_one(cfg).await;
            (name.clone(), cfg.mode, cfg.timeout_secs, res)
        }))
        .await;

        for (name, mode, timeout_secs, outcome) in results {
            match outcome {
                Ok((client, specs)) => {
                    let timeout = timeout_secs.map(Duration::from_secs).unwrap_or(DEFAULT_CALL_TIMEOUT);
                    for spec in specs {
                        manager.tools.push(McpToolEntry {
                            server: name.clone(),
                            name: spec.name,
                            description: spec.description,
                            input_schema: spec.input_schema,
                        });
                    }
                    manager.servers.insert(
                        name,
                        ConnectedServer { client: Arc::new(client), mode, timeout },
                    );
                }
                Err(err) => {
                    let msg = format!("{err:#}");
                    eprintln!("rdsh: mcp server `{name}` failed to connect: {msg}");
                    manager.errors.insert(name, msg);
                }
            }
        }
        manager
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn server_names(&self) -> impl Iterator<Item = &str> {
        self.servers.keys().map(String::as_str)
    }

    pub fn server_mode(&self, server: &str) -> Option<McpMode> {
        self.servers.get(server).map(|s| s.mode)
    }

    /// Startup errors per server name for servers that failed to connect.
    pub fn errors(&self) -> &BTreeMap<String, String> {
        &self.errors
    }

    pub fn list_tools(&self) -> &[McpToolEntry] {
        &self.tools
    }

    /// Case-insensitive multi-term search across server name, tool name, and description.
    /// Prepared for future `mcp_discover` Code Mode tooling.
    pub fn search_tools(&self, query: &str) -> Vec<&McpToolEntry> {
        let terms: Vec<String> = query
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        if terms.is_empty() {
            return self.tools.iter().collect();
        }
        self.tools
            .iter()
            .filter(|entry| {
                let haystack = format!(
                    "{} {} {}",
                    entry.server.to_ascii_lowercase(),
                    entry.name.to_ascii_lowercase(),
                    entry.description.to_ascii_lowercase()
                );
                terms.iter().all(|term| haystack.contains(term))
            })
            .collect()
    }

    /// Calls a tool on a specific connected server.
    /// Prepared for both `McpTool` and future `mcp_code` execution bridges.
    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        args: Value,
        timeout: Option<Duration>,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        let connected = self
            .servers
            .get(server)
            .ok_or_else(|| anyhow!("MCP server `{server}` is not connected"))?;
        let effective_timeout = timeout.unwrap_or(connected.timeout);
        connected.client.call_tool(tool, args, effective_timeout, cancel).await
    }

    pub async fn close_all(&self) {
        join_all(self.servers.values().map(|s| s.client.close())).await;
    }
}

async fn connect_one(cfg: &McpServerConfig) -> Result<(McpClient, Vec<client::McpToolSpec>)> {
    let transport = StdioTransport::spawn(&cfg.command, &cfg.args, &cfg.env)?;
    let client = McpClient::new(Box::new(transport));
    let init_timeout = cfg
        .timeout_secs
        .map(Duration::from_secs)
        .map(|d| d.min(DEFAULT_INIT_TIMEOUT))
        .unwrap_or(DEFAULT_INIT_TIMEOUT);
    if let Err(e) = client.initialize(init_timeout).await {
        client.close().await;
        return Err(e);
    }
    let tools = match client.list_tools(init_timeout).await {
        Ok(tools) => tools,
        Err(e) => {
            client.close().await;
            return Err(e);
        }
    };
    Ok((client, tools))
}
