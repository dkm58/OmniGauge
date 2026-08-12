//! Environment-driven configuration.
//!
//! Supported variables (see `env.example`):
//!   TELEGRAM_BOT_TOKEN  – bot token from @BotFather (optional, disables the bot if missing)
//!   OPENAI_API_KEY      – OpenAI key used by the Rig agent (optional, disables the LLM if missing)
//!   RUST_LOG            – log level (consumed by tracing_subscriber)
//!   SQLITE_PATH         – optional path to a SQLite file for persistent chat history
//!   PORT                – when set (e.g. on Render), the web UI binds 0.0.0.0:$PORT;
//!                         otherwise it binds 127.0.0.1:8080

use std::env;

#[derive(Debug, Clone)]
pub struct Config {
    pub telegram_bot_token: Option<String>,
    pub openai_api_key: Option<String>,
    pub sqlite_path: Option<String>,
    /// Socket address for the web UI.
    pub bind_addr: String,
}

impl Config {
    pub fn from_env() -> Self {
        let telegram_bot_token = env::var("TELEGRAM_BOT_TOKEN").ok().filter(|s| !s.is_empty());
        let openai_api_key = env::var("OPENAI_API_KEY").ok().filter(|s| !s.is_empty());
        let sqlite_path = env::var("SQLITE_PATH").ok().filter(|s| !s.is_empty());

        // On platforms that inject PORT (Render, Fly, Heroku), bind to 0.0.0.0
        // so the health check and the web UI are reachable. Locally, bind to
        // loopback only, as the spec requires (127.0.0.1:8080).
        let bind_addr = match env::var("PORT") {
            Ok(port) if !port.is_empty() => format!("0.0.0.0:{port}"),
            _ => "127.0.0.1:8080".to_string(),
        };

        Config {
            telegram_bot_token,
            openai_api_key,
            sqlite_path,
            bind_addr,
        }
    }
}
