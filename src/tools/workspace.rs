//! `workspace`: list and manage remote workspaces across configured providers.

use std::{collections::BTreeMap, sync::Arc};

use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolOutput, opt_str, schema, str_arg};
use crate::{
    llm::{BoxFuture, ToolSpec},
    workspace::{CreateWorkspace, WorkspaceRegistry},
};

pub struct WorkspaceTool {
    registry: Arc<WorkspaceRegistry>,
}

impl WorkspaceTool {
    pub fn new(registry: Arc<WorkspaceRegistry>) -> Self {
        Self { registry }
    }
}

fn parse_options(args: &Value) -> Result<BTreeMap<String, String>, String> {
    let Some(raw) = args.get("options") else {
        return Ok(BTreeMap::new());
    };
    if raw.is_null() {
        return Ok(BTreeMap::new());
    }
    let Some(map) = raw.as_object() else {
        return Err("`options` must be an object mapping strings to strings".into());
    };
    let mut out = BTreeMap::new();
    for (k, v) in map {
        let Some(s) = v.as_str() else {
            return Err(format!("`options.{k}` must be a string"));
        };
        out.insert(k.clone(), s.to_owned());
    }
    Ok(out)
}

impl Tool for WorkspaceTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "workspace".into(),
            description: "List, create, fork, park, or remove workspaces on configured workspace providers."
                .into(),
            parameters: schema(
                json!({
                    "action": {
                        "type": "string",
                        "enum": ["list", "create", "fork", "park", "remove"],
                        "description": "Lifecycle action to perform"
                    },
                    "provider": {
                        "type": "string",
                        "description": "Registered workspace provider name (required for create/fork/park/remove; optional filter for list)"
                    },
                    "id": {
                        "type": "string",
                        "description": "Workspace id (for create, park, remove)"
                    },
                    "src": {
                        "type": "string",
                        "description": "Source workspace id (for fork)"
                    },
                    "dst": {
                        "type": "string",
                        "description": "Destination workspace id (for fork)"
                    },
                    "options": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Optional provider-specific key/value parameters (for create)"
                    }
                }),
                &["action"],
            ),
        }
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        let action = args.get("action").and_then(Value::as_str)?;
        let provider = args.get("provider").and_then(Value::as_str);
        let id = args.get("id").and_then(Value::as_str);
        match action {
            "list" => Some(match provider {
                Some(p) => format!("list {p}"),
                None => "list".into(),
            }),
            "create" | "park" | "remove" => match (provider, id) {
                (Some(p), Some(i)) => Some(format!("{action} {p}/{i}")),
                _ => Some(action.into()),
            },
            "fork" => {
                let src = args.get("src").and_then(Value::as_str);
                let dst = args.get("dst").and_then(Value::as_str);
                match (provider, src, dst) {
                    (Some(p), Some(s), Some(d)) => Some(format!("fork {p}/{s} -> {d}")),
                    _ => Some("fork".into()),
                }
            }
            _ => Some(action.into()),
        }
    }

    fn run<'a>(&'a self, args: Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let action = match str_arg(&args, "action") {
                Ok(a) => a,
                Err(e) => return ToolOutput::err(e),
            };
            match action.as_str() {
                "list" => {
                    let filter = opt_str(&args, "provider");
                    let mut summaries = self.registry.list_all().await;
                    if let Some(p) = &filter {
                        summaries.retain(|s| s.name == *p);
                        if summaries.is_empty() {
                            return ToolOutput::err(format!("unknown workspace provider '{p}'"));
                        }
                    }
                    match serde_json::to_string_pretty(&summaries) {
                        Ok(json) => ToolOutput::ok(json),
                        Err(e) => ToolOutput::err(e),
                    }
                }
                "create" => {
                    let provider = match str_arg(&args, "provider") {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let id = match str_arg(&args, "id") {
                        Ok(i) => i,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let options = match parse_options(&args) {
                        Ok(o) => o,
                        Err(e) => return ToolOutput::err(e),
                    };
                    match self.registry.create(&provider, CreateWorkspace { id, options }).await {
                        Ok(info) => match serde_json::to_string_pretty(&info) {
                            Ok(json) => ToolOutput::ok(json),
                            Err(e) => ToolOutput::err(e),
                        },
                        Err(e) => ToolOutput::err(e),
                    }
                }
                "fork" => {
                    let provider = match str_arg(&args, "provider") {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let src = match str_arg(&args, "src") {
                        Ok(s) => s,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let dst = match str_arg(&args, "dst") {
                        Ok(d) => d,
                        Err(e) => return ToolOutput::err(e),
                    };
                    match self.registry.fork(&provider, &src, &dst).await {
                        Ok(info) => match serde_json::to_string_pretty(&info) {
                            Ok(json) => ToolOutput::ok(json),
                            Err(e) => ToolOutput::err(e),
                        },
                        Err(e) => ToolOutput::err(e),
                    }
                }
                "park" => {
                    let provider = match str_arg(&args, "provider") {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let id = match str_arg(&args, "id") {
                        Ok(i) => i,
                        Err(e) => return ToolOutput::err(e),
                    };
                    ToolOutput::from_result(
                        self.registry
                            .park(&provider, &id)
                            .await
                            .map(|()| format!("Parked {provider}/{id}")),
                    )
                }
                "remove" => {
                    let provider = match str_arg(&args, "provider") {
                        Ok(p) => p,
                        Err(e) => return ToolOutput::err(e),
                    };
                    let id = match str_arg(&args, "id") {
                        Ok(i) => i,
                        Err(e) => return ToolOutput::err(e),
                    };
                    ToolOutput::from_result(
                        self.registry
                            .remove(&provider, &id)
                            .await
                            .map(|()| format!("Removed {provider}/{id}")),
                    )
                }
                other => ToolOutput::err(format!(
                    "unknown workspace action `{other}` (expected list, create, fork, park, or remove)"
                )),
            }
        })
    }
}
