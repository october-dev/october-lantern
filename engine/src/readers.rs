//! Session readers for OpenCode, Pi (and the October harness, a Pi fork), Gemini CLI, Goose, Grok,
//! Muse and GitHub Copilot CLI. Like the Claude Code and Codex readers, these only read the agents'
//! own files.
//!
//! Muse and Copilot hold their session's marker open, so a running process is matched to its
//! session exactly; the rest match by working directory and start time.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde_json::Value;

use crate::history::{Chat, LAST_MESSAGES, Role, describe_tool, keep_recent, line_id, push};
use crate::model::{SessionStatus, State, epoch_ms, truncate};
use crate::transcripts::{MESSAGE_CHARS, TAIL_BYTES, home, lines, read_range, tail_lines};

fn mtime_ms(path: &Path) -> Option<u64> {
    Some(fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

fn resolved(cwd: &Path) -> PathBuf {
    cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf())
}

fn text_of(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let texts: Vec<&str> =
                parts.iter().filter(|p| p["type"].as_str().is_none_or(|t| t == "text")).filter_map(|p| p["text"].as_str()).collect();
            if texts.is_empty() { None } else { Some(texts.join("\n")) }
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// OpenCode: one SQLite database for every session (~/.local/share/opencode/opencode.db).

pub mod opencode {
    use super::*;

    fn db() -> PathBuf {
        std::env::var_os("OPENCODE_DB").map(PathBuf::from).unwrap_or_else(|| home().join(".local/share/opencode/opencode.db"))
    }

    /// Changes whenever OpenCode writes (it uses write-ahead logging).
    pub fn stamp() -> Option<(u64, u64)> {
        let db = db();
        let wal = db.with_file_name("opencode.db-wal");
        Some((mtime_ms(&db)?, mtime_ms(&wal).unwrap_or(0)))
    }

    fn sql_str(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    fn query(sql: &str) -> Vec<Value> {
        query_in(&db(), sql).unwrap_or_default()
    }

    /// `None` when the query failed (busy, timed out, too large, not a database): not the same as
    /// no rows. No database at all is no rows.
    fn query_in(db: &Path, sql: &str) -> Option<Vec<Value>> {
        if !db.exists() {
            return Some(Vec::new());
        }
        crate::sqlite::query(db, sql).ok()
    }

    /// The session a process in `cwd` is working in: the top-level session there with the most
    /// recent activity, preferring ones created after the process started.
    pub fn session_for(cwd: &Path, started_secs: u64) -> Option<(String, String)> {
        session_since(&db(), cwd, started_secs.saturating_sub(60) * 1000).flatten()
    }

    /// The session there with the most recent activity, among those created or active since
    /// `since_ms`. `None` when the database couldn't be read.
    fn session_since(db: &Path, cwd: &Path, since_ms: u64) -> Option<Option<(String, String)>> {
        let dir = resolved(cwd).to_string_lossy().into_owned();
        let rows = query_in(
            db,
            &format!(
                "SELECT s.id, s.title, s.time_created AS created, \
             (SELECT MAX(m.time_updated) FROM message m WHERE m.session_id = s.id) AS last \
             FROM session s WHERE s.directory = {} AND s.parent_id IS NULL \
             ORDER BY last DESC LIMIT 10",
                sql_str(&dir)
            ),
        )?;
        // A process with no session activity since it started hasn't begun one yet (or continued an
        // old one without writing): don't show a stale session. `started_secs == 0` means "any".
        let pick = rows.iter().find(|r| r["created"].as_u64().unwrap_or(0) >= since_ms || r["last"].as_u64().unwrap_or(0) >= since_ms);
        Some(pick.and_then(|p| Some((p["id"].as_str()?.to_string(), p["title"].as_str().unwrap_or("").to_string()))))
    }

    fn parts(message_id: &str) -> Vec<Value> {
        query(&format!("SELECT data FROM part WHERE message_id = {} ORDER BY id", sql_str(message_id)))
            .into_iter()
            .filter_map(|r| r["data"].as_str().and_then(|d| serde_json::from_str(d).ok()))
            .collect()
    }

    fn first_user_text(session: &str) -> Option<String> {
        let rows = query(&format!(
            "SELECT p.data FROM part p JOIN message m ON m.id = p.message_id \
             WHERE m.session_id = {} AND json_extract(m.data, '$.role') = 'user' \
             AND json_extract(p.data, '$.type') = 'text' ORDER BY p.id LIMIT 1",
            sql_str(session)
        ));
        let part: Value = serde_json::from_str(rows.first()?["data"].as_str()?).ok()?;
        part["text"].as_str().map(|t| truncate(t.lines().next().unwrap_or(t), 80))
    }

    pub fn status(cwd: &Path, started_secs: u64) -> Option<SessionStatus> {
        let (session, title) = session_for(cwd, started_secs)?;
        let mut status = SessionStatus { session_id: Some(session.clone()), ..Default::default() };
        // "New session - <date>" is the placeholder until OpenCode generates a title.
        status.title = if title.starts_with("New session - ") || title.starts_with("Child session - ") {
            first_user_text(&session)
        } else {
            Some(title)
        };

        let rows =
            query(&format!("SELECT id, data, time_updated FROM message WHERE session_id = {} ORDER BY id DESC LIMIT 1", sql_str(&session)));
        let Some(last) = rows.first() else {
            status.state = Some(State::Idle);
            return Some(status);
        };
        status.since = last["time_updated"].as_u64();
        let data: Value = last["data"].as_str().and_then(|d| serde_json::from_str(d).ok()).unwrap_or_default();
        let parts = parts(last["id"].as_str().unwrap_or(""));
        let tool_busy = parts.iter().any(|p| p["type"] == "tool" && matches!(p["state"]["status"].as_str(), Some("pending" | "running")));
        let finish = data["finish"].as_str();
        let done = data["role"] == "assistant"
            && (!data["error"].is_null() || (finish.is_some_and(|f| f != "tool-calls" && f != "unknown") && !tool_busy));
        status.state = Some(if done { State::Waiting } else { State::Working });
        if done {
            let text: Vec<&str> = parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect();
            status.last_message = Some(truncate(&text.join("\n"), MESSAGE_CHARS)).filter(|t| !t.is_empty());
        }
        Some(status)
    }

    /// The session's newest messages; each part keeps its id, so a tool call filled in later
    /// (saved first as pending, with no input) is the same entry updated.
    ///
    /// Only a session this process created or wrote since it started (`started_secs`, without the
    /// minute of tolerance `status` allows): a recent session of an earlier process in the same
    /// folder isn't its conversation. A session it resumed shows once it writes to it.
    /// `None` when the database couldn't be read; a default (no session) when this process has
    /// none yet.
    pub fn history(cwd: &Path, started_secs: u64) -> Option<crate::history::History> {
        history_in(&db(), cwd, started_secs)
    }

    pub(crate) fn history_in(db: &Path, cwd: &Path, started_secs: u64) -> Option<crate::history::History> {
        history_with(db, cwd, started_secs, || {})
    }

    /// `history_in`, with `between` run after the session is chosen and before its messages are
    /// read: where a test puts OpenCode writing at the same time.
    pub(crate) fn history_with(db: &Path, cwd: &Path, started_secs: u64, between: impl FnOnce()) -> Option<crate::history::History> {
        let Some((session, _)) = session_since(db, cwd, started_secs * 1000)? else { return Some(Default::default()) };
        between();
        let s = sql_str(&session);
        // One statement, so one snapshot: the session's message count (its coverage) and the
        // window come from the same moment, and a message written meanwhile is in both or in
        // neither. The count is of messages, not of those with parts: one just created, before its
        // first part, would otherwise make a long session look whole (it's a row with no part).
        let rows = query_in(
            db,
            &format!(
                "WITH recent AS (SELECT id, data FROM message WHERE session_id = {s} ORDER BY id DESC LIMIT {LAST_MESSAGES}) \
             SELECT (SELECT COUNT(*) FROM message WHERE session_id = {s}) AS total, \
             json_extract(m.data, '$.role') AS role, json_extract(m.data, '$.time.created') AS created, \
             p.id AS pid, p.data AS part FROM recent m LEFT JOIN part p ON p.message_id = m.id \
             ORDER BY m.id, p.id"
            ),
        )?;
        // No rows: no messages at all (each recent message gives at least one row).
        let total = rows.first().and_then(|r| r["total"].as_u64()).unwrap_or(0) as usize;
        let mut out = Vec::new();
        for r in &rows {
            let Some(part) = r["part"].as_str().and_then(|d| serde_json::from_str::<Value>(d).ok()) else { continue };
            let id = r["pid"].as_str().map(String::from);
            let at = r["created"].as_u64().map(crate::model::iso);
            let at = at.as_deref();
            match (r["role"].as_str(), part["type"].as_str()) {
                (Some("user"), Some("text")) => push(&mut out, Role::User, part["text"].as_str().unwrap_or(""), at, id),
                (Some("assistant"), Some("text")) => push(&mut out, Role::Agent, part["text"].as_str().unwrap_or(""), at, id),
                (Some("assistant"), Some("tool")) => {
                    push(&mut out, Role::Tool, &describe_tool(part["tool"].as_str().unwrap_or("tool"), &part["state"]["input"]), at, id)
                }
                _ => {}
            }
        }
        let chat = Chat { messages: keep_recent(out), whole: total <= LAST_MESSAGES };
        Some(crate::history::History::of(&format!("opencode:{session}"), chat))
    }
}

// ---------------------------------------------------------------------------------------------
// Pi and the October harness: JSONL per session in <agentDir>/sessions/--<cwd>--/.

pub mod pi {
    use super::*;

    /// `october` is the October harness (a Pi fork); it keeps its data in ~/.october.
    fn agent_dir(october: bool) -> PathBuf {
        let (var, default) = if october { ("OCTOBER_CODING_AGENT_DIR", ".october/agent") } else { ("PI_CODING_AGENT_DIR", ".pi/agent") };
        std::env::var_os(var).map(PathBuf::from).unwrap_or_else(|| home().join(default))
    }

    fn sessions_dir(cwd: &Path, october: bool) -> PathBuf {
        let path = resolved(cwd).to_string_lossy().into_owned();
        let encoded: String = path.trim_start_matches('/').chars().map(|c| if matches!(c, '/' | '\\' | ':') { '-' } else { c }).collect();
        agent_dir(october).join("sessions").join(format!("--{encoded}--"))
    }

    /// The newest session file changed since the process started (`/new` switches files mid-run).
    pub fn session_file(cwd: &Path, started_secs: u64, october: bool) -> Option<PathBuf> {
        let started_ms = started_secs.saturating_sub(60) * 1000;
        fs::read_dir(sessions_dir(cwd, october))
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|p| mtime_ms(&p).map(|m| (m, p)))
            .filter(|(m, _)| *m >= started_ms)
            .max_by_key(|(m, _)| *m)
            .map(|(_, p)| p)
    }

    fn has_tool_call(content: &Value) -> bool {
        content.as_array().is_some_and(|c| c.iter().any(|b| b["type"] == "toolCall"))
    }

    pub fn parse(path: &Path, mtime: u64) -> SessionStatus {
        let mut status = SessionStatus { since: Some(mtime), ..Default::default() };
        if let Some(head) = read_range(path, false, 128 * 1024) {
            for e in lines(&head) {
                if e["type"] == "session" {
                    status.session_id = e["id"].as_str().map(String::from);
                }
                if status.title.is_none() && e["type"] == "message" && e["message"]["role"] == "user" {
                    status.title = text_of(&e["message"]["content"]).map(|t| truncate(t.lines().next().unwrap_or(&t), 80));
                }
            }
        }
        let Some(tail) = read_range(path, true, TAIL_BYTES) else { return status };
        let mut last: Option<Value> = None;
        for e in lines(&tail) {
            if e["type"] == "session_info"
                && let Some(name) = e["name"].as_str()
            {
                status.title = Some(name.to_string());
            }
            if e["type"] == "message" {
                last = Some(e);
            }
        }
        let Some(e) = last else {
            status.state = Some(State::Idle);
            return status;
        };
        if let Some(at) = e["timestamp"].as_str().and_then(epoch_ms) {
            status.since = Some(at);
        }
        let m = &e["message"];
        let waiting = m["role"] == "assistant" && !has_tool_call(&m["content"]);
        status.state = Some(if waiting { State::Waiting } else { State::Working });
        if waiting {
            let text = text_of(&m["content"]).or_else(|| m["errorMessage"].as_str().map(String::from));
            status.last_message = text.map(|t| truncate(&t, MESSAGE_CHARS));
        }
        status
    }

    pub fn history(path: &Path) -> Option<Chat> {
        let (entries, whole) = tail_lines(path, crate::history::TAIL_BYTES)?;
        let mut out = Vec::new();
        for (offset, e) in entries {
            if e["type"] != "message" {
                continue;
            }
            let at = e["timestamp"].as_str();
            let m = &e["message"];
            match m["role"].as_str() {
                Some("user") => push(&mut out, Role::User, &text_of(&m["content"]).unwrap_or_default(), at, line_id(offset, 0)),
                Some("assistant") => {
                    for (i, b) in m["content"].as_array().into_iter().flatten().enumerate() {
                        let id = line_id(offset, i);
                        match b["type"].as_str() {
                            Some("text") => push(&mut out, Role::Agent, b["text"].as_str().unwrap_or(""), at, id),
                            Some("toolCall") => {
                                push(&mut out, Role::Tool, &describe_tool(b["name"].as_str().unwrap_or("tool"), &b["arguments"]), at, id)
                            }
                            _ => {}
                        }
                    }
                    if let Some(err) = m["errorMessage"].as_str() {
                        push(&mut out, Role::Agent, err, at, line_id(offset, "error"));
                    }
                }
                _ => {}
            }
        }
        Some(Chat { messages: keep_recent(out), whole })
    }
}

// ---------------------------------------------------------------------------------------------
// Gemini CLI: JSONL per session in ~/.gemini/tmp/<project>/chats/, replayed in order
// (a message id written again replaces the earlier copy).

pub mod gemini {
    use super::*;

    /// Everything after this much of a session log is ignored.
    const REPLAY_BYTES: u64 = 16 * 1024 * 1024;

    fn root() -> PathBuf {
        std::env::var_os("GEMINI_CLI_HOME").map(PathBuf::from).unwrap_or_else(home).join(".gemini")
    }

    fn project_dir(cwd: &Path) -> Option<PathBuf> {
        let cwd = resolved(cwd).to_string_lossy().into_owned();
        let tmp = root().join("tmp");
        if let Ok(bytes) = fs::read(root().join("projects.json"))
            && let Ok(v) = serde_json::from_slice::<Value>(&bytes)
            && let Some(slug) = v["projects"][&cwd].as_str()
        {
            return Some(tmp.join(slug));
        }
        fs::read_dir(&tmp)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .find(|dir| fs::read_to_string(dir.join(".project_root")).is_ok_and(|r| r.trim() == cwd))
    }

    pub fn session_file(cwd: &Path, started_secs: u64) -> Option<PathBuf> {
        let chats = project_dir(cwd)?.join("chats");
        let started_ms = started_secs.saturating_sub(60) * 1000;
        fs::read_dir(chats)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "jsonl"))
            .filter_map(|p| mtime_ms(&p).map(|m| (m, p)))
            .filter(|(m, _)| *m >= started_ms)
            .max_by_key(|(m, _)| *m)
            .map(|(_, p)| p)
    }

    /// Replays the file into the current list of messages.
    fn messages(path: &Path) -> Vec<Value> {
        replay(path).map(|(list, _)| list).unwrap_or_default()
    }

    /// The file replayed, and whether all of it was (it's no longer than `REPLAY_BYTES`). `None`
    /// when it can't be read.
    fn replay(path: &Path) -> Option<(Vec<Value>, bool)> {
        let whole = fs::metadata(path).ok()?.len() <= REPLAY_BYTES;
        let text = read_range(path, false, REPLAY_BYTES)?;
        let mut list: Vec<Value> = Vec::new();
        for e in lines(&text) {
            if let Some(set) = e.get("$set") {
                if let Some(msgs) = set["messages"].as_array() {
                    list = msgs.clone();
                }
                continue;
            }
            if let Some(id) = e.get("$rewindTo").and_then(Value::as_str) {
                if let Some(i) = list.iter().position(|m| m["id"] == id) {
                    list.truncate(i);
                }
                continue;
            }
            let Some(id) = e["id"].as_str() else { continue };
            if e["type"].is_null() {
                continue;
            }
            match list.iter().position(|m| m["id"] == id) {
                Some(i) => list[i] = e,
                None => list.push(e),
            }
        }
        Some((list, whole))
    }

    fn content_text(m: &Value) -> String {
        text_of(&m["displayContent"]).or_else(|| text_of(&m["content"])).unwrap_or_default()
    }

    fn is_real_prompt(m: &Value) -> bool {
        let t = content_text(m);
        let t = t.trim_start();
        !t.is_empty() && !t.starts_with('<') && !t.starts_with('/') && !t.starts_with('?')
    }

    pub fn parse(path: &Path, mtime: u64) -> SessionStatus {
        let mut status = SessionStatus { since: Some(mtime), ..Default::default() };
        let list = messages(path);
        status.title = list
            .iter()
            .find(|m| m["type"] == "user" && is_real_prompt(m))
            .map(|m| truncate(content_text(m).lines().next().unwrap_or(""), 80));
        if let Some(head) = read_range(path, false, 4096) {
            status.session_id = lines(&head).next().and_then(|h| h["sessionId"].as_str().map(String::from));
        }
        // Gemini's own context message isn't a prompt; tool results (user messages without text)
        // follow a reply with tool calls, which already counts as working.
        let Some(last) = list.iter().rev().find(|m| match m["type"].as_str() {
            Some("user") => is_real_prompt(m),
            Some("gemini" | "error" | "info") => true,
            _ => false,
        }) else {
            status.state = Some(State::Idle);
            return status;
        };
        if let Some(at) = last["timestamp"].as_str().and_then(epoch_ms) {
            status.since = Some(at);
        }
        let with_tools = last["toolCalls"].as_array().is_some_and(|t| !t.is_empty());
        let state = match last["type"].as_str() {
            Some("gemini") if with_tools || content_text(last).trim().is_empty() => State::Working,
            Some("gemini") | Some("error") | Some("info") => State::Waiting,
            _ => State::Working,
        };
        status.state = Some(state);
        if state == State::Waiting {
            status.last_message = Some(truncate(&content_text(last), MESSAGE_CHARS)).filter(|t| !t.is_empty());
        }
        status
    }

    pub fn history(path: &Path) -> Option<Chat> {
        let (list, whole) = replay(path)?;
        let mut out = Vec::new();
        for m in list {
            let at = m["timestamp"].as_str();
            // Its record id: one written again (updated) replaces the earlier copy.
            let id = |part: &str| m["id"].as_str().map(|id| format!("{id}.{part}"));
            match m["type"].as_str() {
                Some("user") if is_real_prompt(&m) => push(&mut out, Role::User, &content_text(&m), at, id("text")),
                Some("gemini") => {
                    push(&mut out, Role::Agent, &content_text(&m), at, id("text"));
                    for (i, call) in m["toolCalls"].as_array().into_iter().flatten().enumerate() {
                        let name = call["name"].as_str().unwrap_or("tool");
                        push(&mut out, Role::Tool, &describe_tool(name, &call["args"]), at, id(&format!("tool{i}")));
                    }
                }
                Some("error") => push(&mut out, Role::Agent, &content_text(&m), at, id("text")),
                _ => {}
            }
        }
        Some(Chat { messages: keep_recent(out), whole })
    }
}

// ---------------------------------------------------------------------------------------------
// Goose (Block): one SQLite database for every session, `sessions.db` under
// `~/.local/share/goose/sessions/` (`%APPDATA%\Block\goose\data\sessions\` on Windows).
// Goose migrates its schema on open (version 18 at goose 1.59.0). This reader goes by the tables
// and columns it finds, not the version number: the core ones are required, and the queries
// adapt to the ones later versions added.

pub mod goose {
    use super::*;
    use std::collections::HashSet;

    /// `created_timestamp` is seconds, except in databases that wrote milliseconds; goose itself
    /// tells them apart with this threshold.
    const MS_THRESHOLD: i64 = 10_000_000_000;

    fn db() -> PathBuf {
        // Goose's own override: an absolute root whose `data` holds the sessions.
        if let Some(root) = std::env::var_os("GOOSE_PATH_ROOT").map(PathBuf::from).filter(|p| p.is_absolute()) {
            return root.join("data").join("sessions").join("sessions.db");
        }
        #[cfg(windows)]
        {
            std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .unwrap_or_else(|| home().join("AppData/Roaming"))
                .join("Block/goose/data/sessions/sessions.db")
        }
        #[cfg(not(windows))]
        {
            home().join(".local/share/goose/sessions/sessions.db")
        }
    }

    /// Changes whenever Goose writes (it uses write-ahead logging).
    pub fn stamp() -> Option<(u64, u64)> {
        let db = db();
        let wal = db.with_file_name("sessions.db-wal");
        Some((mtime_ms(&db)?, mtime_ms(&wal).unwrap_or(0)))
    }

    fn sql_str(s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    /// `None` when the query failed (busy, timed out, too large, not a database): not the same as
    /// no rows. No database at all is no rows.
    fn query_in(db: &Path, sql: &str) -> Option<Vec<Value>> {
        if !db.exists() {
            return Some(Vec::new());
        }
        crate::sqlite::query(db, sql).ok()
    }

    /// Which of the drifting columns this database has. The core columns (there since the first
    /// SQLite sessions) are required; the rest adapt the queries to the version on disk.
    struct Layout {
        /// `sessions.name` (v4+; before that the title lived in `description`).
        name: bool,
        description: bool,
        /// `sessions.session_type` (v5+): only `user` sessions are the CLI's own.
        session_type: bool,
        /// `sessions.archived_at` (v12+): archived sessions are done with.
        archived: bool,
        /// `sessions.parent_session_id` (v15+): a subagent's session isn't its parent's.
        parent: bool,
        /// `messages.message_id` (v7+): the stable entry id.
        message_id: bool,
        /// `messages.metadata_json` (v3+): marks messages goose itself hides.
        metadata: bool,
        /// `sessions.created_at`: dates a session with no messages yet.
        created: bool,
    }

    fn columns(db: &Path, table: &str) -> Option<HashSet<String>> {
        Some(
            query_in(db, &format!("SELECT name FROM pragma_table_info('{table}')"))?
                .into_iter()
                .filter_map(|r| r["name"].as_str().map(String::from))
                .collect(),
        )
    }

    /// The layout of `db`, or `None` when it can't be read or lacks the core tables and columns.
    fn layout(db: &Path) -> Option<Layout> {
        if !db.exists() {
            return None;
        }
        let tables: HashSet<String> = query_in(db, "SELECT name FROM sqlite_master WHERE type = 'table'")?
            .into_iter()
            .filter_map(|r| r["name"].as_str().map(String::from))
            .collect();
        if !(tables.contains("sessions") && tables.contains("messages")) {
            return None;
        }
        let sessions = columns(db, "sessions")?;
        let messages = columns(db, "messages")?;
        if !(sessions.contains("id") && sessions.contains("working_dir")) {
            return None;
        }
        if !(messages.contains("session_id")
            && messages.contains("role")
            && messages.contains("content_json")
            && messages.contains("created_timestamp"))
        {
            return None;
        }
        Some(Layout {
            name: sessions.contains("name"),
            description: sessions.contains("description"),
            session_type: sessions.contains("session_type"),
            archived: sessions.contains("archived_at"),
            parent: sessions.contains("parent_session_id"),
            message_id: messages.contains("message_id"),
            metadata: messages.contains("metadata_json"),
            created: sessions.contains("created_at"),
        })
    }

    /// A `created_timestamp` in epoch seconds, whether goose wrote seconds or milliseconds.
    fn normalized(ts: i64) -> u64 {
        u64::try_from(if ts > MS_THRESHOLD { ts / 1000 } else { ts }).unwrap_or(0)
    }

    /// The folder to match `sessions.working_dir` against. Goose stores its process's folder
    /// unchanged, which on Windows is never the canonicalized (`\\?\…`) form, so only Unix
    /// canonicalizes the query side.
    fn session_dir(cwd: &Path) -> String {
        #[cfg(windows)]
        let dir = cwd.to_path_buf();
        #[cfg(not(windows))]
        let dir = resolved(cwd);
        dir.to_string_lossy().into_owned()
    }

    /// The session there with the most recent activity, among those created or active since
    /// `since_secs`. `None` when the database couldn't be read.
    fn session_since(db: &Path, layout: &Layout, cwd: &Path, since_secs: u64) -> Option<Option<(String, String)>> {
        let dir = session_dir(cwd);
        let name_col = if layout.name {
            "s.name"
        } else if layout.description {
            "s.description"
        } else {
            "''"
        };
        let created_col = if layout.created { "s.created_at" } else { "NULL" };
        let mut filters = String::new();
        if layout.session_type {
            filters.push_str(" AND s.session_type = 'user'");
        }
        if layout.archived {
            filters.push_str(" AND s.archived_at IS NULL");
        }
        if layout.parent {
            filters.push_str(" AND s.parent_session_id IS NULL");
        }
        // Effective activity: the newest message's clock normalized to seconds (goose itself
        // tells seconds from milliseconds with this same threshold), or the session's creation
        // when it has no messages yet. Filtered and ordered in SQL, so a folder of older
        // millisecond-dated sessions can't crowd out a current seconds-dated one before Rust
        // ever sees it.
        let rows = query_in(
            db,
            &format!(
                "SELECT s.id AS id, {name_col} AS name, \
                 MAX(COALESCE(MAX(CASE WHEN m.created_timestamp > {MS_THRESHOLD} THEN m.created_timestamp / 1000 \
                                       ELSE m.created_timestamp END), 0), \
                     COALESCE(unixepoch({created_col}), 0)) AS active \
                 FROM sessions s LEFT JOIN messages m ON m.session_id = s.id \
                 WHERE s.working_dir = {} {filters} GROUP BY s.id HAVING active >= {since_secs} \
                 ORDER BY active DESC, s.rowid DESC LIMIT 1",
                sql_str(&dir)
            ),
        )?;
        // A process with no session activity since it started hasn't begun one yet (or continued an
        // old one without writing): don't show a stale session. `started_secs == 0` means "any".
        Some(rows.first().and_then(|p| Some((p["id"].as_str()?.to_string(), p["name"].as_str().unwrap_or("").to_string()))))
    }

    /// The readable blocks of a message's `content_json` (a JSON array of `{type, …}` blocks):
    /// text, a failed turn's `error.message` (provider failures, the turn limit), and the
    /// out-of-credits notification's `msg`. Other notifications (progress and the like) are not
    /// conversation.
    fn texts(content_json: &str) -> Vec<String> {
        let Ok(content) = serde_json::from_str::<Value>(content_json) else { return Vec::new() };
        content
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| match b["type"].as_str() {
                Some("text") => b["text"].as_str().map(String::from),
                Some("error") => b["message"].as_str().map(String::from),
                Some("systemNotification") if b["notificationType"] == "creditsExhausted" => b["msg"].as_str().map(String::from),
                _ => None,
            })
            .collect()
    }

    /// Whether the message holds a tool call: the turn is still going (or the call is waiting).
    fn has_tool_request(content_json: &str) -> bool {
        let Ok(content) = serde_json::from_str::<Value>(content_json) else { return false };
        content.as_array().is_some_and(|blocks| blocks.iter().any(|b| b["type"] == "toolRequest"))
    }

    /// Whether the message ends its turn in failure: an `error` block or the out-of-credits
    /// notification. A failed turn is your turn, with the error as its last message.
    fn has_terminal_error(content_json: &str) -> bool {
        let Ok(content) = serde_json::from_str::<Value>(content_json) else { return false };
        content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b["type"] == "error" || (b["type"] == "systemNotification" && b["notificationType"] == "creditsExhausted"))
        })
    }

    /// The first prompt you can see: `CLI Session` is goose's placeholder name, and an empty or
    /// hidden message isn't a title.
    fn first_user_text(db: &Path, session: &str, metadata: bool) -> Option<String> {
        let meta_col = if metadata { "metadata_json" } else { "NULL" };
        let rows = query_in(
            db,
            &format!(
                "SELECT content_json, {meta_col} AS meta FROM messages WHERE session_id = {} AND role = 'user' ORDER BY id LIMIT 5",
                sql_str(session)
            ),
        )?;
        rows.iter()
            .filter(|r| {
                r["meta"]
                    .as_str()
                    .and_then(|m| serde_json::from_str::<Value>(m).ok())
                    .and_then(|v| v.get("userVisible").and_then(Value::as_bool))
                    != Some(false)
            })
            .filter_map(|r| r["content_json"].as_str())
            .flat_map(texts)
            .find(|t| !t.trim().is_empty())
            .map(|t| truncate(t.lines().next().unwrap_or(&t), 80))
    }

    /// `status`, against the database at `db` (where a test puts its fixture). `None` when the
    /// database couldn't be read; an Idle status with no session when the lookup worked but this
    /// process has no session yet. Like `history`, only a session created or written since the
    /// process started counts: a resumed one writes nothing until its first prompt, and another
    /// session active just before the start isn't this process's.
    pub(crate) fn status_in(db: &Path, cwd: &Path, started_secs: u64) -> Option<SessionStatus> {
        let layout = layout(db)?;
        let Some((session, title)) = session_since(db, &layout, cwd, started_secs)? else {
            return Some(SessionStatus { state: Some(State::Idle), ..Default::default() });
        };
        let mut status = SessionStatus { session_id: Some(session.clone()), ..Default::default() };
        status.title =
            if title.trim().is_empty() || title == "CLI Session" { first_user_text(db, &session, layout.metadata) } else { Some(title) };

        // The newest few, so the newest by the clock wins even where seconds and milliseconds mix.
        let rows = query_in(
            db,
            &format!(
                "SELECT id, role, content_json, created_timestamp FROM messages WHERE session_id = {} ORDER BY id DESC LIMIT 8",
                sql_str(&session)
            ),
        )?;
        let last =
            rows.iter().max_by_key(|r| (r["created_timestamp"].as_i64().map(normalized).unwrap_or(0), r["id"].as_i64().unwrap_or(0)));
        let Some(last) = last else {
            status.state = Some(State::Idle);
            return Some(status);
        };
        status.since = last["created_timestamp"].as_i64().map(|t| normalized(t).saturating_mul(1000));
        let content = last["content_json"].as_str().unwrap_or("");
        // An assistant message with a tool call is mid-turn; one with only text is its reply.
        // A failed turn ends the same way, with the error as its last message.
        let done = last["role"] == "assistant" && (has_terminal_error(content) || !has_tool_request(content));
        status.state = Some(if done { State::Waiting } else { State::Working });
        if done {
            status.last_message = Some(truncate(&texts(content).join("\n"), MESSAGE_CHARS)).filter(|t| !t.is_empty());
            if status.last_message.is_none() {
                status.state = Some(State::Working);
            }
        }
        Some(status)
    }

    pub fn status(cwd: &Path, started_secs: u64) -> Option<SessionStatus> {
        status_in(&db(), cwd, started_secs)
    }

    /// The session's newest messages; each block keeps its message's id, so a tool call filled in
    /// later is the same entry updated.
    ///
    /// Only a session this process created or wrote since it started (`started_secs`, the same
    /// boundary as `status`): a recent session of an earlier process in the same folder isn't its
    /// conversation. A session it resumed shows once it writes to it.
    /// `None` when the database couldn't be read; a default (no session) when this process has
    /// none yet.
    pub fn history(cwd: &Path, started_secs: u64) -> Option<crate::history::History> {
        history_in(&db(), cwd, started_secs)
    }

    pub(crate) fn history_in(db: &Path, cwd: &Path, started_secs: u64) -> Option<crate::history::History> {
        let layout = layout(db)?;
        let Some((session, _)) = session_since(db, &layout, cwd, started_secs)? else { return Some(Default::default()) };
        let s = sql_str(&session);
        let id_col = if layout.message_id { "message_id" } else { "NULL AS message_id" };
        let meta_col = if layout.metadata { "metadata_json" } else { "NULL AS metadata_json" };
        // One statement, so one snapshot: the session's message count (its coverage) and the
        // window come from the same moment, and a message written meanwhile is in both or in
        // neither. In insertion order, which is the conversation's order whatever the clock wrote.
        let rows = query_in(
            db,
            &format!(
                "WITH recent AS (SELECT id, {id_col}, role, content_json, created_timestamp, {meta_col} FROM messages WHERE session_id = {s} ORDER BY id DESC LIMIT {LAST_MESSAGES}) \
                 SELECT (SELECT COUNT(*) FROM messages WHERE session_id = {s}) AS total, \
                 m.id AS rowid, m.message_id AS mid, m.role AS role, m.content_json AS content, \
                 m.created_timestamp AS at, m.metadata_json AS meta FROM recent m ORDER BY m.id"
            ),
        )?;
        // No rows: no messages at all (each recent message gives at least one row).
        let total = rows.first().and_then(|r| r["total"].as_u64()).unwrap_or(0) as usize;
        let mut out = Vec::new();
        for r in &rows {
            // Goose itself hides these from the conversation (compaction notes, hidden prompts).
            if let Some(meta) = r["meta"].as_str().and_then(|m| serde_json::from_str::<Value>(m).ok())
                && meta["userVisible"].as_bool() == Some(false)
            {
                continue;
            }
            let id = |i: usize| r["mid"].as_str().map(|m| format!("{m}.{i}")).or_else(|| r["rowid"].as_i64().map(|id| format!("{id}.{i}")));
            let at = r["at"].as_i64().map(|t| normalized(t).saturating_mul(1000)).filter(|t| *t > 0).map(crate::model::iso);
            let at = at.as_deref();
            let content: Value = r["content"].as_str().and_then(|c| serde_json::from_str(c).ok()).unwrap_or(Value::Null);
            let empty = Vec::new();
            let blocks = content.as_array().unwrap_or(&empty);
            for (i, b) in blocks.iter().enumerate() {
                match (r["role"].as_str(), b["type"].as_str()) {
                    (Some("user"), Some("text")) => push(&mut out, Role::User, b["text"].as_str().unwrap_or(""), at, id(i)),
                    (Some("assistant"), Some("text")) => push(&mut out, Role::Agent, b["text"].as_str().unwrap_or(""), at, id(i)),
                    (Some("assistant"), Some("error")) => push(&mut out, Role::Agent, b["message"].as_str().unwrap_or(""), at, id(i)),
                    (Some("assistant"), Some("systemNotification")) if b["notificationType"] == "creditsExhausted" => {
                        push(&mut out, Role::Agent, b["msg"].as_str().unwrap_or(""), at, id(i))
                    }
                    (Some("assistant"), Some("toolRequest")) => {
                        let call = &b["toolCall"]["value"];
                        let name = call["name"].as_str().unwrap_or("tool");
                        push(&mut out, Role::Tool, &describe_tool(name, &call["arguments"]), at, id(i));
                    }
                    _ => {}
                }
            }
        }
        let chat = Chat { messages: keep_recent(out), whole: total <= LAST_MESSAGES };
        Some(crate::history::History::of(&format!("goose:{session}"), chat))
    }
}

// ---------------------------------------------------------------------------------------------
// Grok Build: one directory per session,
// `$GROK_HOME/sessions/<percent-encoded cwd>/<sessionId>/` (default `~/.grok/sessions`).
// `updates.jsonl` is the authoritative transcript, an ACP `session/update` stream (a turn's
// prompt, the reply's chunks, its tool calls, then `turn_completed` on `_x.ai/session/update`);
// `summary.json` names the session under `info` (`id`, `cwd`), which is the match. Shapes are
// checked against grok-build's source (xai-org/grok-build) and real sessions.

pub mod grok {
    use super::*;

    fn root() -> PathBuf {
        std::env::var_os("GROK_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".grok")).join("sessions")
    }

    /// The working directory as Grok names its session folder: `urlencoding::encode(cwd)`
    /// (`/` → `%2F`, `:` → `%3A`); letters, digits and `-_.~` stay as they are. (A cwd whose
    /// encoding exceeds 255 bytes gets a hash-named folder instead; those sessions match
    /// through the full scan in `session_file_in`.)
    pub(crate) fn encode(cwd: &str) -> String {
        let mut out = String::with_capacity(cwd.len());
        for b in cwd.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    /// The session's `summary.json`.
    fn summary(session: &Path) -> Option<Value> {
        let bytes = fs::read(session.join("summary.json")).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// The `info.cwd` the session claims (the source of truth for the match).
    fn summary_cwd(summary: &Value) -> Option<&str> {
        summary.get("info")?.get("cwd")?.as_str()
    }

    /// Whether Grok hides the session from its own listings: an explicit `hidden`, else any
    /// `subagent…` kind (a helper's child session, stored in the same folder with its own
    /// `updates.jsonl`). Mirrors Grok's `Summary::is_hidden` exactly; headless sessions stay
    /// listable there, and here.
    fn is_hidden(summary: &Value) -> bool {
        if let Some(hidden) = summary.get("hidden").and_then(Value::as_bool) {
            return hidden;
        }
        summary.get("session_kind").and_then(Value::as_str).is_some_and(|k| k.starts_with("subagent"))
    }

    /// The summary's `info.cwd` against the agent's cwd, raw and resolved (a cwd seen through a
    /// symlink), so Windows paths match too.
    fn matches_folder(recorded: &str, cwd: &Path) -> bool {
        crate::transcripts::same_folder(recorded, cwd) || crate::transcripts::same_folder(recorded, &resolved(cwd))
    }

    pub fn session_file(cwd: &Path, started_secs: u64) -> Option<PathBuf> {
        session_file_in(&root(), cwd, started_secs)
    }

    /// The newest session on `cwd` the agent could have written: the encoded folder first (Grok
    /// names it `urlencoding::encode(cwd)`), every folder only when that has no match (a cwd
    /// Grok saw before a symlink changed, or a long cwd's hash-named folder). The session's own
    /// `info.cwd` decides; hidden (subagent) sessions never match.
    pub(crate) fn session_file_in(sessions: &Path, cwd: &Path, started_secs: u64) -> Option<PathBuf> {
        let started_ms = started_secs.saturating_sub(60) * 1000;
        let hunt = |dir: &Path| -> Option<(u64, PathBuf)> {
            fs::read_dir(dir)
                .ok()?
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .filter_map(|session| {
                    let log = session.join("updates.jsonl");
                    let m = mtime_ms(&log)?;
                    if m < started_ms {
                        return None;
                    }
                    let s = summary(&session)?;
                    if is_hidden(&s) {
                        return None;
                    }
                    matches_folder(summary_cwd(&s)?, cwd).then_some((m, log))
                })
                .max_by_key(|(m, _)| *m)
        };
        if let Some((_, log)) = hunt(&sessions.join(encode(&resolved(cwd).to_string_lossy()))) {
            return Some(log);
        }
        fs::read_dir(sessions)
            .ok()?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .filter_map(|dir| hunt(&dir))
            .max_by_key(|(m, _)| *m)
            .map(|(_, log)| log)
    }

    /// `params.update` of a session-update line: `session/update`, or Grok's own `_x.ai`
    /// extension updates (`task_completed`, `plan`, …).
    fn update(e: &Value) -> Option<&Value> {
        if !matches!(e["method"].as_str(), Some("session/update" | "_x.ai/session/update")) {
            return None;
        }
        let u = &e["params"]["update"];
        u.is_object().then_some(u)
    }

    /// When the line happened, in epoch ms: the agent's own clock first, else the line's own
    /// seconds.
    fn at_ms(e: &Value) -> Option<u64> {
        e["params"]["update"]["_meta"]["agentTimestampMs"]
            .as_u64()
            .or_else(|| e["params"]["_meta"]["agentTimestampMs"].as_u64())
            .or_else(|| e["timestamp"].as_u64().map(|s| s.saturating_mul(1000)))
    }

    /// Text of a message chunk: usually one `{"type": "text", "text": …}` block.
    fn chunk_text(update: &Value) -> String {
        let content = &update["content"];
        if let Some(blocks) = content.as_array() {
            blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n")
        } else if content["type"] == "text" {
            content["text"].as_str().unwrap_or_default().to_string()
        } else {
            String::new()
        }
    }

    /// A real prompt: the user's own words. Background-task completions arrive as
    /// `user_message_chunk` too, marked `hideFromScrollback`, for the model only.
    fn is_real_prompt(e: &Value) -> bool {
        let Some(u) = update(e) else { return false };
        if u["sessionUpdate"] != "user_message_chunk" || u["_meta"]["hideFromScrollback"].as_bool() == Some(true) {
            return false;
        }
        !chunk_text(u).trim().is_empty()
    }

    pub fn parse(path: &Path, mtime: u64) -> SessionStatus {
        let mut status = SessionStatus { since: Some(mtime), ..Default::default() };
        if let Some(head) = read_range(path, false, 128 * 1024) {
            for e in lines(&head) {
                if status.session_id.is_none()
                    && let Some(id) = e["params"]["sessionId"].as_str()
                {
                    status.session_id = Some(id.to_string());
                }
                if status.title.is_none()
                    && is_real_prompt(&e)
                    && let Some(u) = update(&e)
                {
                    status.title = Some(truncate(chunk_text(u).lines().next().unwrap_or(""), 80));
                }
                if status.session_id.is_some() && status.title.is_some() {
                    break;
                }
            }
        }
        // The session id is its directory's name.
        if status.session_id.is_none() {
            status.session_id = path.parent().and_then(|d| d.file_name()).and_then(|s| s.to_str()).map(String::from);
        }
        let Some(tail) = read_range(path, true, TAIL_BYTES) else { return status };
        // A turn ends with `turn_completed`; anything after it is the next turn starting. Every
        // turn — a real prompt or a hidden reminder, which always starts one — sets Working;
        // the model's thoughts count too, since a turn usually thinks before it writes. The last
        // message is the turn's final agent text: a new message starts at every update that
        // isn't another reply chunk (a tool call, a thought, the next prompt), as in `history`,
        // and `turn_completed` keeps the turn's text. The reset is lazy — trailing bookkeeping
        // after the final text (a hook run, a tool update) must not wipe it. `turn_completed`
        // carries no text on normal turns — only errors fill `agent_result`.
        // Cancel-rewind can take back a prompt before Grok's first activity. Its user chunk
        // may already be on disk, but Grok records neither turn_completed nor rewind_marker
        // for that cancellation. This transcript then reads Working until a later turn ends.
        let mut state: Option<State> = None;
        let mut reply = String::new();
        let mut last = String::new();
        let mut fresh = true;
        for e in lines(&tail) {
            let Some(u) = update(&e) else { continue };
            let su = u["sessionUpdate"].as_str();
            // A hidden reminder is invisible to the reply (as in `history`): no new agent text.
            let hidden = su == Some("user_message_chunk") && u["_meta"]["hideFromScrollback"].as_bool() == Some(true);
            if su == Some("turn_completed") {
                last = std::mem::take(&mut reply);
                if let Some(result) = u["agent_result"].as_str().filter(|r| !r.trim().is_empty()) {
                    last = result.to_string();
                }
                fresh = true;
            } else if su == Some("agent_message_chunk") {
                let t = chunk_text(u);
                if fresh {
                    reply = t;
                    fresh = false;
                } else {
                    reply.push_str(&t);
                }
            } else if !hidden {
                fresh = true;
            }
            let next = match su {
                Some("user_message_chunk") => Some(State::Working),
                Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call") => Some(State::Working),
                Some("turn_completed") => Some(State::Waiting),
                _ => None,
            };
            if let Some(s) = next {
                state = Some(s);
                status.since = at_ms(&e).or(status.since);
            }
        }
        status.state = Some(state.unwrap_or(State::Idle));
        if status.state == Some(State::Waiting) {
            status.last_message = Some(truncate(&last, MESSAGE_CHARS)).filter(|t| !t.is_empty());
        }
        status
    }

    pub fn history(path: &Path) -> Option<Chat> {
        let (entries, whole) = tail_lines(path, crate::history::TAIL_BYTES)?;
        let mut out = Vec::new();
        // One reply streams as many `agent_message_chunk` lines; they read as one message.
        let mut agent: Option<(String, Option<String>, Option<String>)> = None;
        let flush = |out: &mut Vec<crate::history::ChatMessage>, agent: &mut Option<(String, Option<String>, Option<String>)>| {
            if let Some((text, at, id)) = agent.take() {
                push(out, Role::Agent, &text, at.as_deref(), id);
            }
        };
        for (offset, e) in entries {
            let Some(u) = update(&e) else { continue };
            if u["sessionUpdate"] != "agent_message_chunk" {
                flush(&mut out, &mut agent);
            }
            let at = at_ms(&e).map(crate::model::iso);
            let at = at.as_deref();
            match u["sessionUpdate"].as_str() {
                Some("user_message_chunk") => {
                    if u["_meta"]["hideFromScrollback"].as_bool() == Some(true) {
                        continue;
                    }
                    push(&mut out, Role::User, &chunk_text(u), at, line_id(offset, 0));
                }
                Some("agent_message_chunk") => {
                    let t = chunk_text(u);
                    if t.trim().is_empty() {
                        continue;
                    }
                    match agent.as_mut() {
                        Some(a) => a.0.push_str(&t),
                        None => agent = Some((t, at.map(String::from), line_id(offset, 0))),
                    }
                }
                Some("tool_call") => {
                    let name = u["title"].as_str().unwrap_or("tool");
                    let input = u.get("rawInput").unwrap_or(&Value::Null);
                    push(&mut out, Role::Tool, &describe_tool(name, input), at, line_id(offset, 0));
                }
                Some("turn_completed") => {
                    if let Some(result) = u["agent_result"].as_str() {
                        push(&mut out, Role::Agent, result, at, line_id(offset, "result"));
                    }
                }
                _ => {}
            }
        }
        flush(&mut out, &mut agent);
        Some(Chat { messages: keep_recent(out), whole })
    }
}

// ---------------------------------------------------------------------------------------------
// Muse (Meta): an event log per session, `~/.local/share/muse/sessions/YYYY/MM/DD/<id>/session.jsonl`.
// The running process holds the session's `.session.lock` open, so it's matched exactly.

pub mod muse {
    use super::*;

    fn root() -> PathBuf {
        home().join(".local/share/muse/sessions")
    }

    /// The main session (not a subagent's) whose lock the process holds.
    pub fn open_session(pid: u32) -> Option<PathBuf> {
        let root = root();
        crate::platform::open_files(pid).into_iter().find(|p| is_main_lock(&root, p)).map(|p| p.with_file_name("session.jsonl"))
    }

    /// `<root>/YYYY/MM/DD/<id>/.session.lock`; a subagent's lock is deeper.
    pub(crate) fn is_main_lock(root: &Path, path: &Path) -> bool {
        path.file_name().is_some_and(|n| n == ".session.lock") && path.strip_prefix(root).is_ok_and(|rel| rel.components().count() == 5)
    }

    /// Events are recorded in microseconds.
    fn at_ms(e: &Value) -> Option<u64> {
        e["recorded_at"].as_u64().map(|us| us / 1000)
    }

    /// The session's own event (`runtime.session`): its kind (`run`, `approval`, …) and the event.
    fn event(e: &Value) -> Option<(&str, &Value)> {
        (e["payload_type"] == "runtime.session").then(|| (e["payload"]["kind"].as_str().unwrap_or(""), &e["payload"]["event"]))
    }

    /// A run (one turn) starts with your prompt and ends with `terminal`. A tool waiting for your
    /// approval is an `approval` `requested` with no `decision_applied` yet; Muse may first have
    /// a model review it, so it only counts as waiting on you once that review didn't approve it.
    pub fn parse(path: &Path, mtime: u64) -> SessionStatus {
        let mut status = SessionStatus { since: Some(mtime), ..Default::default() };
        // The title is the first prompt, near the start of the file.
        if let Some(head) = read_range(path, false, 256 * 1024) {
            status.title = lines(&head)
                .filter_map(|e| {
                    event(&e)
                        .filter(|(k, ev)| *k == "run" && ev["kind"] == "started")
                        .and_then(|(_, ev)| ev["prompt"].as_str().map(String::from))
                })
                .next()
                .map(|p| truncate(p.lines().next().unwrap_or(&p), 80));
        }
        let Some(text) = read_range(path, true, TAIL_BYTES) else { return status };
        let mut state = State::Idle;
        let mut reply: Option<String> = None;
        // Pending approvals: id → (question, under automated review).
        let mut pending: Vec<(String, String, bool)> = Vec::new();
        for e in lines(&text) {
            if e["stream"]["kind"] == "session" && status.session_id.is_none() {
                status.session_id = e["stream"]["id"].as_str().map(String::from);
            }
            let Some((kind, ev)) = event(&e) else { continue };
            let id = ev["pending_action_id"].as_str().unwrap_or("").to_string();
            match (kind, ev["kind"].as_str().unwrap_or("")) {
                ("run", "started") => {
                    state = State::Working;
                    reply = None;
                    status.since = at_ms(&e).or(status.since);
                    if status.title.is_none()
                        && let Some(p) = ev["prompt"].as_str()
                    {
                        status.title = Some(truncate(p.lines().next().unwrap_or(p), 80));
                    }
                }
                ("run", "assistant_message_committed") => reply = ev["text"].as_str().map(String::from),
                ("run", "terminal") => {
                    state = State::Waiting;
                    pending.clear();
                    status.since = at_ms(&e).or(status.since);
                }
                ("approval", "requested") => {
                    let tool = ev["tool_name"].as_str().unwrap_or("a tool");
                    let args = ev["raw_args"].as_str().unwrap_or("");
                    let q = if args.is_empty() { format!("Allow {tool}?") } else { format!("Allow {tool}: {}?", truncate(args, 200)) };
                    pending.push((id, q, false));
                }
                ("approval", "automated_review_started") => pending.iter_mut().filter(|p| p.0 == id).for_each(|p| p.2 = true),
                ("approval", "automated_review_completed") if ev["status"] != "approved" => {
                    pending.iter_mut().filter(|p| p.0 == id).for_each(|p| p.2 = false)
                }
                ("approval", "decision_applied") => pending.retain(|p| p.0 != id),
                _ => {}
            }
        }
        if let Some((_, question, _)) = pending.iter().find(|p| !p.2) {
            state = State::NeedsInput;
            status.question = Some(question.clone());
            // Muse's approval keys aren't Claude Code's: answer it in its terminal.
            status.question_kind = Some(crate::model::QuestionKind::Other);
        }
        if state == State::Waiting {
            status.last_message = reply.map(|t| truncate(&t, MESSAGE_CHARS));
        }
        status.state = Some(state);
        status
    }

    pub fn history(path: &Path) -> Option<Chat> {
        let (entries, whole) = tail_lines(path, crate::history::TAIL_BYTES)?;
        let mut out = Vec::new();
        for (offset, e) in entries {
            let Some(("run", ev)) = event(&e) else { continue };
            let at = at_ms(&e).map(crate::model::iso);
            let at = at.as_deref();
            match ev["kind"].as_str() {
                Some("started") => push(&mut out, Role::User, ev["prompt"].as_str().unwrap_or(""), at, line_id(offset, 0)),
                Some("assistant_message_committed") => {
                    push(&mut out, Role::Agent, ev["text"].as_str().unwrap_or(""), at, line_id(offset, 0))
                }
                Some("assistant_tool_calls_committed") => {
                    for (i, call) in ev["tool_calls"].as_array().into_iter().flatten().enumerate() {
                        let name = call["name"].as_str().unwrap_or("tool");
                        push(&mut out, Role::Tool, &describe_tool(name, &call["args"]), at, line_id(offset, i));
                    }
                }
                _ => {}
            }
        }
        Some(Chat { messages: keep_recent(out), whole })
    }
}

// ---------------------------------------------------------------------------------------------
// GitHub Copilot CLI: one directory per session, `$COPILOT_HOME/session-state/<id>/`
// (`~/.copilot` when unset), holding the session's append-only event log (`events.jsonl`)
// and its metadata (`workspace.yaml`, with the session's working directory). A resumed
// session appends to the same log, so one session is always one file. The running native
// process holds `inuse.<pid>.hold` in its session directory open and removes it on exit,
// so it's matched exactly (by filename, live ownership, and one match only); otherwise the
// newest session for the process's folder is guessed. `/clear` moves the marker to a new,
// still logless session directory, which reads as an empty conversation.
//
// Each line is an event envelope, `{id, timestamp, parentId, type, data}` with an optional
// `agentId` (a subagent's traffic: its parent's tool plumbing, skipped until a capture
// shows how its prompts surface) and `ephemeral` (never written to disk). The CLI never
// persists idle events, so waiting is read from the turn structure: a model round runs
// `turn_start`, message chunks, its tools, `turn_end`; a round that requested tools is
// never the final answer, even once the tools complete. An unanswered
// `permission.requested`, or an `ask_user` tool with no completion yet, is waiting on you
// instead. `abort`, `session.shutdown` and a cold `session.resume` abandon open tools and
// pending prompts; a resumed session that was still active keeps them.

pub mod copilot {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// Where the CLI keeps its files: `$COPILOT_HOME` (from the agent's own environment)
    /// replaces the whole path when set; a relative one resolves against the agent's working
    /// directory, as the CLI does.
    pub fn root_for_env(cwd: &Path, copilot_home: Option<&str>) -> PathBuf {
        match copilot_home.map(PathBuf::from) {
            Some(dir) if dir.is_absolute() => dir,
            Some(dir) => cwd.join(dir),
            None => home().join(".copilot"),
        }
    }

    /// `root_for_env` from this process's environment (the probe and tests).
    pub fn root_for(cwd: &Path) -> PathBuf {
        root_for_env(cwd, std::env::var("COPILOT_HOME").ok().as_deref())
    }

    /// The `workspace.yaml` keys this reader needs. The file is a flat `key: value` map (the
    /// CLI writes plain values; quotes are tolerated but never required).
    pub(crate) struct Workspace {
        pub(crate) cwd: Option<String>,
        pub(crate) name: Option<String>,
        pub(crate) updated_secs: u64,
    }

    pub(crate) fn read_workspace(path: &Path) -> Option<Workspace> {
        let mut ws = Workspace { cwd: None, name: None, updated_secs: 0 };
        for line in fs::read_to_string(path).ok()?.lines() {
            // Top-level keys only: an indented `cwd:` inside a block scalar must not win.
            if line.starts_with([' ', '\t']) {
                continue;
            }
            let Some((key, value)) = line.split_once(':') else { continue };
            let value = unquote(value.trim());
            match key.trim() {
                "cwd" => ws.cwd = Some(value),
                "name" => ws.name = Some(value),
                "updated_at" => ws.updated_secs = epoch_ms(&value).map(|ms| ms / 1000).unwrap_or(0),
                _ => {}
            }
        }
        Some(ws)
    }

    /// One pair of matching quotes off, when the value has them.
    fn unquote(value: &str) -> String {
        let quoted = value.len() >= 2 && value.starts_with(['\'', '"']) && value.ends_with(value.chars().next().unwrap_or('"'));
        if quoted { value[1..value.len() - 1].to_string() } else { value.to_string() }
    }

    /// The session `pid` owns: the CLI holds `inuse.<pid>.hold` in its session directory open
    /// while it runs. Exactly one match counts — a stale marker plus a live one after a pid
    /// reuse, or several live matches, is not an exact ownership, and the caller falls back
    /// to the folder guess (which keeps its ambiguity protection). `open` is what the
    /// process holds open now: on Unix the marker must be among them; where open files
    /// can't be read the marker must not predate the process (`started_secs == 0` skips
    /// that check). The log may not exist yet (a `/clear` session before its first write):
    /// its path still names the session.
    pub fn session_for_pid_in(root: &Path, pid: u32, started_secs: u64, open: &[PathBuf]) -> Option<PathBuf> {
        let want = format!("inuse.{pid}.hold");
        let mut found = None;
        for entry in fs::read_dir(root.join("session-state")).ok()?.flatten() {
            let marker = entry.path().join(&want);
            if marker.is_file() {
                if found.is_some() {
                    return None;
                }
                found = Some(marker);
            }
        }
        let marker = found?;
        if open.is_empty() {
            // No open-file evidence (Windows, or the lookup failed): a marker written before
            // its process started cannot be that process's.
            if started_secs != 0 && mtime_ms(&marker).unwrap_or(0) / 1000 < started_secs {
                return None;
            }
        } else if !open.iter().any(|p| same_file(p, &marker)) {
            return None;
        }
        Some(marker.with_file_name("events.jsonl"))
    }

    /// Whether two paths name the same file (the open-files list is canonicalized; the
    /// session root may not be).
    pub(crate) fn same_file(a: &Path, b: &Path) -> bool {
        a == b || fs::canonicalize(a).ok().zip(fs::canonicalize(b).ok()).is_some_and(|(x, y)| x == y)
    }

    /// The newest session for `cwd` with activity since the process started (a minute's
    /// tolerance, like the other readers): the fallback where no in-use marker names the pid.
    /// Recency comes from the log, whose appends outrun the metadata's `updated_at`.
    pub fn session_file_in(root: &Path, cwd: &Path, started_secs: u64) -> Option<PathBuf> {
        let want = resolved(cwd);
        let since = started_secs.saturating_sub(60);
        let mut best: Option<(u64, PathBuf)> = None;
        for entry in fs::read_dir(root.join("session-state")).ok()?.flatten() {
            let log = entry.path().join("events.jsonl");
            if !log.is_file() {
                continue;
            }
            let Some(ws) = read_workspace(&entry.path().join("workspace.yaml")) else { continue };
            let Some(wd) = ws.cwd.as_deref() else { continue };
            if resolved(Path::new(wd)) != want {
                continue;
            }
            let stamp = mtime_ms(&log).unwrap_or(0);
            if stamp / 1000 < since && ws.updated_secs < since {
                continue;
            }
            if best.as_ref().is_none_or(|(ms, _)| stamp >= *ms) {
                best = Some((stamp, log));
            }
        }
        best.map(|(_, log)| log)
    }

    pub fn session_file(cwd: &Path, started_secs: u64) -> Option<PathBuf> {
        session_file_in(&root_for(cwd), cwd, started_secs)
    }

    /// From the root agent (no `agentId`): a subagent's prompts and answers are the parent
    /// turn's tool plumbing, not the conversation.
    fn root_event(e: &Value) -> bool {
        e.get("agentId").is_none_or(|v| v.is_null())
    }

    fn at_ms(e: &Value) -> Option<u64> {
        e["timestamp"].as_str().and_then(epoch_ms)
    }

    /// What the pending permission prompt asks, from its request's kind.
    fn permission_question(data: &Value) -> String {
        let req = &data["permissionRequest"];
        let what = match req["kind"].as_str() {
            Some("shell") => req["fullCommandText"].as_str().unwrap_or("a command").to_string(),
            Some("write") => format!("writing {}", req["fileName"].as_str().unwrap_or("a file")),
            Some("read") => format!("reading {}", req["path"].as_str().unwrap_or("a file")),
            Some("mcp") => req["toolName"].as_str().unwrap_or("a tool").to_string(),
            Some("url") => req["url"].as_str().unwrap_or("a URL").to_string(),
            _ => "this action".to_string(),
        };
        format!("Allow {}?", truncate(&what, 200))
    }

    /// Whether a `user.message` carries something its human said: empty and memory-kept
    /// entries are bookkeeping, not the conversation.
    fn human_said(data: &Value) -> Option<&str> {
        if data["source"] == "memory" {
            return None;
        }
        data["content"].as_str().filter(|t| !t.trim().is_empty())
    }

    /// A session's state from its event log: your prompt, a model round, or a tool call
    /// starting means working. A round that requested tools is never the final answer, even
    /// once the tools complete; a round that didn't is waiting with the last reply (or idle
    /// when it said nothing). An unanswered `permission.requested`, or an `ask_user` tool
    /// with no completion yet, is waiting on you. `abort`, `session.shutdown` and a cold
    /// `session.resume` abandon open tools and pending prompts. A log with no recognized
    /// event (a format newer than this reader) is unknown, never misread; a session with
    /// nothing written yet is idle.
    pub fn parse(path: &Path, mtime: u64) -> SessionStatus {
        let mut status = SessionStatus { since: Some(mtime), ..Default::default() };
        status.session_id = path.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().into_owned());
        if let Some(dir) = path.parent()
            && let Some(ws) = read_workspace(&dir.join("workspace.yaml"))
            && let Some(name) = ws.name.filter(|n| !n.trim().is_empty())
        {
            status.title = Some(truncate(name.lines().next().unwrap_or(&name), 80));
        }
        if status.title.is_none()
            && let Some(head) = read_range(path, false, 256 * 1024)
        {
            status.title = lines(&head)
                .filter(|e| root_event(e) && e["type"] == "user.message")
                .filter_map(|e| human_said(&e["data"]).map(String::from))
                .next()
                .map(|p| truncate(p.lines().next().unwrap_or(&p), 80));
        }
        let Some(text) = read_range(path, true, TAIL_BYTES) else {
            status.state = Some(State::Idle);
            return status;
        };
        let mut state = State::Idle;
        let mut reply: Option<String> = None;
        let mut anchored = false;
        let mut recognized = false;
        let mut round_tools = false;
        // Open tool calls: tool id → unit. An `ask_user` also records its question.
        let mut open: HashSet<String> = HashSet::new();
        let mut asked: HashMap<String, (String, u64)> = HashMap::new();
        // Pending permission prompts: request id → (question, asked at, tool call).
        let mut pending: HashMap<String, (String, u64, Option<String>)> = HashMap::new();
        for e in lines(&text) {
            if !root_event(&e) {
                continue;
            }
            let data = &e["data"];
            let at = at_ms(&e);
            match e["type"].as_str() {
                Some("user.message") => {
                    recognized = true;
                    state = State::Working;
                    reply = None;
                    anchored = false;
                    status.since = at.or(status.since);
                }
                Some("assistant.message") => {
                    recognized = true;
                    if let Some(text) = data["content"].as_str().filter(|t| !t.trim().is_empty()) {
                        reply = Some(text.to_string());
                        status.since = at.or(status.since);
                    }
                    if data["toolRequests"].as_array().is_some_and(|r| !r.is_empty()) {
                        round_tools = true;
                        state = State::Working;
                        anchored = false;
                        status.since = at.or(status.since);
                    }
                }
                Some("assistant.turn_start") => {
                    recognized = true;
                    // A new model round: the previous round's tools all resolved (their
                    // results feed this call), so anything still open is abandoned.
                    open.clear();
                    asked.clear();
                    round_tools = false;
                    state = State::Working;
                    anchored = false;
                    status.since = at.or(status.since);
                }
                Some("assistant.turn_end") => {
                    recognized = true;
                    if !round_tools {
                        state = State::Waiting;
                        status.since = at.or(status.since);
                    }
                }
                Some("tool.execution_start") => {
                    recognized = true;
                    if let Some(id) = data["toolCallId"].as_str() {
                        open.insert(id.to_string());
                        if data["toolName"] == "ask_user"
                            && let Some(question) = data["arguments"]["message"].as_str().filter(|t| !t.trim().is_empty())
                        {
                            asked.insert(id.to_string(), (truncate(question, 200), at.unwrap_or(0)));
                        }
                    }
                    state = State::Working;
                    anchored = false;
                    status.since = at.or(status.since);
                }
                Some("tool.execution_complete") => {
                    recognized = true;
                    if let Some(id) = data["toolCallId"].as_str() {
                        open.remove(id);
                        asked.remove(id);
                        // A finished tool can't still await approval.
                        pending.retain(|_, (_, _, tool)| tool.as_deref() != Some(id));
                    }
                }
                Some("permission.requested") => {
                    recognized = true;
                    if let Some(id) = data["requestId"].as_str() {
                        let tool = data["permissionRequest"]["toolCallId"].as_str().map(String::from);
                        pending.insert(id.to_string(), (permission_question(data), at.unwrap_or(0), tool));
                    }
                }
                Some("permission.completed") => {
                    recognized = true;
                    if let Some(id) = data["requestId"].as_str() {
                        pending.remove(id);
                    }
                }
                // A confirmed cancellation ends the turn: nothing is open or pending any
                // more, and the session rests until the next prompt.
                Some("abort") => {
                    recognized = true;
                    open.clear();
                    asked.clear();
                    pending.clear();
                    round_tools = false;
                    state = State::Idle;
                    status.since = at.or(status.since);
                }
                Some("session.task_complete") => {
                    recognized = true;
                    if let Some(summary) = data["summary"].as_str().filter(|t| !t.trim().is_empty()) {
                        reply = Some(summary.to_string());
                    }
                    if open.is_empty() {
                        state = State::Waiting;
                        anchored = true;
                        status.since = at.or(status.since);
                    }
                }
                // A session's end abandons whatever it left open and rests; a cold
                // resume starts clean, while one that was still active (or explicitly
                // continues pending work) keeps everything, including its state.
                Some("session.shutdown") => {
                    recognized = true;
                    open.clear();
                    asked.clear();
                    pending.clear();
                    round_tools = false;
                    state = State::Idle;
                }
                Some("session.resume") => {
                    recognized = true;
                    if data["sessionWasActive"].as_bool() != Some(true) && data["continuePendingWork"].as_bool() != Some(true) {
                        open.clear();
                        asked.clear();
                        pending.clear();
                        round_tools = false;
                        state = State::Idle;
                    }
                }
                // Lifecycle bookkeeping: recognized, but says nothing about this turn. A
                // session error is deliberately not terminal: retries aren't visible here,
                // and whatever follows decides.
                Some(
                    "session.start"
                    | "session.error"
                    | "session.model_change"
                    | "session.auto_mode_resolved"
                    | "session.permissions_changed"
                    | "session.usage_record"
                    | "session.usage_checkpoint"
                    | "instruction.update"
                    | "system.message"
                    | "human_response.recorded"
                    | "model.turn_started"
                    | "model.turn_ended"
                    | "model.message"
                    | "model.response"
                    | "model.messages_snapshot"
                    | "model.model_call_started"
                    | "model.model_call_success"
                    | "model.captured_assignment_context",
                ) => recognized = true,
                _ => {}
            }
        }
        if !recognized {
            // Nothing the reader knows: an empty log is a session with nothing in it yet,
            // anything else a format newer than this reader.
            status.state = Some(if text.trim().is_empty() { State::Idle } else { State::Unknown });
            return status;
        }
        if let Some((_, (question, asked, _))) = pending.iter().max_by_key(|(_, (_, at, _))| at) {
            status.state = Some(State::NeedsInput);
            status.question = Some(question.clone());
            // Copilot's approval keys aren't Lantern's: answer it in its terminal.
            status.question_kind = Some(crate::model::QuestionKind::Other);
            status.since = Some(*asked).filter(|at| *at > 0).or(status.since);
        } else if let Some((_, (question, asked))) = asked.iter().max_by_key(|(_, (_, at))| at) {
            status.state = Some(State::NeedsInput);
            status.question = Some(question.clone());
            status.question_kind = Some(crate::model::QuestionKind::Other);
            status.since = Some(*asked).filter(|at| *at > 0).or(status.since);
        } else if !open.is_empty() {
            status.state = Some(State::Working);
        } else {
            // A turn that ended silently is over with nothing to show; a completed task
            // with nothing to show still finished.
            if state == State::Waiting && reply.as_ref().is_none_or(|r| r.trim().is_empty()) && !anchored {
                state = State::Idle;
            }
            if state == State::Waiting || state == State::Idle {
                status.last_message = reply.map(|t| truncate(&t, MESSAGE_CHARS));
            }
            status.state = Some(state);
        }
        status
    }

    pub fn history(path: &Path) -> Option<Chat> {
        let (entries, whole) = tail_lines(path, crate::history::TAIL_BYTES)?;
        let mut out = Vec::new();
        for (offset, e) in entries {
            if !root_event(&e) {
                continue;
            }
            let at = at_ms(&e).map(crate::model::iso);
            let at = at.as_deref();
            let data = &e["data"];
            match e["type"].as_str() {
                // `content` is what was said; `transformedContent` wraps it for the model.
                // Empty and memory-kept entries are bookkeeping, not the conversation.
                Some("user.message") => {
                    if let Some(text) = human_said(data) {
                        push(&mut out, Role::User, text, at, line_id(offset, 0));
                    }
                }
                Some("assistant.message") => {
                    if let Some(text) = data["content"].as_str().filter(|t| !t.trim().is_empty()) {
                        push(&mut out, Role::Agent, text, at, line_id(offset, 0));
                    }
                    for (i, call) in data["toolRequests"].as_array().into_iter().flatten().enumerate() {
                        let name = call["name"].as_str().unwrap_or("tool");
                        push(&mut out, Role::Tool, &describe_tool(name, &call["arguments"]), at, line_id(offset, i + 1));
                    }
                }
                _ => {}
            }
        }
        Some(Chat { messages: keep_recent(out), whole })
    }
}
