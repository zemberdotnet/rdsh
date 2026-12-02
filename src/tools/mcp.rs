//! Thin `Tool` adapter exposing connected MCP server tools in `rdsh`'s `Registry`.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Registry, Tool, ToolCtx, ToolOutput};
use crate::{
    llm::{BoxFuture, ToolSpec},
    mcp::{McpManager, McpToolEntry},
};

/// Formats `mcp__<server>__<tool>` sanitized to `[a-zA-Z0-9_-]`.
pub fn sanitize_tool_name(server: &str, tool: &str) -> String {
    let clean = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect()
    };
    format!("mcp__{}__{}", clean(server), clean(tool))
}

pub struct McpTool {
    manager: Arc<McpManager>,
    server: String,
    tool_name: String,
    registered_name: String,
    description: String,
    parameters: Value,
}

impl McpTool {
    pub fn new(manager: Arc<McpManager>, entry: &McpToolEntry) -> Self {
        let registered_name = sanitize_tool_name(&entry.server, &entry.name);
        let description = if entry.description.trim().is_empty() {
            format!("MCP tool `{}` on server `{}`", entry.name, entry.server)
        } else {
            entry.description.clone()
        };
        let parameters = normalize_schema(&entry.input_schema);
        Self {
            manager,
            server: entry.server.clone(),
            tool_name: entry.name.clone(),
            registered_name,
            description,
            parameters,
        }
    }
}

impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.registered_name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        }
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        if args.as_object().is_some_and(|m| m.is_empty()) {
            return Some(String::new());
        }
        None
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self
                .manager
                .call_tool(&self.server, &self.tool_name, args, None, ctx.cancel.clone())
                .await
            {
                Ok(output) => output,
                Err(err) => ToolOutput::err(format!("MCP `{}/{}`: {err:#}", self.server, self.tool_name)),
            }
        })
    }
}

/// Registers every cached tool in `manager` into `registry`.
pub fn register(registry: &mut Registry, manager: Arc<McpManager>) {
    for entry in manager.list_tools() {
        registry.add(Arc::new(McpTool::new(manager.clone(), entry)));
    }
}

fn normalize_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) => {
            let mut obj = map.clone();
            if !obj.contains_key("type") {
                obj.insert("type".into(), Value::String("object".into()));
            }
            if !obj.contains_key("properties") {
                obj.insert("properties".into(), json!({}));
            }
            Value::Object(obj)
        }
        _ => json!({ "type": "object", "properties": {} }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_name_sanitization() {
        assert_eq!(sanitize_tool_name("fs-srv", "read_file"), "mcp__fs-srv__read_file");
        assert_eq!(sanitize_tool_name("my.srv/1", "tool:v2 beta"), "mcp__my_srv_1__tool_v2_beta");
    }

    #[test]
    fn schema_normalization_fills_object_defaults() {
        assert_eq!(normalize_schema(&Value::Null), json!({"type": "object", "properties": {}}));
        assert_eq!(
            normalize_schema(&json!({"additionalProperties": false})),
            json!({"additionalProperties": false, "type": "object", "properties": {}})
        );
    }
}
