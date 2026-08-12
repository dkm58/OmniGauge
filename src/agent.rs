//! Rig agent construction and intent classification.
//!
//! Two agents are built from the same OpenAI client:
//!  * `chat_agent`  – plain conversation, **no tools attached**, so the model
//!    can never invoke tools on a casual message.
//!  * `coding_agent` – the full tool set (see `tools.rs`).
//!
//! A cheap keyword/path heuristic (`is_coding_task`) decides which agent
//! handles a message, which is what keeps the bot from calling tools on every
//! message (the spec's intent-classification requirement). No LLM round-trip is
//! spent on classification.

use anyhow::Context;

use rig_agent::prelude::*;
use rig_agent::AgentBuilder;
use rig_core::providers::openai;
use rig_core::providers::openai::responses_api::ResponsesCompletionModel;

use crate::tools::{ApplyPatch, DeleteFile, ListDirectory, ReadFile, RunShell, SearchCode, WriteFile};

/// Concrete OpenAI Responses-API model type (defaults to `reqwest::Client`).
/// Naming it lets us pass `Agent<AgentM>` around without generics.
pub type AgentM = ResponsesCompletionModel;

/// Model used for both agents. Cheap, fast, tool-capable.
pub const MODEL: &str = "gpt-5-mini";

const CHAT_PREAMBLE: &str = "\
You are ClawRig, a friendly and concise personal assistant.
Answer directly and conversationally. You have no tools, so never pretend to
read files, run commands or modify anything. Keep replies short (a few
sentences) unless the user asks for detail.";

const CODING_PREAMBLE: &str = "\
You are ClawRig, a careful coding agent working in the user's repository
(working directory: repository root).

Rules:
- Use the tools to inspect and modify the actual files. Never claim you changed
  something unless a tool reported success.
- Read files before editing them. Prefer apply_patch or write_file over shell
  redirection.
- run_shell is for short, read-only commands (git status, ls, cargo check,
  cargo test). Never run destructive commands (rm -rf, git push, git reset,
  formatting disks, network scans) unless the user explicitly asked for it.
- Be concise: summarize results instead of repeating large tool outputs.
- When the user pastes an error, investigate with tools, explain the cause in
  one or two sentences, and apply the fix when asked.";

/// Build the chat agent and the coding agent. Fails if `OPENAI_API_KEY` is
/// missing (or invalid), which main.rs reports as "LLM disabled".
pub fn build_agents() -> anyhow::Result<(Agent<AgentM>, Agent<AgentM>)> {
    let client = openai::Client::from_env().context(
        "OPENAI_API_KEY is not set or the OpenAI client could not be built",
    )?;
    let model = client.completion_model(MODEL);

    let chat_agent = AgentBuilder::new(model.clone())
        .preamble(CHAT_PREAMBLE)
        .temperature(0.7)
        .max_tokens(1024)
        .build();

    let coding_agent = AgentBuilder::new(model)
        .preamble(CODING_PREAMBLE)
        .temperature(0.2)
        .max_tokens(4096)
        .default_max_turns(12)
        .tool(ReadFile)
        .tool(WriteFile)
        .tool(DeleteFile)
        .tool(ListDirectory)
        .tool(SearchCode)
        .tool(RunShell)
        .tool(ApplyPatch)
        .build();

    Ok((chat_agent, coding_agent))
}

/// Heuristic intent classification: is this message asking for a coding
/// action (file/tool work) or is it ordinary chat?
///
/// A message is classified as a coding task when an action verb co-occurs with
/// code evidence (path separator, file extension, or a code-related word), or
/// when it is a bare command such as `cat`/`ls`/`grep`. This keeps the bot
/// conversational ("run 5km this evening" → chat) while still catching "run
/// cargo test", "read src/main.rs", "fix the bug", etc.
pub fn is_coding_task(text: &str) -> bool {
    let t = text.to_lowercase();

    let verbs = [
        "read ", "write ", "create ", "edit ", "modify ", "update ", "change ",
        "delete ", "remove ", "list ", "search ", "find ", "run ", "execute ",
        "compile ", "build ", "test ", "fix ", "debug ", "refactor ", "rename ",
        "move ", "apply ", "show ", "open ", "check ", "look at ", "inspect ",
        "add ", "append ", "print ", "explain this code", "explain the code",
    ];
    let has_verb = verbs.iter().any(|v| t.contains(v));

    let extensions = [
        ".rs", ".toml", ".py", ".js", ".ts", ".go", ".json", ".md", ".sh",
        ".yml", ".yaml", ".c", ".h", ".cpp", ".html", ".css", ".sql",
    ];
    let has_extension = extensions.iter().any(|e| t.contains(e));
    let has_path = t.contains('/') || t.contains('\\');

    let code_words = [
        "file", "files", "code", "command", "script", "function", "directory",
        "folder", "project", "repo", "binary", "cargo", "git ", "rustc",
        "compile error", "stack trace", "the bug", "this bug", "error",
        "patch", "diff ", "tests", "dependency", "module", "import",
    ];
    let has_code_word = code_words.iter().any(|w| t.contains(w));

    let bare_command = ["cat ", "ls ", "grep ", "rg ", "head ", "tail ", "wc "]
        .iter()
        .any(|c| t.starts_with(c) || t.contains(&format!(" {c}")));

    let starts_with_cmd = t.starts_with("/ask")
        || t.starts_with("/run")
        || t.starts_with("/files");

    bare_command
        || starts_with_cmd
        || (has_verb && (has_path || has_extension || has_code_word))
        || (has_path && has_code_word)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_coding_tasks() {
        for msg in [
            "read src/main.rs and tell me what it does",
            "fix the bug in cargo build",
            "run cargo test",
            "search for TODO in the project",
            "write a function to parse the config",
            "ls /tmp",
            "apply this patch: --- a/x",
            "why does this compile error happen",
        ] {
            assert!(is_coding_task(msg), "expected coding task: {msg}");
        }
    }

    #[test]
    fn classifies_chat_messages() {
        for msg in [
            "hello!",
            "how are you today?",
            "run 5km this evening with me",
            "what do you think about rust?",
            "tell me a joke",
            "book a meeting for tomorrow",
        ] {
            assert!(!is_coding_task(msg), "expected chat message: {msg}");
        }
    }
}
