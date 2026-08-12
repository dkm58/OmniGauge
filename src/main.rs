//! ClawRig — a minimal Rust coding agent.
//!
//! One process: an axum web UI, a teloxide Telegram bot, and a Rig agent
//! runtime with coding tools. Runs on a single-threaded Tokio runtime to stay
//! comfortably inside a 512 MB budget (see `Cargo.toml` release profile).

mod agent;
mod bot;
mod config;
mod state;
mod tools;
mod web;

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load .env if present (optional; Render injects env vars directly).
    let _ = dotenvy::dotenv();

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    let config = config::Config::from_env();
    let state = state::SharedState::new(config.clone());

    state.log(format!("ClawRig v{} starting", env!("CARGO_PKG_VERSION")));
    state.log(format!("web UI: http://{}", config.bind_addr));
    if config.telegram_bot_token.is_none() {
        state.log("TELEGRAM_BOT_TOKEN not set — Telegram bot disabled");
    }
    if config.openai_api_key.is_none() {
        state.log("OPENAI_API_KEY not set — LLM disabled (tools /run and /files still work)");
    }

    // Build the agents once; they are cheap to clone per message.
    let agents = match agent::build_agents() {
        Ok(a) => Some(a),
        Err(e) => {
            state.log(format!("agent init failed: {e:#}"));
            None
        }
    };

    let web_handle = tokio::spawn(web::serve(state.clone()));

    let bot_handle = match (config.telegram_bot_token.clone(), agents) {
        (Some(token), Some((chat, coding))) => Some(tokio::spawn(bot::run(
            state.clone(),
            token,
            Some((chat, coding)),
        ))),
        (Some(token), None) => Some(tokio::spawn(bot::run(state.clone(), token, None))),
        (None, _) => None,
    };

    tokio::signal::ctrl_c().await?;
    state.log("received Ctrl-C, shutting down");
    web_handle.abort();
    if let Some(h) = bot_handle {
        h.abort();
    }
    Ok(())
}
