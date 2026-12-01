//! `glob` and `grep`, delegated through an injected `Workspace`.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolOutput, opt_bool, opt_str, schema, str_arg};
use crate::{
    llm::{BoxFuture, ToolSpec},
    workspace::{LocalWorkspace, Workspace},
};

pub struct Glob {
    workspace: Arc<dyn Workspace>,
}

impl Glob {
    pub fn new(workspace: Arc<dyn Workspace>) -> Self {
        Self { workspace }
    }
}

impl Default for Glob {
    fn default() -> Self {
        Self::new(Arc::new(LocalWorkspace))
    }
}

impl Tool for Glob {
    fn guidance(&self) -> Option<&'static str> {
        Some("Use glob — not shell find or ls -R — to discover files by path pattern.")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Find files by glob pattern (e.g. `**/*.rs`, `src/**/mod.rs`), respecting .gitignore. \
                          Results are sorted by modification time, newest first."
                .into(),
            parameters: schema(
                json!({
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "Directory to search (default: working directory)"}
                }),
                &["pattern"],
            ),
        }
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        args.get("pattern").and_then(Value::as_str).map(str::to_owned)
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let pattern = match str_arg(&args, "pattern") {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let path = opt_str(&args, "path");
            ToolOutput::from_result(self.workspace.glob(&ctx.cwd, &pattern, path.as_deref()).await)
        })
    }
}

pub struct Grep {
    workspace: Arc<dyn Workspace>,
}

impl Grep {
    pub fn new(workspace: Arc<dyn Workspace>) -> Self {
        Self { workspace }
    }
}

impl Default for Grep {
    fn default() -> Self {
        Self::new(Arc::new(LocalWorkspace))
    }
}

impl Tool for Grep {
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Use grep — not shell grep or rg — to search file contents. Use read_file on a match when you need surrounding context.",
        )
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a regular expression (Rust regex syntax), respecting \
                          .gitignore. Output lines are `path:line: text`."
                .into(),
            parameters: schema(
                json!({
                    "pattern": {"type": "string"},
                    "path": {"type": "string", "description": "File or directory to search (default: working directory)"},
                    "glob": {"type": "string", "description": "Only search files whose relative path matches this glob"},
                    "case_insensitive": {"type": "boolean"}
                }),
                &["pattern"],
            ),
        }
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        let pat = args.get("pattern").and_then(Value::as_str).unwrap_or("");
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        Some(if path.is_empty() { pat.to_owned() } else { format!("{pat}  in {path}") })
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let pattern = match str_arg(&args, "pattern") {
                Ok(p) => p,
                Err(e) => return ToolOutput::err(e),
            };
            let path = opt_str(&args, "path");
            let filter = opt_str(&args, "glob");
            let ci = opt_bool(&args, "case_insensitive");
            ToolOutput::from_result(
                self.workspace
                    .grep(&ctx.cwd, &pattern, path.as_deref(), filter.as_deref(), ci)
                    .await,
            )
        })
    }
}
