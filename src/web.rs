//! Minimal local web UI (axum): one static HTML page showing agent status and
//! recent activity, plus tiny JSON endpoints the page polls.
//!
//!   GET /         – the page
//!   GET /status   – JSON: uptime, counters, bot/LLM status
//!   GET /logs     – JSON: recent activity lines
//!   GET /health   – plain "ok" (used by Render's health check)

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use axum::extract::State;
use axum::response::Html;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Value};

use crate::state::SharedState;

pub async fn serve(state: Arc<SharedState>) -> anyhow::Result<()> {
    let addr: SocketAddr = state
        .config
        .bind_addr
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid bind address {}: {e}", state.config.bind_addr))?;

    let app = Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/status", get(status))
        .route("/logs", get(logs))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("web bind {addr} failed: {e}"))?;
    tracing::info!("web UI listening on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

async fn index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn health() -> &'static str {
    "ok"
}

async fn status(State(state): State<Arc<SharedState>>) -> Json<Value> {
    Json(json!({
        "name": "ClawRig",
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "messages": state.messages.load(Ordering::Relaxed),
        "tool_calls": state.tool_calls.load(Ordering::Relaxed),
        "llm_calls": state.llm_calls.load(Ordering::Relaxed),
        "errors": state.errors.load(Ordering::Relaxed),
        "bot_enabled": state.config.telegram_bot_token.is_some(),
        "llm_enabled": state.config.openai_api_key.is_some(),
        "model": crate::agent::MODEL,
    }))
}

async fn logs(State(state): State<Arc<SharedState>>) -> Json<Value> {
    Json(json!({ "logs": state.recent_logs() }))
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>ClawRig — agent status</title>
<style>
  :root { color-scheme: dark; }
  * { box-sizing: border-box; }
  body {
    margin: 0; padding: 2rem; min-height: 100vh;
    background: #0d1117; color: #c9d1d9;
    font: 14px/1.55 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  }
  main { max-width: 760px; margin: 0 auto; }
  h1 { font-size: 1.25rem; color: #e6edf3; margin: 0 0 1rem; }
  h1 span { color: #58a6ff; }
  .cards { display: grid; grid-template-columns: repeat(auto-fit, minmax(140px, 1fr)); gap: .6rem; margin-bottom: 1.2rem; }
  .card { background: #161b22; border: 1px solid #30363d; border-radius: 8px; padding: .7rem .9rem; }
  .card b { display: block; font-size: 1.4rem; color: #e6edf3; }
  .card span { font-size: .75rem; text-transform: uppercase; letter-spacing: .05em; color: #8b949e; }
  .ok { color: #3fb950; } .warn { color: #d29922; } .err { color: #f85149; }
  pre#logs { background: #010409; border: 1px solid #30363d; border-radius: 8px; padding: 1rem; min-height: 12rem; max-height: 60vh; overflow: auto; white-space: pre-wrap; word-break: break-word; }
  .muted { color: #8b949e; font-size: .8rem; margin-top: 1rem; }
</style>
</head>
<body>
<main>
  <h1>⚙️ ClawRig <span>· minimal Rust coding agent</span></h1>
  <div class="cards">
    <div class="card"><b id="uptime">–</b><span>uptime</span></div>
    <div class="card"><b id="messages">–</b><span>messages</span></div>
    <div class="card"><b id="tools">–</b><span>tool calls</span></div>
    <div class="card"><b id="llm">–</b><span>LLM calls</span></div>
    <div class="card"><b id="errors">–</b><span>errors</span></div>
    <div class="card"><b id="bot">–</b><span>Telegram bot</span></div>
  </div>
  <pre id="logs">loading…</pre>
  <p class="muted">Activity log — refreshes automatically every 2 s. The bot streams replies into Telegram with progressive edits; tool calls appear here as they run.</p>
</main>
<script>
function fmt(secs) {
  const h = Math.floor(secs/3600), m = Math.floor((secs%3600)/60), s = secs%60;
  return [h,m,s].map(x => String(x).padStart(2,'0')).join(':');
}
async function refresh() {
  try {
    const [s, l] = await Promise.all([fetch('/status').then(r=>r.json()), fetch('/logs').then(r=>r.json())]);
    document.getElementById('uptime').textContent = fmt(s.uptime_secs);
    document.getElementById('messages').textContent = s.messages;
    document.getElementById('tools').textContent = s.tool_calls;
    document.getElementById('llm').textContent = s.llm_calls;
    document.getElementById('errors').textContent = s.errors;
    const bot = document.getElementById('bot');
    bot.textContent = s.bot_enabled ? 'on' : 'off';
    bot.className = s.bot_enabled ? 'ok' : 'warn';
    document.getElementById('logs').textContent = (l.logs || []).join('\n') || '(no activity yet)';
  } catch (e) {
    document.getElementById('logs').textContent = 'failed to reach /status: ' + e;
  }
}
refresh();
setInterval(refresh, 2000);
</script>
</body>
</html>"#;
