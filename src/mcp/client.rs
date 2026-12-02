//! Protocol-level MCP v1 client (`initialize`, `tools/list`, `tools/call`).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::transport::McpTransport;
use crate::tools::ToolOutput;

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const DEFAULT_INIT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);

const MAX_LIST_PAGES: usize = 100;

#[derive(Debug, Clone, PartialEq)]
pub struct McpToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub name: String,
    pub version: Option<String>,
    pub protocol_version: String,
}

pub struct McpClient {
    transport: Box<dyn McpTransport>,
}

impl McpClient {
    pub fn new(transport: Box<dyn McpTransport>) -> Self {
        Self { transport }
    }

    /// Performs the MCP `initialize` handshake and sends `notifications/initialized`.
    pub async fn initialize(&self, timeout: Duration) -> Result<ServerInfo> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "rdsh",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let result = self
            .transport
            .request("initialize", Some(params), timeout, CancellationToken::new())
            .await
            .context("MCP initialize failed")?;

        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(PROTOCOL_VERSION)
            .to_owned();
        let server_info = result.get("serverInfo");
        let name = server_info
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();
        let version = server_info
            .and_then(|s| s.get("version"))
            .and_then(Value::as_str)
            .map(str::to_owned);

        self.transport
            .notify("notifications/initialized", None)
            .await
            .context("sending MCP notifications/initialized")?;

        Ok(ServerInfo { name, version, protocol_version })
    }

    /// Fetches all tools from the server, following `nextCursor` pagination.
    pub async fn list_tools(&self, timeout: Duration) -> Result<Vec<McpToolSpec>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_LIST_PAGES {
            let params = cursor.as_ref().map(|c| json!({ "cursor": c }));
            let result = self
                .transport
                .request("tools/list", params, timeout, CancellationToken::new())
                .await
                .context("MCP tools/list failed")?;

            let page = result
                .get("tools")
                .and_then(Value::as_array)
                .context("MCP tools/list response missing `tools` array")?;

            for item in page {
                let Some(name) = item.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let input_schema = item
                    .get("inputSchema")
                    .cloned()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                tools.push(McpToolSpec { name: name.to_owned(), description, input_schema });
            }

            let next = result
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);

            match next {
                Some(c) if cursor.as_deref() != Some(c.as_str()) => cursor = Some(c),
                Some(_) => bail!("MCP tools/list returned a repeated cursor"),
                None => return Ok(tools),
            }
        }
        bail!("MCP tools/list exceeded {MAX_LIST_PAGES} pages")
    }

    /// Calls a tool and converts the MCP response into a `ToolOutput`.
    pub async fn call_tool(
        &self,
        name: &str,
        args: Value,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        let arguments = match args {
            Value::Null => json!({}),
            Value::Object(_) => args,
            other => bail!("MCP tool `{name}` arguments must be a JSON object, got {other}"),
        };
        let params = json!({
            "name": name,
            "arguments": arguments,
        });
        let result = self.transport.request("tools/call", Some(params), timeout, cancel).await?;
        Ok(format_call_result(&result))
    }

    pub async fn close(&self) {
        self.transport.close().await;
    }
}

fn format_call_result(result: &Value) -> ToolOutput {
    let is_error = result.get("isError").and_then(Value::as_bool).unwrap_or(false);
    let mut parts = Vec::new();

    if let Some(items) = result.get("content").and_then(Value::as_array) {
        for item in items {
            let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "text" => {
                    if let Some(text) = item.get("text").and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    }
                }
                "image" | "audio" => {
                    let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("unknown");
                    parts.push(format!("[{kind}: {mime}]"));
                }
                "resource" => {
                    let res = item.get("resource");
                    if let Some(text) = res.and_then(|r| r.get("text")).and_then(Value::as_str) {
                        parts.push(text.to_owned());
                    } else {
                        let uri = res.and_then(|r| r.get("uri")).and_then(Value::as_str).unwrap_or("unknown");
                        parts.push(format!("[resource: {uri}]"));
                    }
                }
                _ => parts.push(item.to_string()),
            }
        }
    }

    let mut content = parts.join("\n");
    if content.is_empty()
        && let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null())
    {
        content = serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
    }
    if content.is_empty() && is_error {
        content = "MCP tool returned an error".into();
    }

    ToolOutput { content, is_error, edit_line: None, subagent_session: None }
}
