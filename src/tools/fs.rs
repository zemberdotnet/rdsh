//! `read_file`, `write_file` and `edit_file`, delegated through an injected `Workspace`.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolOutput, opt_bool, opt_u64, schema, str_arg};
use crate::{
    llm::{BoxFuture, ToolSpec},
    workspace::{LocalWorkspace, Workspace},
};

pub struct ReadFile {
    workspace: Arc<dyn Workspace>,
}

impl ReadFile {
    pub fn new(workspace: Arc<dyn Workspace>) -> Self {
        Self { workspace }
    }
}

impl Default for ReadFile {
    fn default() -> Self {
        Self::new(Arc::new(LocalWorkspace))
    }
}

impl Tool for ReadFile {
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Use read_file — not shell commands like cat, sed, head, or tail — to inspect text files. Use offset and limit to read a line range or continue a large file.",
        )
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file with line numbers (`   12\\tline`). Reading a directory lists it. \
                          Use offset/limit for large files."
                .into(),
            parameters: schema(
                json!({
                    "path": {"type": "string", "description": "File path, absolute or relative to the working directory"},
                    "offset": {"type": "integer", "description": "1-based first line to read (default 1)"},
                    "limit": {"type": "integer", "description": "Maximum lines to read (default 2000)"}
                }),
                &["path"],
            ),
        }
    }

    fn parallel_safe(&self) -> bool {
        true
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        args.get("path").and_then(Value::as_str).map(str::to_owned)
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let res = async {
                let raw = str_arg(&args, "path")?;
                let offset = opt_u64(&args, "offset")?;
                let limit = opt_u64(&args, "limit")?;
                self.workspace.read_file(&ctx.cwd, &raw, offset, limit).await
            }
            .await;
            ToolOutput::from_result(res)
        })
    }
}

pub struct WriteFile {
    workspace: Arc<dyn Workspace>,
}

impl WriteFile {
    pub fn new(workspace: Arc<dyn Workspace>) -> Self {
        Self { workspace }
    }
}

impl Default for WriteFile {
    fn default() -> Self {
        Self::new(Arc::new(LocalWorkspace))
    }
}

impl Tool for WriteFile {
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Read an existing file before overwriting it with write_file, and prefer edit_file for targeted changes.",
        )
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "Create or overwrite a file with the given content. Parent directories are created.".into(),
            parameters: schema(
                json!({
                    "path": {"type": "string"},
                    "content": {"type": "string", "description": "Complete new file content"}
                }),
                &["path", "content"],
            ),
        }
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        args.get("path").and_then(Value::as_str).map(str::to_owned)
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            ToolOutput::from_result(async {
                let raw = str_arg(&args, "path")?;
                let content = str_arg(&args, "content")?;
                self.workspace.write_file(&ctx.cwd, &raw, &content).await
            }
            .await)
        })
    }
}

pub struct EditFile {
    workspace: Arc<dyn Workspace>,
}

impl EditFile {
    pub fn new(workspace: Arc<dyn Workspace>) -> Self {
        Self { workspace }
    }
}

impl Default for EditFile {
    fn default() -> Self {
        Self::new(Arc::new(LocalWorkspace))
    }
}

impl Tool for EditFile {
    fn guidance(&self) -> Option<&'static str> {
        Some(
            "Change files only with edit_file or write_file — never with sed -i, perl -pi, awk, or scripts that edit by line number. Read a file before editing it unless you just created or edited it in this session, and include enough surrounding lines in old_string to match one place.",
        )
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace an exact string in a file. `old_string` must match exactly once unless \
                          `replace_all` is true; include surrounding lines to make it unique. Read the file first."
                .into(),
            parameters: schema(
                json!({
                    "path": {"type": "string"},
                    "old_string": {"type": "string", "description": "Exact text to replace (whitespace-sensitive)"},
                    "new_string": {"type": "string", "description": "Replacement text"},
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence (default false)"}
                }),
                &["path", "old_string", "new_string"],
            ),
        }
    }

    fn summarize(&self, args: &Value) -> Option<String> {
        args.get("path").and_then(Value::as_str).map(str::to_owned)
    }

    fn run<'a>(&'a self, args: Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let res = async {
                let raw = str_arg(&args, "path")?;
                let old = str_arg(&args, "old_string")?;
                let new = str_arg(&args, "new_string")?;
                let all = opt_bool(&args, "replace_all");
                self.workspace.edit_file(&ctx.cwd, &raw, &old, &new, all).await
            }
            .await;
            match res {
                Ok((msg, Some(line))) => ToolOutput::ok(msg).with_edit_line(line),
                Ok((msg, None)) => ToolOutput::ok(msg),
                Err(e) => ToolOutput::err(e),
            }
        })
    }
}
