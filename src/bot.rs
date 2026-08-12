//! Telegram bot: manual long polling with teloxide.
//!
//! We poll `getUpdates` directly instead of using the dispatching framework to
//! keep the dependency surface tiny. Each text message is handled on its own
//! task; LLM replies stream into the chat through progressive message edits
//! (up to 4000 chars, tool output truncated), which is the "stream where
//! possible" behavior the spec asks for.
//!
//! Commands:
//!   /start            – welcome + help
//!   /help             – list of commands
//!   /ask <prompt>     – agent prompt (intent-classified: chat vs coding)
//!   /run <command>    – run a shell command (10s timeout, 16 KiB cap)
//!   /files [path]     – list a directory, or show a file's head
//!   anything else     – treated as /ask

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use rig_agent::agent::PromptResponse;
use rig_agent::prelude::*;
use rig_agent::Agent;
use rig_core::completion::Message as RigMessage;
use rig_core::streaming::StreamedAssistantContent;
use teloxide::prelude::*;
use teloxide::types::{ChatAction, MessageId, UpdateKind};

use crate::agent::{is_coding_task, AgentM};
use crate::state::SharedState;
use crate::tools::{run_shell_cmd, truncate};

const MAX_REPLY: usize = 4000; // Telegram limit is 4096; spec says 4000
const STREAM_EDIT_CHARS: usize = 90; // re-edit the message after this many new chars

const HELP: &str = "\
🤖 ClawRig — a minimal Rust coding agent.

Commands:
/ask <prompt>  — ask the agent (chat or coding task, detected automatically)
/run <cmd>     — run a shell command (10s timeout, 16 KiB output cap)
/files [path]  — list a directory or show a file's head
/help          — this help

Tips:
• \"fix the bug in src/main.rs\" → coding agent with tools
• \"hello!\" → plain chat, no tools
• Tool and agent activity is visible on the web UI.";

/// Run the polling loop forever. Only returns on unrecoverable API errors
/// (per-iteration errors are logged and retried).
pub async fn run(
    state: Arc<SharedState>,
    token: String,
    agents: Option<(Agent<AgentM>, Agent<AgentM>)>,
) -> anyhow::Result<()> {
    let bot = Bot::new(token);

    match bot.get_me().await {
        Ok(me) => {
            let username = me.username().unwrap_or("?");
            state.log(format!("Telegram bot @{username} connected"));
        }
        Err(e) => {
            state.errors.fetch_add(1);
            state.log(format!("getMe failed (bad token?): {e}"));
            return Err(anyhow::anyhow!("telegram getMe failed: {e}"));
        }
    }

    let mut offset: i32 = 0;
    loop {
        let updates = match bot.get_updates().offset(offset).limit(50).timeout(50).await {
            Ok(u) => u,
            Err(e) => {
                state.errors.fetch_add(1);
                state.log(format!("getUpdates error: {e}"));
                tokio::time::sleep(Duration::from_secs(3)).await;
                continue;
            }
        };

        for update in updates {
            offset = offset.max(update.id.as_offset());
            if let UpdateKind::Message(msg) = update.kind {
                if let Some(text) = msg.text() {
                    let chat_id = msg.chat.id;
                    let text = text.to_string();
                    let state = state.clone();
                    let bot = bot.clone();
                    let agents = agents.clone();
                    tokio::spawn(async move {
                        handle_message(state, bot, agents, chat_id, text).await;
                    });
                }
            }
        }
    }
}

async fn handle_message(
    state: Arc<SharedState>,
    bot: Bot,
    agents: Option<(Agent<AgentM>, Agent<AgentM>)>,
    chat_id: teloxide::types::ChatId,
    text: String,
) {
    state.messages.fetch_add(1);
    let _ = bot.send_chat_action(chat_id, ChatAction::Typing).await;

    let trimmed = text.trim();
    let lower = trimmed.to_lowercase();

    let command = if lower == "/start" || lower.starts_with("/start ") {
        Command::Help
    } else if lower == "/help" || lower.starts_with("/help ") {
        Command::Help
    } else if let Some(rest) = trimmed.strip_prefix("/run") {
        Command::Run(rest.trim().to_string())
    } else if let Some(rest) = trimmed.strip_prefix("/files") {
        Command::Files(rest.trim().to_string())
    } else if let Some(rest) = trimmed.strip_prefix("/ask") {
        Command::Ask(rest.trim().to_string())
    } else {
        Command::Ask(trimmed.to_string())
    };

    let result = match command {
        Command::Help => {
            let _ = bot.send_message(chat_id, HELP).await;
            Ok(())
        }
        Command::Run(cmd) => {
            if cmd.is_empty() {
                let _ = bot.send_message(chat_id, "Usage: /run <shell command>").await;
                return;
            }
            state.log(format!("🧪 /run: {cmd}"));
            let out = run_shell_cmd(&cmd).await;
            let _ = bot.send_message(chat_id, truncate(&out, MAX_REPLY)).await;
            Ok(())
        }
        Command::Files(path) => {
            let out = files_reply(&path).await;
            let _ = bot.send_message(chat_id, truncate(&out, MAX_REPLY)).await;
            Ok(())
        }
        Command::Ask(prompt) => {
            let prompt = if prompt.is_empty() {
                let _ = bot.send_message(chat_id, "Usage: /ask <prompt>").await;
                return;
            } else {
                prompt
            };
            match &agents {
                Some((chat_agent, coding_agent)) => {
                    ask(&state, &bot, chat_id, &prompt, chat_agent, coding_agent).await
                }
                None => {
                    let _ = bot
                        .send_message(
                            chat_id,
                            "⚠️ The LLM is not configured: OPENAI_API_KEY is not set. \
                             /run and /files still work.",
                        )
                        .await;
                    Ok(())
                }
            }
        }
    };

    if let Err(e) = result {
        state.errors.fetch_add(1);
        state.log(format!("handler error: {e}"));
    }
}

enum Command {
    Help,
    Run(String),
    Files(String),
    Ask(String),
}

/// The /ask flow: classify → stream the model reply into progressive message
/// edits → record the turn in history.
async fn ask(
    state: &Arc<SharedState>,
    bot: &Bot,
    chat_id: teloxide::types::ChatId,
    prompt: &str,
    chat_agent: &Agent<AgentM>,
    coding_agent: &Agent<AgentM>,
) -> anyhow::Result<()> {
    let coding = is_coding_task(prompt);
    let agent = if coding { coding_agent } else { chat_agent };
    state.log(format!(
        "🧠 {}: {}",
        if coding { "coding" } else { "chat" },
        prompt.chars().take(120).collect::<String>()
    ));

    // Placeholder message that gets progressively edited.
    let placeholder = bot.send_message(chat_id, "⏳ thinking…").await;
    let msg_id: MessageId = match placeholder {
        Ok(m) => m.id,
        Err(e) => {
            state.errors.fetch_add(1);
            state.log(format!("send placeholder failed: {e}"));
            return Ok(());
        }
    };

    // Load last-20 history for this chat (persisted via SQLite when configured).
    let history: Vec<RigMessage> = state
        .history_for(chat_id.0)
        .iter()
        .map(|m| match m.role.as_str() {
            "user" => RigMessage::user(&m.content),
            _ => RigMessage::assistant(&m.content),
        })
        .collect();

    let stream = match agent
        .stream_prompt(prompt)
        .history(history)
        .max_turns(12)
        .await
    {
        Ok(s) => s,
        Err(e) => {
            state.errors.fetch_add(1);
            state.log(format!("stream request failed: {e}"));
            let _ = bot
                .edit_message_text(
                    chat_id,
                    msg_id,
                    format!("⚠️ LLM request failed: {e}"),
                )
                .await;
            return Ok(());
        }
    };
    state.llm_calls.fetch_add(1);

    let mut acc = String::new();
    let mut since_edit = 0usize;
    let mut final_resp: Option<PromptResponse> = None;

    let mut stream = stream;
    while let Some(item) = stream.next().await {
        match item {
            Ok(MultiTurnStreamItem::StreamAssistantItem(content)) => {
                if let StreamedAssistantContent::Text(t) = content {
                    acc.push_str(&t.text);
                }
            }
            Ok(MultiTurnStreamItem::ToolExecutionCommitted { tool_call, .. }) => {
                state.tool_calls.fetch_add(1);
                state.log(format!("🛠 tool: {}", tool_call.function.name));
            }
            Ok(MultiTurnStreamItem::FinalResponse(resp)) => {
                final_resp = Some(resp);
            }
            Ok(_) => {}
            Err(e) => {
                state.errors.fetch_add(1);
                state.log(format!("stream error: {e}"));
            }
        }

        if acc.len().saturating_sub(since_edit) >= STREAM_EDIT_CHARS {
            since_edit = acc.len();
            let _ = bot
                .edit_message_text(chat_id, msg_id, truncate(&acc, MAX_REPLY))
                .await;
        }
    }

    if acc.is_empty() {
        if let Some(resp) = &final_resp {
            acc = resp.output.clone();
        }
    }
    if acc.is_empty() {
        acc = "_(no response)_".to_string();
    }

    let reply = truncate(&acc, MAX_REPLY);
    let _ = bot.edit_message_text(chat_id, msg_id, &reply).await;

    // Record the turn in history (user + assistant), trimmed to 20 messages.
    state.push_history(chat_id.0, "user", prompt);
    state.push_history(chat_id.0, "assistant", &reply);

    Ok(())
}

/// `/files [path]`: list a directory, or show the head of a file.
async fn files_reply(path: &str) -> String {
    let p = if path.is_empty() { "." } else { path };
    let meta = match tokio::fs::metadata(p).await {
        Ok(m) => m,
        Err(e) => return format!("cannot access {p}: {e}"),
    };
    if meta.is_dir() {
        let mut entries = match tokio::fs::read_dir(p).await {
            Ok(e) => e,
            Err(e) => return format!("cannot read dir {p}: {e}"),
        };
        let mut names = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            let suffix = if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                "/"
            } else {
                ""
            };
            names.push(format!("{name}{suffix}"));
        }
        names.sort();
        let mut out = format!("📂 {p}\n");
        for n in names {
            out.push_str(&n);
            out.push('\n');
        }
        truncate(&out, MAX_REPLY)
    } else {
        match tokio::fs::read_to_string(p).await {
            Ok(content) => format!("📄 {p}\n\n{}", truncate(&content, 12 * 1024)),
            Err(e) => format!("cannot read {p}: {e}"),
        }
    }
}
