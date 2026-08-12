# ClawRig

A minimal Rust coding agent that runs comfortably in **512 MB RAM**: a Rig
agent runtime with coding tools, a teloxide Telegram bot, and a tiny axum web
UI — all in one binary.

```
Telegram ──► teloxide (long polling) ──► intent classifier ──► Rig agent
                                                                  │
                     axum web UI ◄── activity log / counters ◄────┤
                                                                  ▼
                                              tools: read/write/delete/list/
                                              search (rg) / shell / apply_patch
```

## Requirements

- Rust (edition 2021). Rust 1.85+ recommended.
- `ripgrep` on `PATH` for the `search_code` tool:
  `apt-get install ripgrep` (or `cargo install ripgrep`).
- A Telegram bot token from [@BotFather](https://t.me/BotFather).
- An OpenAI API key (the agent uses `gpt-5-mini` via the Responses API).

## Setup & run

```bash
cp env.example .env        # fill in TELEGRAM_BOT_TOKEN and OPENAI_API_KEY
cargo build --release
cargo run --release        # or run the binary directly
```

The web UI listens on `http://127.0.0.1:8080`. On platforms that inject a
`PORT` variable (Render, Fly, Heroku) it binds `0.0.0.0:$PORT` instead.

## Environment variables

| Variable            | Required | Description                                                        |
| ------------------- | -------- | ------------------------------------------------------------------ |
| `TELEGRAM_BOT_TOKEN`| no*      | Bot token. Without it the bot is disabled but the web UI runs.     |
| `OPENAI_API_KEY`    | no*      | OpenAI key for the agent. Without it the LLM is disabled; `/run` and `/files` still work. |
| `RUST_LOG`          | no       | Log level (`info` default).                                        |
| `SQLITE_PATH`       | no       | Persist per-chat history (last 20 messages/chat) to a SQLite file. |
| `PORT`              | no       | When set, web UI binds `0.0.0.0:$PORT` (default `127.0.0.1:8080`). |

\* At least one of the two is needed for a functional bot; both for full use.

## Telegram commands

| Command            | Behaviour                                                                 |
| ------------------ | ------------------------------------------------------------------------- |
| `/start`, `/help`  | Help text.                                                                |
| `/ask <prompt>`    | Agent prompt. Intent is classified automatically (chat vs coding task).   |
| `/run <command>`   | Run a shell command directly: 10 s timeout, 16 KiB output cap, killed on timeout. |
| `/files [path]`    | List a directory or show a file's head.                                   |
| anything else      | Treated as `/ask`.                                                        |

Replies are streamed into Telegram via progressive message edits and capped at
4000 characters. Per-chat history keeps the last 20 messages.

### Intent classification

Before every prompt, a lightweight keyword/path heuristic decides whether the
message is a coding task or ordinary chat:

- **coding** → the agent with tools attached;
- **chat** → a plain agent with **no tools**, so tools are never invoked for
  casual messages.

The classifier is cheap (no extra LLM call). Examples: *"fix the bug in
src/main.rs"* → coding; *"hello!"* / *"run 5km this evening"* → chat.

## Coding tools

| Tool               | What it does                                                        |
| ------------------ | ------------------------------------------------------------------- |
| `read_file`        | Read a file, truncated at 32 KiB.                                   |
| `write_file`       | Create/overwrite a file (creates parent dirs).                      |
| `delete_file`      | Delete a file.                                                      |
| `list_directory`   | List directory entries.                                             |
| `search_code`      | Case-insensitive ripgrep search with line numbers.                  |
| `run_shell`        | `sh -c` command, 10 s timeout, 16 KiB output cap, killed on timeout.|
| `apply_patch`      | Apply a git-style unified diff to repository files.                 |

## Memory discipline

- Single-threaded Tokio runtime (`#[tokio::main]` with `rt` only).
- Process outputs are read through bounded pipes (`.take(cap + 1)`); no
  unbounded buffering anywhere.
- History is capped at 20 messages per chat; the web UI log ring buffer at 300
  lines.
- Release profile: `opt-level = "z"`, `lto = "thin"`, `codegen-units = 1`,
  `strip`, `panic = "abort"` — small binary, low idle footprint.
- LLM inference happens remotely; the binary only ever holds prompts, capped
  tool outputs, and history.

## Architecture

| Module    | Responsibility                                            |
| --------- | --------------------------------------------------------- |
| `main.rs` | Config, tracing, shared state, spawns web + bot tasks.    |
| `config.rs` | Reads env vars (`TELEGRAM_BOT_TOKEN`, `OPENAI_API_KEY`, `RUST_LOG`, `SQLITE_PATH`, `PORT`). |
| `state.rs`| Shared state: activity log, per-chat history, counters, optional SQLite persistence. |
| `tools.rs`| The seven Rig tools + bounded process runner + unified-diff applier. |
| `agent.rs`| Rig agent construction (`AgentBuilder`) and `is_coding_task`. |
| `bot.rs`  | teloxide manual long polling, commands, streaming replies. |
| `web.rs`  | axum static page + `/status`, `/logs`, `/health`.         |

Rig note: since 0.41 the agent runtime lives in `rig-agent` while `rig-core`
owns the provider/contract layer; both are direct dependencies here.

## Security notes

- `/run` and `run_shell` execute arbitrary shell commands in the repository
  working directory. The coding agent's system prompt forbids destructive
  commands unless the user explicitly asks, but **this is a trust boundary,
  not a sandbox** — only give the bot token to people you trust, and run it on
  a dedicated machine/user if it has write access to important repos.
- Tool outputs are capped and truncated before reaching the model or the chat.
- API keys are read from the environment only; nothing is written to disk.

## Deploying to Render

1. Push this repository to GitHub.
2. In Render, **New → Web Service** → pick the repo. Render detects Rust
   automatically.
3. Build command: `cargo build --release`
4. Start command: `./target/release/clawrig`
5. Instance type: Free (512 MB) — more than enough.
6. Add the environment variables: `TELEGRAM_BOT_TOKEN`, `OPENAI_API_KEY`,
   `RUST_LOG=info`, and optionally `SQLITE_PATH`.
7. Set the health check path to `/health`.

Render injects `PORT` automatically, so the web UI binds `0.0.0.0:$PORT` and
the health check passes. Note: on the free tier, background instances sleep
after ~15 minutes of inactivity, which pauses the Telegram long-poll loop until
a request wakes them; the bot will resume on the next incoming web request or
after Render wakes the instance. A paid instance or Render's cron-ping workaround
keeps it always-on.

## License

MIT
