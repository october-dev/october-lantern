//! Optional hooks for exact agent state.
//!
//! - `lantern-engine hook claude` is a Claude Code hook command (reads the hook JSON on stdin).
//! - `lantern-engine hook codex` is a Codex hook command (reads the hook JSON on stdin) or,
//!   when given a JSON argument, a legacy Codex `notify` program.
//!
//! Each writes the latest event for its session to the events folder, which the scanner reads.
//! `hooks install` / `uninstall` edit `~/.claude/settings.json`, `~/.codex/hooks.json` and
//! `~/.codex/config.toml`, backing them up first.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::history::describe_tool;
use crate::model::{ChoiceOption, ChoiceQuestion, Choices, QuestionKind, SessionStatus, State, truncate};
use crate::transcripts::home;

pub fn support_dir() -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("LANTERN_TEST_PROFILE").map(PathBuf::from).filter(|p| p.is_absolute()) {
        return path;
    }
    crate::platform::data_dir("October Lantern")
}

pub fn events_dir() -> PathBuf {
    support_dir().join("events")
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The latest thing a hook said about a session, already reduced to Lantern's vocabulary.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HookEvent {
    pub source: String,
    pub state: State,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    /// The agent's last message (Stop / agent-turn-complete).
    pub message: Option<String>,
    /// What it's asking, for `NeedsInput`.
    pub question: Option<String>,
    pub question_kind: Option<QuestionKind>,
    /// The full request behind `question` (a permission prompt's whole command).
    pub question_detail: Option<String>,
    /// Identifies one permission prompt, so Allow/Deny can't answer a later one.
    pub prompt_id: Option<String>,
    /// The options Lantern offers for it (Claude's own questions, a permission's "always").
    #[serde(default)]
    pub choices: Option<Choices>,
    pub transcript_path: Option<String>,
    /// Process ids above the hook command, nearest first. The agent is one of them.
    pub ancestors: Vec<u32>,
    /// When the session entered this state. A repeat of the same state (Stop, then Claude's idle
    /// reminder) keeps the first time, so one finished turn stays one inbox item.
    pub at: u64,
}

impl HookEvent {
    pub fn status(&self) -> SessionStatus {
        SessionStatus {
            state: Some(self.state),
            since: Some(self.at),
            question: self.question.clone(),
            question_kind: self.question_kind,
            question_detail: self.question_detail.clone(),
            prompt_id: self.prompt_id.clone(),
            choices: self.choices.clone(),
            last_message: self.message.clone(),
            session_id: self.session_id.clone(),
            title: None,
        }
    }
}

fn event_path(source: &str, session_id: Option<&str>, ancestors: &[u32]) -> PathBuf {
    let id = session_id.map(String::from).unwrap_or_else(|| format!("pid{}", ancestors.first().unwrap_or(&0)));
    let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    events_dir().join(format!("{source}-{safe}.json"))
}

fn write_event(ev: &HookEvent) -> Result<()> {
    fs::create_dir_all(events_dir())?;
    let path = event_path(&ev.source, ev.session_id.as_deref(), &ev.ancestors);
    let ev = continue_turn(read_event(&path).as_ref(), ev.clone());
    write_atomic(&path, &serde_json::to_vec(&ev)?)
}

/// Claude repeats itself: `Stop` and, a minute later, an idle reminder describe the same finished
/// turn; a permission prompt is announced by `PermissionRequest` and again by a notification. A
/// repeat keeps the earlier event's time, so it doesn't become a new turn. A permission request
/// is never a repeat (see below).
pub(crate) fn continue_turn(prev: Option<&HookEvent>, mut ev: HookEvent) -> HookEvent {
    let Some(prev) = prev else { return ev };
    // Every PermissionRequest is a new prompt, even for a command that looks the same: its
    // prompt id must never identify an earlier request.
    if ev.prompt_id.is_some() {
        return ev;
    }
    let same = (ev.source == "claude" || ev.source == "codex")
        && prev.state == ev.state
        && prev.question_kind == ev.question_kind
        && (ev.question.is_none() || prev.question == ev.question)
        && (ev.message.is_none() || prev.message == ev.message);
    if same {
        ev.at = prev.at;
        ev.question = ev.question.or(prev.question.clone());
        ev.question_detail = ev.question_detail.or(prev.question_detail.clone());
        ev.prompt_id = prev.prompt_id.clone().or(ev.prompt_id);
        ev.choices = ev.choices.or(prev.choices.clone());
        ev.message = ev.message.or(prev.message.clone());
    }
    ev
}

fn read_event(path: &Path) -> Option<HookEvent> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Entry point for `lantern-engine hook <source> [json]`. Never fails loudly: a broken hook
/// must not get in the agent's way.
pub fn run_hook(source: &str, arg: Option<String>) {
    let result = (|| -> Result<()> {
        match source {
            "claude" => {
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input)?;
                let v: Value = serde_json::from_str(&input)?;
                if let Some(ev) = claude_event(&v) {
                    write_event(&ev)?;
                }
                Ok(())
            }
            "codex" => match arg {
                Some(raw) => {
                    chain_previous_codex_notify(&raw);
                    let v: Value = serde_json::from_str(&raw)?;
                    let state = if v["type"] == "agent-turn-complete" { State::Waiting } else { State::Unknown };
                    write_event(&HookEvent {
                        source: "codex".into(),
                        state,
                        session_id: v["thread-id"].as_str().map(String::from),
                        cwd: v["cwd"].as_str().map(String::from),
                        message: v["last-assistant-message"].as_str().map(|t| truncate(t, 2000)),
                        question: None,
                        question_kind: None,
                        question_detail: None,
                        prompt_id: None,
                        choices: None,
                        transcript_path: None,
                        ancestors: crate::procs::ancestors_of(std::process::id()),
                        at: now_ms(),
                    })
                }
                None => {
                    let mut input = String::new();
                    std::io::stdin().read_to_string(&mut input)?;
                    let v: Value = serde_json::from_str(&input)?;
                    if let Some(ev) = codex_hook_event(&v) {
                        write_event(&ev)?;
                    }
                    Ok(())
                }
            },
            other => bail!("unknown hook source {other}"),
        }
    })();
    if let Err(e) = result {
        eprintln!("lantern hook: {e:#}");
    }
}

/// Reduces one Claude Code hook payload to an event, or `None` for events that say nothing about
/// whether the session needs you.
pub(crate) fn claude_event(v: &Value) -> Option<HookEvent> {
    let ancestors = crate::procs::ancestors_of(std::process::id());
    let session_id = v["session_id"].as_str().map(String::from);
    let at = now_ms();
    let mut detail = None;
    let mut choices = None;
    let (state, question, question_kind, message) = match v["hook_event_name"].as_str().unwrap_or("") {
        // The moment Claude asks, with the tool and its whole input.
        "PermissionRequest" => match v["tool_name"].as_str().unwrap_or("a tool") {
            // Claude's own question for you, asked through the permission prompt.
            "AskUserQuestion" => match choice_questions(&v["tool_input"]) {
                Some(questions) => {
                    let question = question_line(&questions);
                    choices = Some(Choices { questions, always: None });
                    (State::NeedsInput, Some(question), Some(QuestionKind::Choice), None)
                }
                None => (State::NeedsInput, Some("Claude is asking you something".into()), Some(QuestionKind::Other), None),
            },
            "ExitPlanMode" => {
                detail = v["tool_input"]["plan"].as_str().map(full_text);
                (State::NeedsInput, Some("Its plan is ready. Start on it?".into()), Some(QuestionKind::Plan), None)
            }
            tool => {
                let (question, full) = permission_question(tool, &v["tool_input"]);
                detail = full;
                choices = always_option(&v["permission_suggestions"]).map(|always| Choices { questions: Vec::new(), always: Some(always) });
                (State::NeedsInput, Some(question), Some(QuestionKind::Permission), None)
            }
        },
        "Notification" => match v["notification_type"].as_str().unwrap_or("") {
            // Fires only after the prompt has waited ~6 s; PermissionRequest already covered it,
            // unless this is a prompt PermissionRequest doesn't fire for (a sandboxed network request).
            // Also when the request's own event was never recorded or a later event replaced it
            // (another tool call finishing): the prompt is still on screen, so it gets a card.
            "permission_prompt" => {
                let already = read_event(&event_path("claude", session_id.as_deref(), &ancestors))
                    .is_some_and(|e| e.state == State::NeedsInput && e.question_kind == Some(QuestionKind::Permission));
                if already {
                    return None;
                }
                let pending = v["transcript_path"].as_str().and_then(|p| crate::transcripts::pending_tool_call(Path::new(p)));
                let question = match &pending {
                    Some((tool, input)) => {
                        let (question, full) = permission_question(tool, input);
                        detail = full;
                        Some(question)
                    }
                    None => v["message"].as_str().map(String::from),
                };
                (State::NeedsInput, question, Some(QuestionKind::Permission), None)
            }
            "idle_prompt" => (State::Waiting, None, None, None),
            "elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input" => {
                (State::NeedsInput, v["message"].as_str().map(String::from), Some(QuestionKind::Other), None)
            }
            // Sign-in, elicitation bookkeeping, quota notices: nothing about the turn.
            _ => return None,
        },
        "Stop" => (State::Waiting, None, None, v["last_assistant_message"].as_str().map(|t| truncate(t, 2000))),
        // UserPromptSubmit, PostToolUse, PostToolUseFailure: Claude is at work.
        _ => (State::Working, None, None, None),
    };
    let asks = v["hook_event_name"] == "PermissionRequest" || v["notification_type"] == "permission_prompt";
    let prompt_id = (asks && question_kind.is_some_and(QuestionKind::answered_with_keys)).then(|| {
        use sha2::Digest;
        let h = sha2::Sha256::digest(format!("{}|{}|{}|{at}", session_id.as_deref().unwrap_or(""), v["tool_name"], v["tool_input"]));
        h[..8].iter().map(|b| format!("{b:02x}")).collect::<String>()
    });
    Some(HookEvent {
        source: "claude".into(),
        state,
        session_id,
        cwd: v["cwd"].as_str().map(String::from),
        message,
        question,
        question_kind,
        question_detail: detail,
        prompt_id,
        choices,
        transcript_path: v["transcript_path"].as_str().map(String::from),
        ancestors,
        at,
    })
}

/// Reduces one Codex `hooks.json` payload to an event, or `None` for events that say nothing
/// about whether the session needs you.
pub(crate) fn codex_hook_event(v: &Value) -> Option<HookEvent> {
    let ancestors = crate::procs::ancestors_of(std::process::id());
    let session_id = v["session_id"].as_str().map(String::from);
    let at = now_ms();
    let mut detail = None;
    let (state, question, question_kind, message) = match v["hook_event_name"].as_str().unwrap_or("") {
        "PermissionRequest" => {
            let tool = v["tool_name"].as_str().unwrap_or("a tool");
            let (question, full) = permission_question(tool, &v["tool_input"]);
            detail = full;
            (State::NeedsInput, Some(question), Some(QuestionKind::Permission), None)
        }
        "Stop" => (State::Waiting, None, None, v["last_assistant_message"].as_str().map(|t| truncate(t, 2000))),
        "UserPromptSubmit" | "PostToolUse" | "PostToolUseFailure" => (State::Working, None, None, None),
        _ => return None,
    };
    let asks = v["hook_event_name"] == "PermissionRequest";
    let prompt_id = (asks && question_kind.is_some_and(QuestionKind::answered_with_keys)).then(|| {
        use sha2::Digest;
        let h = sha2::Sha256::digest(format!("{}|{}|{}|{at}", session_id.as_deref().unwrap_or(""), v["tool_name"], v["tool_input"]));
        h[..8].iter().map(|b| format!("{b:02x}")).collect::<String>()
    });
    Some(HookEvent {
        source: "codex".into(),
        state,
        session_id,
        cwd: v["cwd"].as_str().map(String::from),
        message,
        question,
        question_kind,
        question_detail: detail,
        prompt_id,
        choices: None,
        transcript_path: v["transcript_path"].as_str().map(String::from),
        ancestors,
        at,
    })
}

/// The questions in an AskUserQuestion call, when the terminal can answer them with number keys
/// (at most nine options each).
pub(crate) fn choice_questions(input: &Value) -> Option<Vec<ChoiceQuestion>> {
    let text = |v: &Value| v.as_str().map(str::trim).filter(|t| !t.is_empty()).map(String::from);
    let questions: Vec<ChoiceQuestion> = input["questions"]
        .as_array()?
        .iter()
        .map(|q| {
            Some(ChoiceQuestion {
                question: text(&q["question"])?,
                header: text(&q["header"]),
                multi_select: q["multiSelect"].as_bool().unwrap_or(false),
                options: q["options"]
                    .as_array()?
                    .iter()
                    .map(|o| {
                        Some(ChoiceOption {
                            label: text(&o["label"])?,
                            description: text(&o["description"]),
                            preview: text(&o["preview"]).map(|p| p.chars().take(4000).collect()),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?,
            })
        })
        .collect::<Option<_>>()?;
    let usable = !questions.is_empty() && questions.iter().all(|q| (1..=9).contains(&q.options.len()));
    usable.then_some(questions)
}

/// One line for the inbox: the first question, and how many more.
pub(crate) fn question_line(questions: &[ChoiceQuestion]) -> String {
    let first = truncate(&questions[0].question, 200);
    match questions.len() {
        1 => first,
        n => format!("{first} (+{} more)", n - 1),
    }
}

/// What the terminal's second option says when Claude offers "don't ask again" for a permission
/// (it does whenever the hook carries suggestions).
/// "Permission to run Bash · rm -rf …", and the request in full for **Show full request**.
fn permission_question(tool: &str, input: &Value) -> (String, Option<String>) {
    match input["command"].as_str() {
        Some(c) => (format!("Permission to run {tool} · {}", one_line(c)), Some(full_text(c))),
        None => (
            format!("Permission to run {}", describe_tool(tool, input)),
            serde_json::to_string_pretty(input).ok().filter(|t| t != "null").map(|t| full_text(&t)),
        ),
    }
}

fn always_option(suggestions: &Value) -> Option<String> {
    let first = suggestions.as_array()?.first()?;
    Some(match first["type"].as_str().unwrap_or("") {
        "addRules" => match first["rules"][0]["ruleContent"].as_str() {
            Some(rule) => format!("Always allow {}", truncate(rule, 60)),
            None => "Always allow this".into(),
        },
        "addDirectories" => "Always allow this folder".into(),
        "setMode" => "Allow all edits this session".into(),
        _ => "Don't ask again".into(),
    })
}

/// The first line of a command, saying how much is left out.
fn one_line(c: &str) -> String {
    let c = c.trim();
    let first = c.lines().next().unwrap_or("");
    let more = c.lines().count().saturating_sub(1);
    let line = truncate(first, 200);
    match more {
        0 => line,
        1 => format!("{line} (+1 more line)"),
        n => format!("{line} (+{n} more lines)"),
    }
}

/// A request in full, up to a size that fits in a hook event; says so when it's cut.
fn full_text(t: &str) -> String {
    const MAX: usize = 20_000;
    let n = t.chars().count();
    if n <= MAX {
        return t.to_string();
    }
    let kept: String = t.chars().take(MAX).collect();
    format!("{kept}\n… {} more characters not shown. Check the terminal before allowing.", n - MAX)
}

/// The current permission prompt for the agent with this pid, from its hook events: what
/// Allow/Deny checks right before pressing a key.
pub fn current_prompt(pid: u32) -> Option<String> {
    read_events()
        .into_iter()
        .filter(|e| e.ancestors.contains(&pid))
        .max_by_key(|e| e.at)
        .filter(|e| e.state == State::NeedsInput && e.question_kind.is_some_and(QuestionKind::answered_with_keys))
        .and_then(|e| e.prompt_id)
}

/// Latest hook event per session, dropping files older than a day.
pub fn read_events() -> Vec<HookEvent> {
    let Ok(dir) = fs::read_dir(events_dir()) else { return Vec::new() };
    let cutoff = now_ms().saturating_sub(24 * 3600 * 1000);
    dir.flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let ev = read_event(&e.path())?;
            if ev.at < cutoff {
                let _ = fs::remove_file(e.path());
                return None;
            }
            Some(ev)
        })
        .collect()
}

// ---------- install / uninstall ----------

const CLAUDE_EVENTS: [&str; 6] = ["PermissionRequest", "Notification", "Stop", "UserPromptSubmit", "PostToolUse", "PostToolUseFailure"];
const CODEX_EVENTS: [&str; 4] = ["PermissionRequest", "Stop", "UserPromptSubmit", "PostToolUse"];

fn hook_binary() -> PathBuf {
    support_dir().join("bin").join(format!("lantern-engine{}", std::env::consts::EXE_SUFFIX))
}

/// Hooks run Lantern's own copy of the engine, so moving, updating or deleting the app never
/// leaves the agents calling a missing program.
fn install_hook_binary() -> Result<PathBuf> {
    let dest = hook_binary();
    fs::create_dir_all(dest.parent().unwrap())?;
    let exe = std::env::current_exe()?.canonicalize()?;
    let tmp = dest.with_extension("new");
    let _ = fs::remove_file(&tmp);
    fs::copy(&exe, &tmp)?;
    if cfg!(windows) {
        // A running program can't be replaced on Windows, but it can be renamed: move the old
        // copy aside (an agent's hook may be running it) and clear out ones no longer running.
        let bin = dest.parent().unwrap();
        for old in fs::read_dir(bin).into_iter().flatten().flatten() {
            if old.file_name().to_string_lossy().starts_with("lantern-engine.old-") {
                let _ = fs::remove_file(old.path());
            }
        }
        if dest.exists() {
            fs::rename(&dest, bin.join(format!("lantern-engine.old-{}", uuid::Uuid::new_v4().simple())))?;
        }
    }
    fs::rename(&tmp, &dest)?;
    Ok(dest)
}

/// Lantern's own copy of the engine, up to date with this one, for programs that outlive the app
/// (hooks, and Lantern's sessions on Windows): an update or reinstall never has to replace a
/// program that's running.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn engine_copy() -> Result<PathBuf> {
    let dest = hook_binary();
    let exe = std::env::current_exe()?.canonicalize()?;
    if exe == dest || (dest.exists() && fs::read(&exe).ok() == fs::read(&dest).ok()) {
        return Ok(dest);
    }
    install_hook_binary()
}

/// Keeps the hooks' copy of the engine in step with the app (called when the app starts).
pub fn refresh_hook_binary() {
    let dest = hook_binary();
    if !dest.exists() {
        return;
    }
    let Ok(exe) = std::env::current_exe().and_then(|e| e.canonicalize()) else { return };
    if exe == dest {
        return;
    }
    if fs::read(&exe).ok() != fs::read(&dest).ok() {
        let _ = install_hook_binary();
    }
}

/// The Claude Code hook command. On Windows it has to work whether Claude Code runs it in Git Bash
/// or in Command Prompt, so it is just the quoted program (no `\`, `"` or `$` can appear in it).
#[cfg(windows)]
pub(crate) fn claude_hook_command(engine: &Path) -> String {
    format!("\"{}\" hook claude", engine.display())
}

/// The Codex `hooks.json` command (reads hook JSON on stdin).
#[cfg(windows)]
pub(crate) fn codex_hook_command(engine: &Path) -> String {
    format!("\"{}\" hook codex", engine.display())
}

/// The Codex `notify` program; Codex appends the event JSON as the last argument.
#[cfg(windows)]
pub(crate) fn codex_notify_command(engine: &Path) -> Vec<String> {
    vec![engine.to_string_lossy().into_owned(), "hook".into(), "codex".into()]
}

/// The Claude Code hook command: does nothing (successfully) if Lantern has been removed.
#[cfg(unix)]
pub(crate) fn claude_hook_command(engine: &Path) -> String {
    let q = shell_quote(engine);
    format!("[ -x {q} ] && {q} hook claude; exit 0")
}

/// The Codex `hooks.json` command (reads hook JSON on stdin): does nothing if Lantern was removed.
#[cfg(unix)]
pub(crate) fn codex_hook_command(engine: &Path) -> String {
    let q = shell_quote(engine);
    format!("[ -x {q} ] && {q} hook codex; exit 0")
}

/// The Codex `notify` program. Codex appends the event JSON as the last argument, which becomes $1.
#[cfg(unix)]
pub(crate) fn codex_notify_command(engine: &Path) -> Vec<String> {
    let q = shell_quote(engine);
    vec!["/bin/sh".into(), "-c".into(), format!("[ -x {q} ] && exec {q} hook codex \"$1\"; exit 0"), "lantern-engine-notify".into()]
}

#[cfg(unix)]
fn shell_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"))
}

fn is_ours(command: &str) -> bool {
    command.contains("lantern-engine") && command.contains(" hook ")
}

/// Writes through a temporary file of its own in the same folder (so a crash can't leave a
/// half-written file and two writers never share one), keeping the original's permissions.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let name = path.file_name().context("no file name")?.to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.lantern-tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(bytes).with_context(|| format!("writing {}", tmp.display()))?;
        if let Ok(meta) = fs::metadata(path) {
            fs::set_permissions(&tmp, meta.permissions()).with_context(|| format!("copying permissions of {}", path.display()))?;
        }
        f.sync_all()?;
        fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Copies `path` to a new `<name>.lantern-backup-<ms>[-n]` file; never overwrites an earlier one.
pub(crate) fn backup(path: &Path) -> Result<Option<PathBuf>> {
    use std::io::Write;
    let Ok(bytes) = fs::read(path) else { return Ok(None) };
    let base = format!("{}.lantern-backup-{}", path.file_name().context("no file name")?.to_string_lossy(), now_ms());
    for n in 0..1000 {
        let dest = path.with_file_name(if n == 0 { base.clone() } else { format!("{base}-{n}") });
        match fs::OpenOptions::new().write(true).create_new(true).open(&dest) {
            Ok(mut f) => {
                f.write_all(&bytes).with_context(|| format!("backing up {}", path.display()))?;
                if let Ok(meta) = fs::metadata(path) {
                    fs::set_permissions(&dest, meta.permissions())?;
                }
                println!("backed up {} → {}", path.display(), dest.display());
                return Ok(Some(dest));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("backing up {}", path.display())),
        }
    }
    bail!("couldn't pick a backup name for {}", path.display())
}

/// Holds an exclusive lock on Lantern's hook settings for as long as it lives, so two installs
/// (or an install and an uninstall) can't interleave their edits.
struct SettingsLock(#[allow(dead_code)] fs::File);

fn lock_settings() -> Result<SettingsLock> {
    fs::create_dir_all(support_dir())?;
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).open(support_dir().join("hooks.lock"))?;
    if f.lock().is_err() {
        bail!("couldn't lock Lantern's hook settings");
    }
    Ok(SettingsLock(f))
}

/// New contents for up to two config files, written together: if the second write fails, the
/// first file gets its old contents back.
fn write_both(changes: &[(PathBuf, Vec<u8>)]) -> Result<()> {
    let originals: Vec<Option<Vec<u8>>> = changes.iter().map(|(p, _)| fs::read(p).ok()).collect();
    for (path, _) in changes {
        backup(path)?;
    }
    for (i, (path, bytes)) in changes.iter().enumerate() {
        let written = match path.parent() {
            Some(parent) => fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display())),
            None => Ok(()),
        }
        .and_then(|_| write_atomic(path, bytes));
        if let Err(e) = written {
            for (j, (done, _)) in changes.iter().enumerate().take(i) {
                let restored = match &originals[j] {
                    Some(old) => write_atomic(done, old),
                    None => fs::remove_file(done).map_err(Into::into),
                };
                if let Err(r) = restored {
                    eprintln!("couldn't restore {}: {r:#} (its backup is next to it)", done.display());
                }
            }
            return Err(e);
        }
    }
    Ok(())
}

fn claude_settings_path() -> PathBuf {
    home().join(".claude/settings.json")
}

fn codex_home() -> PathBuf {
    std::env::var_os("CODEX_HOME").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| home().join(".codex"))
}

fn codex_config_path() -> PathBuf {
    codex_home().join("config.toml")
}

fn codex_hooks_path() -> PathBuf {
    codex_home().join("hooks.json")
}

fn codex_previous_path() -> PathBuf {
    let default = home().join(".codex");
    let dir = codex_home();
    if dir == default {
        support_dir().join("codex-notify-previous.json")
    } else {
        use sha2::Digest;
        let h = sha2::Sha256::digest(dir.to_string_lossy().as_bytes());
        let tag: String = h[..4].iter().map(|b| format!("{b:02x}")).collect();
        support_dir().join(format!("codex-notify-previous-{tag}.json"))
    }
}

fn chain_previous_codex_notify(raw: &str) {
    let Ok(bytes) = fs::read(codex_previous_path()) else { return };
    let Ok(prev) = serde_json::from_slice::<Vec<String>>(&bytes) else { return };
    if let Some((prog, args)) = prev.split_first() {
        let _ = std::process::Command::new(prog).args(args).arg(raw).spawn();
    }
}

fn remove_claude_hooks(settings: &mut Value) -> usize {
    let mut removed = 0;
    let Some(hooks) = settings.get_mut("hooks").and_then(|h| h.as_object_mut()) else { return 0 };
    for groups in hooks.values_mut() {
        let Some(groups) = groups.as_array_mut() else { continue };
        for group in groups.iter_mut() {
            if let Some(list) = group.get_mut("hooks").and_then(|l| l.as_array_mut()) {
                let before = list.len();
                list.retain(|h| !h["command"].as_str().is_some_and(is_ours));
                removed += before - list.len();
            }
        }
        groups.retain(|g| g["hooks"].as_array().is_none_or(|l| !l.is_empty()));
    }
    hooks.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    removed
}

fn codex_notify(doc: &toml_edit::DocumentMut) -> Option<Vec<String>> {
    doc.get("notify")?.as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
}

/// Adds Lantern to both agents' configs. Both files are read and checked before either is
/// changed, so a broken config in one leaves the other untouched.
pub fn install() -> Result<()> {
    let _lock = lock_settings()?;
    let claude_path = claude_settings_path();
    let mut settings: Value = match fs::read(&claude_path) {
        Ok(b) => serde_json::from_slice(&b).context("~/.claude/settings.json is not valid JSON")?,
        Err(_) => json!({}),
    };
    settings.as_object().context("~/.claude/settings.json is not a JSON object")?;
    let codex_path = codex_config_path();
    let mut doc: toml_edit::DocumentMut =
        fs::read_to_string(&codex_path).unwrap_or_default().parse().context("~/.codex/config.toml is not valid TOML")?;
    let codex_hooks_file = codex_hooks_path();
    let mut codex_hooks: Value = match fs::read(&codex_hooks_file) {
        Ok(b) => serde_json::from_slice(&b).context("~/.codex/hooks.json is not valid JSON")?,
        Err(_) => json!({}),
    };
    codex_hooks.as_object().context("~/.codex/hooks.json is not a JSON object")?;

    let engine = install_hook_binary()?;

    // Claude Code
    remove_claude_hooks(&mut settings);
    let command = claude_hook_command(&engine);
    let hooks = settings.as_object_mut().unwrap().entry("hooks").or_insert_with(|| json!({}));
    for event in CLAUDE_EVENTS {
        let list = hooks.as_object_mut().context("settings.hooks is not an object")?.entry(event).or_insert_with(|| json!([]));
        list.as_array_mut()
            .context("hook list is not an array")?
            .push(json!({"hooks": [{"type": "command", "command": command, "timeout": 5}]}));
    }

    // Codex (hooks.json for PermissionRequest/turn events + legacy notify for older versions)
    remove_claude_hooks(&mut codex_hooks);
    let codex_command = codex_hook_command(&engine);
    let chooks = codex_hooks.as_object_mut().unwrap().entry("hooks").or_insert_with(|| json!({}));
    for event in CODEX_EVENTS {
        let list = chooks.as_object_mut().context("hooks.json hooks is not an object")?.entry(event).or_insert_with(|| json!([]));
        list.as_array_mut()
            .context("hook list is not an array")?
            .push(json!({"hooks": [{"type": "command", "command": codex_command, "timeout": 5}]}));
    }

    if let Some(prev) = codex_notify(&doc)
        && !prev.iter().any(|a| a.contains("lantern-engine"))
    {
        write_atomic(&codex_previous_path(), &serde_json::to_vec(&prev)?)?;
        println!("Codex: your existing notify program will still run: {}", prev.join(" "));
    }
    let mut arr = toml_edit::Array::new();
    for part in codex_notify_command(&engine) {
        arr.push(part);
    }
    doc.insert("notify", toml_edit::value(arr));

    write_both(&[
        (claude_path.clone(), (serde_json::to_string_pretty(&settings)? + "\n").into_bytes()),
        (codex_hooks_file.clone(), (serde_json::to_string_pretty(&codex_hooks)? + "\n").into_bytes()),
        (codex_path.clone(), doc.to_string().into_bytes()),
    ])?;
    println!("Claude Code: added Lantern to {} hooks in {}", CLAUDE_EVENTS.join(", "), claude_path.display());
    println!(
        "Codex: added Lantern to {} hooks in {} and set notify in {}",
        CODEX_EVENTS.join(", "),
        codex_hooks_file.display(),
        codex_path.display()
    );
    println!("Restart running agents for the hooks to take effect.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let _lock = lock_settings()?;
    let mut changes = Vec::new();
    let mut restored_codex = false;
    let path = claude_settings_path();
    if let Ok(b) = fs::read(&path) {
        let mut settings: Value = serde_json::from_slice(&b).context("~/.claude/settings.json is not valid JSON")?;
        let removed = remove_claude_hooks(&mut settings);
        if removed > 0 {
            changes.push((path.clone(), (serde_json::to_string_pretty(&settings)? + "\n").into_bytes()));
        }
        println!("Claude Code: removing {removed} Lantern hook(s)");
    }

    let hooks_path = codex_hooks_path();
    if let Ok(b) = fs::read(&hooks_path) {
        let mut codex_hooks: Value = serde_json::from_slice(&b).context("~/.codex/hooks.json is not valid JSON")?;
        let removed = remove_claude_hooks(&mut codex_hooks);
        if removed > 0 {
            changes.push((hooks_path.clone(), (serde_json::to_string_pretty(&codex_hooks)? + "\n").into_bytes()));
        }
        println!("Codex: removing {removed} Lantern hook(s)");
    }

    let path = codex_config_path();
    if let Ok(text) = fs::read_to_string(&path) {
        let mut doc: toml_edit::DocumentMut = text.parse().context("~/.codex/config.toml is not valid TOML")?;
        if codex_notify(&doc).is_some_and(|n| n.iter().any(|a| a.contains("lantern-engine"))) {
            let prev: Option<Vec<String>> = fs::read(codex_previous_path()).ok().and_then(|b| serde_json::from_slice(&b).ok());
            match prev {
                Some(prev) => {
                    let mut arr = toml_edit::Array::new();
                    for a in &prev {
                        arr.push(a.as_str());
                    }
                    doc.insert("notify", toml_edit::value(arr));
                    println!("Codex: restored your previous notify program");
                }
                None => {
                    doc.remove("notify");
                    println!("Codex: removed notify");
                }
            }
            changes.push((path.clone(), doc.to_string().into_bytes()));
            restored_codex = true;
        } else {
            println!("Codex: Lantern is not installed");
        }
    }
    write_both(&changes)?;
    if restored_codex {
        let _ = fs::remove_file(codex_previous_path());
    }
    Ok(())
}

/// Removes everything Lantern put on this machine outside the app: hooks (restoring previous
/// settings), the hooks' engine copy, hook events and launch scripts.
pub fn uninstall_everything() -> Result<()> {
    uninstall()?;
    // Lantern's background programs run from its folder, and Windows can't delete a running
    // program: stop them first.
    crate::bus::stop();
    crate::computer::stop_any();
    let dir = support_dir();
    if !dir.exists() {
        return Ok(());
    }
    // A stopped program can take a moment to let go of its files.
    let mut result = fs::remove_dir_all(&dir);
    for _ in 0..10 {
        if result.is_ok() || !dir.exists() {
            println!("Removed {}", dir.display());
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
        result = fs::remove_dir_all(&dir);
    }
    if cfg!(windows) {
        // What's left is in use, by agents Lantern started (they keep running) or their hooks:
        // Windows removes it the next time you sign in, after they've ended.
        remove_at_next_sign_in(&dir)?;
        println!("Removed {} except files still in use; Windows removes those when you next sign in", dir.display());
        return Ok(());
    }
    result.with_context(|| format!("removing {}", dir.display()))
}

/// Has Windows delete a folder at the next sign-in (a per-user RunOnce entry; no administrator
/// rights needed).
fn remove_at_next_sign_in(dir: &Path) -> Result<()> {
    let command = format!("cmd.exe /d /c rmdir /s /q \"{}\"", dir.display());
    let mut reg = std::process::Command::new("reg");
    reg.args([
        "add",
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce",
        "/v",
        "October Lantern cleanup",
        "/t",
        "REG_SZ",
        "/d",
        &command,
        "/f",
    ]);
    let output =
        crate::run::output(&mut reg, std::time::Duration::from_secs(10)).context("scheduling the rest of Lantern's folder for removal")?;
    anyhow::ensure!(output.status.success(), "Windows couldn't schedule {} for removal; delete it by hand", dir.display());
    Ok(())
}

pub fn status() -> Result<()> {
    let claude = fs::read(claude_settings_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|s| {
            let hooked = |event: &str| {
                s["hooks"][event]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|g| g["hooks"].as_array().into_iter().flatten().any(|h| h["command"].as_str().is_some_and(is_ours)))
            };
            (CLAUDE_EVENTS.iter().all(|e| hooked(e)), CLAUDE_EVENTS.iter().any(|e| hooked(e)))
        })
        .unwrap_or((false, false));
    let codex_notify_on = fs::read_to_string(codex_config_path())
        .ok()
        .and_then(|t| t.parse::<toml_edit::DocumentMut>().ok())
        .and_then(|d| codex_notify(&d))
        .is_some_and(|n| n.iter().any(|a| a.contains("lantern-engine")));
    let codex_hooks = fs::read(codex_hooks_path())
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .map(|s| {
            let hooked = |event: &str| {
                s["hooks"][event]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|g| g["hooks"].as_array().into_iter().flatten().any(|h| h["command"].as_str().is_some_and(is_ours)))
            };
            (CODEX_EVENTS.iter().all(|e| hooked(e)), CODEX_EVENTS.iter().any(|e| hooked(e)))
        })
        .unwrap_or((false, false));
    let codex_all = codex_notify_on && codex_hooks.0;
    let codex_any = codex_notify_on || codex_hooks.1;
    // `claudeOutdated` / `codexOutdated`: an older Lantern's hooks, missing events this one needs.
    println!(
        "{}",
        json!({
            "claude": claude.0,
            "claudeOutdated": claude.1 && !claude.0,
            "codex": codex_all,
            "codexOutdated": codex_any && !codex_all,
        })
    );
    Ok(())
}
