//! rdsh: a coding agent for DeepSeek and OpenAI models, with a browser UI served by `rdsh`.

pub mod agent;
pub mod auth;
pub mod chatgpt;
pub mod cli;
pub mod config;
pub mod decision;
pub mod deepseek;
pub mod diff;
pub mod headless;
pub mod http;
pub mod hub;
pub mod length;
pub mod llm;
pub mod mcp;
pub mod openai;
pub mod prompt;
pub mod providers;
pub mod self_update;
pub mod session;
pub mod sse;
pub mod title;
pub mod tools;
pub mod trace;
pub mod util;
pub mod webview;
pub mod workspace;
