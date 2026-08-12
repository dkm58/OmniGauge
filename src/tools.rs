//! Coding tools exposed to the Rig agent, plus the shared helpers they use.
//!
//! Memory discipline: every process output is read through a bounded pipe
//! (`.take(cap + 1)`), every returned string is truncated to a hard cap with a
//! clear marker, and `run_shell` kills the child after 10 seconds. Nothing here
//! buffers an unbounded output.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncRead; // for `.take(limit)` on piped child output

use rig_agent::tool::{Tool, ToolContext};
use serde::Deserialize;

pub const SHELL_TIMEOUT: Duration = Duration::from_secs(10);
pub const SHELL_CAP: usize = 16 * 1024; // run_shell / search_code / files output cap
const FILE_CAP: usize = 32 * 1024; // read_file cap
const LIST_CAP: usize = 8 * 1024; // list_directory cap
const DIFF_CAP: usize = 256 * 1024; // apply_patch input cap

/// Truncate `s` to at most `max` bytes on a UTF-8 boundary, with a clear marker.
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…\n[truncated: {} bytes omitted]", &s[..cut], s.len() - cut)
}

/// Run a `sh -c` command with a hard timeout and an output cap.
pub async fn run_shell_cmd(command: &str) -> String {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(command);
    run_bounded(cmd, SHELL_CAP, SHELL_TIMEOUT).await
}

/// Spawn `cmd` (already fully configured) and read stdout+stderr through pipes
/// capped at `cap` bytes each. Returns after exit or after `timeout` (killing
/// the child on timeout). The returned string is truncated to `cap`.
async fn run_bounded(mut cmd: tokio::process::Command, cap: usize, timeout: Duration) -> String {
    let mut child = match cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return format!("failed to spawn command: {e}"),
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let fut = async {
        let mut out = Vec::with_capacity(2048);
        let mut err = Vec::with_capacity(1024);
        if let Some(mut s) = stdout {
            let mut limited = s.take(cap as u64 + 1);
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut limited, &mut out).await;
        }
        if let Some(mut s) = stderr {
            let mut limited = s.take(cap as u64 + 1);
            let _ = tokio::io::AsyncReadExt::read_to_end(&mut limited, &mut err).await;
        }
        let status = child.wait().await;
        (out, err, status)
    };

    match tokio::time::timeout(timeout, fut).await {
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            format!("⏱ command timed out after {}s (process killed)", timeout.as_secs())
        }
        Ok((out, err, status)) => {
            let mut text = String::with_capacity(out.len() + err.len() + 8);
            text.push_str(&String::from_utf8_lossy(&out));
            if !err.is_empty() {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str("[stderr]\n");
                text.push_str(&String::from_utf8_lossy(&err));
            }
            let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
            if code != 0 {
                text.push_str(&format!("\n[exit code: {code}]"));
            }
            truncate(&text, cap)
        }
    }
}

// ---------------------------------------------------------------------------
// read_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ReadFileArgs {
    pub path: String,
}

pub struct ReadFile;

impl Tool for ReadFile {
    type Args = ReadFileArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "read_file";

    fn description(&self) -> String {
        "Read a text file from disk. Returns the contents, truncated at 32 KiB with a clear marker."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "Absolute or repo-relative path" } },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let content = tokio::fs::read_to_string(&args.path)
            .await
            .map_err(|e| anyhow::anyhow!("read {}: {e}", args.path))?;
        Ok(truncate(&content, FILE_CAP))
    }
}

// ---------------------------------------------------------------------------
// write_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct WriteFileArgs {
    pub path: String,
    pub content: String,
}

pub struct WriteFile;

impl Tool for WriteFile {
    type Args = WriteFileArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "write_file";

    fn description(&self) -> String {
        "Create or overwrite a file with the given content. Parent directories are created if missing."
            .into()
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute or repo-relative path" },
                "content": { "type": "string", "description": "Full file content" }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if let Some(parent) = Path::new(&args.path).parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(|e| anyhow::anyhow!("create dir {}: {e}", parent.display()))?;
            }
        }
        tokio::fs::write(&args.path, &args.content)
            .await
            .map_err(|e| anyhow::anyhow!("write {}: {e}", args.path))?;
        Ok(format!("wrote {} ({} bytes)", args.path, args.content.len()))
    }
}

// ---------------------------------------------------------------------------
// delete_file
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DeleteFileArgs {
    pub path: String,
}

pub struct DeleteFile;

impl Tool for DeleteFile {
    type Args = DeleteFileArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "delete_file";

    fn description(&self) -> String {
        "Delete a file. Fails if the file does not exist."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        tokio::fs::remove_file(&args.path)
            .await
            .map_err(|e| anyhow::anyhow!("delete {}: {e}", args.path))?;
        Ok(format!("deleted {}", args.path))
    }
}

// ---------------------------------------------------------------------------
// list_directory
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ListDirectoryArgs {
    pub path: String,
}

pub struct ListDirectory;

impl Tool for ListDirectory {
    type Args = ListDirectoryArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "list_directory";

    fn description(&self) -> String {
        "List the entries of a directory (one per line, directories suffixed with '/'). Empty path defaults to '.'."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "path": { "type": "string", "description": "Directory path, or empty string for the current directory" } },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let dir = if args.path.is_empty() { "." } else { &args.path };
        let mut entries = tokio::fs::read_dir(dir)
            .await
            .map_err(|e| anyhow::anyhow!("list {}: {e}", dir))?;
        let mut names: Vec<String> = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let suffix = if entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false) {
                "/"
            } else {
                ""
            };
            names.push(format!("{name}{suffix}"));
        }
        names.sort();
        let mut out = String::new();
        for n in names {
            out.push_str(&n);
            out.push('\n');
        }
        Ok(truncate(&out, LIST_CAP))
    }
}

// ---------------------------------------------------------------------------
// search_code (ripgrep)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SearchCodeArgs {
    pub query: String,
    pub directory: String,
}

pub struct SearchCode;

impl Tool for SearchCode {
    type Args = SearchCodeArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "search_code";

    fn description(&self) -> String {
        "Search source code with ripgrep: case-insensitive regex search with line numbers. Requires the `rg` binary."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Regex pattern (ripgrep syntax)" },
                "directory": { "type": "string", "description": "Directory to search; empty string searches the current directory" }
            },
            "required": ["query", "directory"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        let dir = if args.directory.is_empty() { "." } else { &args.directory };
        let mut cmd = tokio::process::Command::new("rg");
        cmd.args([
            "--line-number",
            "--no-heading",
            "--max-count",
            "100",
            "--max-filesize",
            "2M",
            "-g",
            "!.git",
            "-i",
        ]);
        cmd.arg(&args.query).arg(dir);
        Ok(run_bounded(cmd, SHELL_CAP, SHELL_TIMEOUT).await)
    }
}

// ---------------------------------------------------------------------------
// run_shell
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct RunShellArgs {
    pub command: String,
}

pub struct RunShell;

impl Tool for RunShell {
    type Args = RunShellArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "run_shell";

    fn description(&self) -> String {
        "Run a shell command via `sh -c` in the repository working directory. 10 second timeout, 16 KiB output cap, killed on timeout. Prefer read-only commands (git status, ls, cargo check). Never run destructive commands unless the user explicitly asked."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "command": { "type": "string", "description": "Shell command" } },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        Ok(run_shell_cmd(&args.command).await)
    }
}

// ---------------------------------------------------------------------------
// apply_patch (unified diff)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct ApplyPatchArgs {
    pub diff: String,
}

pub struct ApplyPatch;

impl Tool for ApplyPatch {
    type Args = ApplyPatchArgs;
    type Output = String;
    type Error = anyhow::Error;
    const NAME: &'static str = "apply_patch";

    fn description(&self) -> String {
        "Apply a git-style unified diff (--- / +++ file headers, @@ -l,c +l,c @@ hunks) to files in the repository. Creates files whose source header is /dev/null. Fails with a precise message on context mismatch. Returns a summary of files changed."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "diff": { "type": "string", "description": "Unified diff text" } },
            "required": ["diff"],
            "additionalProperties": false
        })
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> Result<Self::Output, Self::Error> {
        if args.diff.len() > DIFF_CAP {
            return Err(anyhow::anyhow!("diff too large (limit {} KiB)", DIFF_CAP / 1024));
        }
        apply_patch(&args.diff).map_err(anyhow::Error::msg)
    }
}

/// Minimal unified-diff applier. Supports one or more file sections, each with
/// one or more hunks; handles context (` `), deletions (`-`), additions (`+`)
/// and the `\ No newline at end of file` marker.
fn apply_patch(diff: &str) -> Result<String, String> {
    let lines: Vec<&str> = diff.lines().collect();
    if lines.is_empty() {
        return Err("empty diff".into());
    }

    let mut idx = 0usize;
    let mut applied: Vec<String> = Vec::new();

    while idx < lines.len() {
        let line = lines[idx];
        if !line.starts_with("--- ") {
            return Err(format!("expected a diff file header (\"--- a/...\"), got: {line}"));
        }
        let old_path = strip_prefix(line.trim_start_matches("--- "));
        if idx + 1 >= lines.len() || !lines[idx + 1].starts_with("+++ ") {
            return Err(format!("missing \"+++\" header after: {line}"));
        }
        let new_path = strip_prefix(lines[idx + 1].trim_start_matches("+++ "));
        idx += 2;

        // /dev/null on either side: pure creation or pure deletion.
        if old_path == "/dev/null" {
            let mut content = String::new();
            apply_hunks(&mut idx, &lines, &mut content, true)?;
            if let Some(parent) = Path::new(new_path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
                }
            }
            std::fs::write(new_path, content).map_err(|e| format!("write {new_path}: {e}"))?;
            applied.push(format!("{new_path}: created"));
            continue;
        }
        if new_path == "/dev/null" {
            // Validate the hunks against the current file, then delete it.
            let raw = std::fs::read_to_string(old_path)
                .map_err(|e| format!("cannot read {old_path}: {e}"))?;
            let mut content = raw;
            apply_hunks(&mut idx, &lines, &mut content, false)?;
            std::fs::remove_file(old_path).map_err(|e| format!("delete {old_path}: {e}"))?;
            applied.push(format!("{old_path}: deleted"));
            continue;
        }

        let raw = std::fs::read_to_string(old_path)
            .map_err(|e| format!("cannot read {old_path}: {e}"))?;
        let mut content = raw;
        apply_hunks(&mut idx, &lines, &mut content, false)?;

        // Only write back if the hunks actually changed something.
        if content != raw {
            if let Some(parent) = Path::new(new_path).parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
                }
            }
            std::fs::write(new_path, content).map_err(|e| format!("write {new_path}: {e}"))?;
            applied.push(format!("{new_path}: patched"));
        } else {
            return Err(format!("patch for {new_path} made no changes (context matched but nothing to do?)"));
        }
    }

    if applied.is_empty() {
        Err("no file changes found in diff".into())
    } else {
        Ok(applied.join("\n"))
    }
}

/// Consume hunks starting at `idx` (which must point at an `@@` line) and apply
/// them to `content`. Stops at the next file header or end of input.
fn apply_hunks(idx: &mut usize, lines: &[&str], content: &mut String, creating: bool) -> Result<(), String> {
    let mut file_lines: Vec<String> = if creating {
        Vec::new()
    } else {
        content.lines().map(|s| s.to_string()).collect()
    };
    let mut changed = false;

    loop {
        while *idx < lines.len() && lines[*idx].trim().is_empty() {
            *idx += 1;
        }
        if *idx >= lines.len() || lines[*idx].starts_with("--- ") {
            break;
        }
        let hunk = lines[*idx];
        *idx += 1;
        if !hunk.starts_with("@@ ") {
            return Err(format!("expected hunk header, got: {hunk}"));
        }
        let old_start = parse_hunk_start(hunk)?;

        let mut k = old_start.saturating_sub(1);
        if k > file_lines.len() {
            return Err(format!("hunk starts at line {old_start} but the file has {} lines", file_lines.len()));
        }
        let mut out: Vec<String> = file_lines[..k].to_vec();

        while *idx < lines.len()
            && !lines[*idx].starts_with("@@ ")
            && !lines[*idx].starts_with("--- ")
        {
            let l = lines[*idx];
            *idx += 1;
            let Some(first) = l.as_bytes().first().copied() else {
                continue;
            };
            match first {
                b' ' => {
                    let rest = &l[1..];
                    if k >= file_lines.len() || file_lines[k] != rest {
                        return Err(format!("context mismatch at line {}: expected {:?}", k + 1, rest));
                    }
                    out.push(file_lines[k].clone());
                    k += 1;
                }
                b'-' => {
                    if k >= file_lines.len() {
                        return Err(format!("deletion past end of file at line {}", k + 1));
                    }
                    k += 1;
                    changed = true;
                }
                b'+' => {
                    out.push(l[1..].to_string());
                    changed = true;
                }
                b'\\' => {} // "\ No newline at end of file"
                _ => return Err(format!("unexpected diff line: {l}")),
            }
        }
        out.extend(file_lines[k..].iter().cloned());
        file_lines = out;
    }

    if !changed {
        return Err("hunk applied no changes".into());
    }
    let mut text = file_lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    *content = text;
    Ok(())
}

/// `@@ -12,7 +12,9 @@` → 12 (the old-file start line).
fn parse_hunk_start(hunk: &str) -> Result<usize, String> {
    let rest = hunk.trim_start_matches("@@");
    let mut parts = rest.split_whitespace();
    let old = parts.next().ok_or_else(|| format!("malformed hunk header: {hunk}"))?;
    let start = old
        .trim_start_matches('-')
        .split(',')
        .next()
        .and_then(|s| s.parse::<i64>().ok())
        .ok_or_else(|| format!("malformed hunk header: {hunk}"))?;
    if start < 0 {
        return Err(format!("malformed hunk header: {hunk}"));
    }
    Ok(start as usize)
}

/// Strip `a/` / `b/` prefixes from diff paths.
fn strip_prefix(p: &str) -> &str {
    if let Some(rest) = p.strip_prefix("a/") {
        rest
    } else if let Some(rest) = p.strip_prefix("b/") {
        rest
    } else {
        p
    }
}
