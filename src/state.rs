//! Shared runtime state for the web UI and the Telegram bot.
//!
//! Everything lives in one `Arc<SharedState>` so the axum server, the teloxide
//! polling loop and the per-message handler tasks observe the same counters,
//! recent activity log and per-chat conversation history. Memory stays bounded:
//! the log ring buffer is capped at 300 lines and each chat history at 20
//! messages. When `SQLITE_PATH` is configured, history is persisted so it
//! survives restarts; otherwise it is purely in-memory.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection};

use crate::config::Config;

/// One stored conversation turn.
#[derive(Debug, Clone)]
pub struct HistoryMsg {
    pub role: String, // "user" | "assistant"
    pub content: String,
}

/// Maximum messages kept per chat (the spec: "last 20 messages").
pub const MAX_HISTORY: usize = 20;
/// Maximum log lines kept for the web UI.
const MAX_LOGS: usize = 300;

pub struct SharedState {
    pub config: Config,
    pub started_at: Instant,
    /// Ring buffer of recent activity, newest last.
    logbuf: Mutex<VecDeque<String>>,
    /// Per-chat history, newest last.
    history: Mutex<HashMap<i64, VecDeque<HistoryMsg>>>,
    /// Optional SQLite connection for history persistence.
    db: Mutex<Option<Connection>>,
    pub messages: AtomicU64,
    pub tool_calls: AtomicU64,
    pub llm_calls: AtomicU64,
    pub errors: AtomicU64,
}

impl SharedState {
    pub fn new(config: Config) -> Arc<Self> {
        let db = config.sqlite_path.as_ref().and_then(|p| Self::open_db(p));
        if db.is_some() {
            tracing::info!("history persistence enabled at {:?}", config.sqlite_path);
        }
        Arc::new(Self {
            config,
            started_at: Instant::now(),
            logbuf: Mutex::new(VecDeque::with_capacity(MAX_LOGS)),
            history: Mutex::new(HashMap::new()),
            db: Mutex::new(db),
            messages: AtomicU64::new(0),
            tool_calls: AtomicU64::new(0),
            llm_calls: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        })
    }

    fn open_db(path: &str) -> Option<Connection> {
        let conn = Connection::open(path).ok()?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS history (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                chat_id INTEGER NOT NULL,
                role    TEXT NOT NULL,
                content TEXT NOT NULL
            );",
        )
        .ok()?;
        Some(conn)
    }

    /// Record a line in the activity log shown by the web UI.
    pub fn log(&self, msg: impl AsRef<str>) {
        let line = format!("[{}] {}", stamp(), msg.as_ref());
        tracing::info!("{}", msg.as_ref());
        let mut buf = self.logbuf.lock().unwrap();
        if buf.len() >= MAX_LOGS {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    pub fn recent_logs(&self) -> Vec<String> {
        self.logbuf.lock().unwrap().iter().cloned().collect()
    }

    /// Get the last `MAX_HISTORY` messages for a chat, loading persisted
    /// history from SQLite on first access.
    pub fn history_for(&self, chat_id: i64) -> Vec<HistoryMsg> {
        let mut hist = self.history.lock().unwrap();
        if let std::collections::hash_map::Entry::Vacant(e) = hist.entry(chat_id) {
            let loaded = self.load_persisted(chat_id);
            e.insert(VecDeque::from(loaded));
        }
        hist.get(&chat_id).cloned().unwrap_or_default()
    }

    /// Append a turn (role/content) and trim to the last 20 messages.
    pub fn push_history(&self, chat_id: i64, role: &str, content: &str) {
        {
            let mut hist = self.history.lock().unwrap();
            let deque = hist.entry(chat_id).or_default();
            deque.push_back(HistoryMsg {
                role: role.to_string(),
                content: content.to_string(),
            });
            while deque.len() > MAX_HISTORY {
                deque.pop_front();
            }
        }
        // Persist after releasing the lock (the DB call is quick and sync).
        self.persist(chat_id, role, content);
    }

    fn load_persisted(&self, chat_id: i64) -> Vec<HistoryMsg> {
        let mut out = Vec::new();
        let guard = self.db.lock().unwrap();
        let Some(conn) = guard.as_ref() else {
            return out;
        };
        let mut stmt = match conn.prepare(
            "SELECT role, content FROM history WHERE chat_id = ?1 ORDER BY id DESC LIMIT ?2",
        ) {
            Ok(s) => s,
            Err(_) => return out,
        };
        let rows = stmt.query_map(params![chat_id, MAX_HISTORY as i64], |row| {
            Ok(HistoryMsg {
                role: row.get(0)?,
                content: row.get(1)?,
            })
        });
        if let Ok(rows) = rows {
            for row in rows.flatten() {
                out.push(row);
            }
        }
        out.reverse();
        out
    }

    fn persist(&self, chat_id: i64, role: &str, content: &str) {
        let mut guard = self.db.lock().unwrap();
        let Some(conn) = guard.as_mut() else {
            return;
        };
        if let Err(e) = conn.execute(
            "INSERT INTO history (chat_id, role, content) VALUES (?1, ?2, ?3)",
            params![chat_id, role, content],
        ) {
            self.log(format!("history persistence error: {e}"));
            return;
        }
        // Keep only the latest 60 rows per chat so the DB stays tiny.
        let _ = conn.execute(
            "DELETE FROM history WHERE chat_id = ?1 AND id NOT IN \
             (SELECT id FROM history WHERE chat_id = ?1 ORDER BY id DESC LIMIT 60)",
            params![chat_id],
        );
    }
}

/// Compact `HH:MM:SS` clock stamp for log lines (no chrono dependency).
fn stamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        % 86_400;
    format!("{:02}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
}
