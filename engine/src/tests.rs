//! Tests for the parts that touch other programs' files and processes: session parsing, hook
//! installation, and the checks made before typing into a terminal.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use crate::model::{Agent, Kind, QuestionKind, Route, State, StateSource};
use crate::procs::Proc;
use crate::{deliver, history, hooks, scanner, transcripts};

/// A folder under the system temp dir, removed when the test ends (even when it fails): tests
/// that point HOME here install hooks, which copies the engine binary in.
struct TempDir(PathBuf);
impl std::ops::Deref for TempDir {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.0
    }
}
impl AsRef<std::path::Path> for TempDir {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(name: &str) -> TempDir {
    let dir = std::env::temp_dir().join(format!("lantern-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    TempDir(dir)
}

#[cfg(windows)]
#[test]
fn classifies_windows_command_lines() {
    let claude = r"C:\Users\x\AppData\Roaming\npm\node_modules\@anthropic-ai\claude-code\cli.js";
    assert_eq!(scanner::classify(&proc(&[r"C:\Program Files\nodejs\node.exe", claude])), Some(Kind::Claude));
    assert_eq!(scanner::classify(&proc(&[r"C:\Users\x\.local\bin\claude.exe"])), Some(Kind::Claude));
    assert_eq!(scanner::classify(&proc(&[r"C:\Users\x\.local\bin\CLAUDE.EXE", "-p", "hi"])), None);
    let codex = r"C:\Users\x\AppData\Roaming\npm\node_modules\@openai\codex\bin\codex.js";
    assert_eq!(scanner::classify(&proc(&["node.exe", codex, "resume"])), Some(Kind::Codex));
    assert_eq!(scanner::classify(&proc(&["node.exe", r"C:\work\cli.js"])), None);
}

fn proc(cmd: &[&str]) -> Proc {
    Proc {
        pid: 1000,
        ppid: Some(1),
        name: cmd[0].rsplit('/').next().unwrap().into(),
        exe: Some(PathBuf::from(cmd[0])),
        cmd: cmd.iter().map(|s| s.to_string()).collect(),
        cwd: None,
        start_time: 0,
        start_ms: 0,
        tty: Some("ttys001".into()),
    }
}

#[test]
fn classifies_agents_and_skips_helpers() {
    assert_eq!(scanner::classify(&proc(&["/Users/x/.local/bin/claude", "--session-id", "abc"])), Some(Kind::Claude));
    assert_eq!(scanner::classify(&proc(&["node", "/opt/homebrew/bin/codex", "resume", "x"])), Some(Kind::Codex));
    assert_eq!(scanner::classify(&proc(&["/opt/homebrew/bin/opencode"])), Some(Kind::Opencode));
    assert_eq!(scanner::classify(&proc(&["node", "/usr/local/bin/pi"])), Some(Kind::Pi));
    assert_eq!(scanner::classify(&proc(&["/Users/x/.local/bin/cursor-agent"])), Some(Kind::Cursor));
    assert_eq!(scanner::classify(&proc(&["/Users/x/.local/bin/muse-bin-1.4.6-R6000.1"])), Some(Kind::Muse));
    assert_eq!(scanner::classify(&proc(&["/Users/x/.local/bin/muse-bin-1.4.6-R6000.1", "exec", "hi"])), None);
    // Helpers and headless runs aren't agents you can answer.
    assert_eq!(scanner::classify(&proc(&["/Users/x/.local/bin/claude", "daemon", "run"])), None);
    assert_eq!(scanner::classify(&proc(&["/Users/x/.local/bin/claude", "-p", "hi"])), None);
    assert_eq!(scanner::classify(&proc(&["/opt/homebrew/bin/codex", "exec", "hi"])), None);
    // AWS's `copilot deploy` shares the name but isn't GitHub's CLI (see
    // `classifies_copilot_launch_shapes` for the full shape).
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/bin/zsh"])), None);
}

/// Claude Code's session id is read from its own option names (Lantern starts Claude with
/// `--session-id`).
#[test]
fn claude_session_ids_come_from_the_command_line() {
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<String>>();
    let id = "0199aaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    assert_eq!(scanner::claude_session_arg(&args(&["--session-id", id])), Some(id));
    assert_eq!(scanner::claude_session_arg(&args(&["--model", "opus", "--resume", id])), Some(id));
    assert_eq!(scanner::claude_session_arg(&args(&["-r", id])), Some(id));
    assert_eq!(scanner::claude_session_arg(&args(&["--resume", "not-an-id"])), None);
    assert_eq!(scanner::claude_session_arg(&args(&["session-id", id])), None);
}

#[test]
fn claude_transcript_states() {
    let dir = temp_dir("claude");
    let path = dir.join("s.jsonl");
    let user = r#"{"type":"user","timestamp":"2026-09-23T16:51:00.000Z","message":{"role":"user","content":"fix it"}}"#;
    // One API message, written as two entries that share its final stop_reason.
    let text_part = r#"{"type":"assistant","timestamp":"2026-09-23T16:51:05.000Z","message":{"id":"m1","stop_reason":"tool_use","content":[{"type":"text","text":"Running the tests."}]}}"#;
    let tool = r#"{"type":"assistant","timestamp":"2026-09-23T16:51:05.100Z","message":{"id":"m1","stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","input":{"command":"npm test"}}]}}"#;
    let result = r#"{"type":"user","timestamp":"2026-09-23T16:51:06.000Z","message":{"content":[{"type":"tool_result","content":"ok"}]}}"#;
    let done = r#"{"type":"assistant","timestamp":"2026-09-23T16:51:09.000Z","message":{"id":"m2","stop_reason":"end_turn","content":[{"type":"text","text":"All fixed."}]}}"#;
    let title = r#"{"type":"ai-title","aiTitle":"Fix the test","sessionId":"s1"}"#;

    // A text-only entry of a message that goes on to use tools is not the end of the turn.
    fs::write(&path, format!("{user}\n{text_part}\n")).unwrap();
    assert_eq!(transcripts::parse_claude(&path, 0).state, Some(State::Working));
    fs::write(&path, format!("{user}\n{text_part}\n{tool}\n")).unwrap();
    assert_eq!(transcripts::parse_claude(&path, 0).state, Some(State::Working));

    fs::write(&path, format!("{user}\n{text_part}\n{tool}\n{result}\n{done}\n{title}\n")).unwrap();
    let s = transcripts::parse_claude(&path, 99);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("All fixed."));
    assert_eq!(s.title.as_deref(), Some("Fix the test"));
    // `since` is the entry's own time, so a title written later doesn't start a new turn.
    assert_eq!(s.since, Some(1_790_182_269_000));

    let chat = history::claude(&path).unwrap().messages;
    let roles: Vec<String> = chat.iter().map(|m| format!("{:?}", m.role)).collect();
    assert_eq!(roles, ["User", "Agent", "Tool", "Agent"]);
    assert_eq!(chat[2].text, "Bash · npm test");

    fs::write(&path, "").unwrap();
    assert_eq!(transcripts::parse_claude(&path, 0).state, Some(State::Idle));
}

#[test]
fn codex_rollout_states() {
    let dir = temp_dir("codex");
    let path = dir.join("rollout.jsonl");
    let meta = r#"{"type":"session_meta","payload":{"id":"t1"}}"#;
    let env = r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>x</environment_context>"}]}}"#;
    let ask =
        r#"{"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"write tests"}]}}"#;
    let started = r#"{"type":"event_msg","timestamp":"2026-09-23T16:51:06.609Z","payload":{"type":"task_started","turn_id":"u1","started_at":1790182266}}"#;
    let done = r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"u1","last_agent_message":"Tests written.","completed_at":1790183062}}"#;

    fs::write(&path, format!("{meta}\n{env}\n{ask}\n{started}\n")).unwrap();
    let s = transcripts::parse_codex(&path, 0);
    assert_eq!(s.state, Some(State::Working));
    assert_eq!(s.title.as_deref(), Some("write tests"));
    assert_eq!(s.session_id.as_deref(), Some("t1"));
    assert_eq!(s.since, Some(1_790_182_266_000));

    fs::write(&path, format!("{meta}\n{env}\n{ask}\n{started}\n{done}\n")).unwrap();
    let s = transcripts::parse_codex(&path, 0);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Tests written."));
    assert_eq!(s.since, Some(1_790_183_062_000));

    // A turn longer than the tail: the boundary event is out of reach, so the state is unknown
    // rather than a confident "idle".
    let filler = format!("{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"item_completed\",\"pad\":\"{}\"}}}}\n", "x".repeat(4000));
    let mut long = format!("{meta}\n{ask}\n{started}\n");
    for _ in 0..(transcripts::TAIL_BYTES / 4000 + 8) {
        long.push_str(&filler);
    }
    fs::write(&path, long).unwrap();
    assert_eq!(transcripts::parse_codex(&path, 0).state, Some(State::Unknown));
}

#[test]
fn codex_code_mode_tool_calls() {
    assert_eq!(
        history::describe_code_call("exec", r#"text(await tools.exec_command({cmd:"npm test -- --watch=false",max_output_tokens:2000}));"#),
        "Run · npm test -- --watch=false"
    );
    assert_eq!(history::describe_code_call("exec", r#"text(await tools.apply_patch("*** Begin"));"#), "apply patch");
}

/// One test for everything that changes HOME, since tests share the process environment.
#[test]
fn hooks_install_uninstall_and_missing_app() {
    let home = temp_dir("home");
    unsafe { std::env::set_var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }, &*home) };
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    let theirs = r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"say done"}]}]},"model":"opus"}"#;
    fs::write(home.join(".claude/settings.json"), theirs).unwrap();

    // A broken Codex config stops the whole install before Claude's file changes.
    fs::write(home.join(".codex/config.toml"), "this = = is not toml\n").unwrap();
    assert!(hooks::install().is_err());
    assert_eq!(fs::read_to_string(home.join(".claude/settings.json")).unwrap(), theirs);
    assert!(fs::read_dir(home.join(".claude")).unwrap().count() == 1, "no backup or temp file left behind");

    fs::write(home.join(".codex/config.toml"), "model = \"gpt\"\nnotify = [\"their-notifier\"]\n\n[tui]\nx = 1\n").unwrap();
    hooks::install().unwrap();
    let settings = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    assert!(settings.contains("say done"), "keeps the user's own hooks");
    assert!(settings.contains("\"model\": \"opus\""));
    assert_eq!(settings.matches("hook claude").count(), 6);
    assert!(settings.contains("PermissionRequest"));
    let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(config.contains("lantern-engine") && config.contains("[tui]"));
    assert!(hooks::support_dir().join("bin").join(format!("lantern-engine{}", std::env::consts::EXE_SUFFIX)).exists());

    // Installing twice doesn't duplicate anything, and the second backup doesn't overwrite the first.
    hooks::install().unwrap();
    assert_eq!(fs::read_to_string(home.join(".claude/settings.json")).unwrap().matches("hook claude").count(), 6);
    let backups = fs::read_dir(home.join(".claude"))
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("lantern-backup"))
        .count();
    assert_eq!(backups, 2);

    // If Lantern is gone, the hook command still exits 0 and prints nothing.
    #[cfg(unix)]
    {
        let gone = home.join("nowhere/lantern-engine");
        let out = Command::new("/bin/sh").args(["-c", &hooks::claude_hook_command(&gone)]).output().unwrap();
        assert!(out.status.success() && out.stdout.is_empty());
        let codex = hooks::codex_notify_command(&gone);
        let out = Command::new(&codex[0]).args(&codex[1..]).arg("{\"type\":\"agent-turn-complete\"}").output().unwrap();
        assert!(out.status.success());
    }

    hooks::uninstall_everything().unwrap();
    let settings: serde_json::Value = serde_json::from_str(&fs::read_to_string(home.join(".claude/settings.json")).unwrap()).unwrap();
    let original: serde_json::Value = serde_json::from_str(theirs).unwrap();
    assert_eq!(settings, original, "settings are back to what the user had");
    let config = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(config.contains("their-notifier") && !config.contains("lantern-engine"));
    assert!(!hooks::support_dir().exists());

    // Claude's file is written, then Codex's write fails: Claude's file gets its old contents back.
    fs::remove_file(home.join(".codex/config.toml")).unwrap();
    fs::create_dir_all(home.join(".codex/config.toml/in-the-way")).unwrap();
    let before = fs::read_to_string(home.join(".claude/settings.json")).unwrap();
    assert!(hooks::install().is_err());
    assert_eq!(fs::read_to_string(home.join(".claude/settings.json")).unwrap(), before);

    // Codex's folder can't even be created (a file is in the way): same rollback.
    fs::remove_dir_all(home.join(".codex")).unwrap();
    fs::write(home.join(".codex"), "not a folder").unwrap();
    assert!(hooks::install().is_err());
    assert_eq!(fs::read_to_string(home.join(".claude/settings.json")).unwrap(), before);
}

#[test]
fn pi_session_states() {
    use crate::readers::pi;
    let dir = temp_dir("pi");
    let path = dir.join("s.jsonl");
    let header = r#"{"type":"session","version":3,"id":"p1","cwd":"/x"}"#;
    let user = r#"{"type":"message","message":{"role":"user","content":[{"type":"text","text":"add a flag"}]}}"#;
    let call = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"a.ts"}}],"stopReason":"toolUse"}}"#;
    let result = r#"{"type":"message","message":{"role":"toolResult","toolName":"read","content":[]}}"#;
    let done = r#"{"type":"message","timestamp":"2026-09-21T14:13:20.123Z","message":{"role":"assistant","content":[{"type":"text","text":"Added --flag."}],"stopReason":"stop"}}"#;

    fs::write(&path, format!("{header}\n{user}\n{call}\n")).unwrap();
    assert_eq!(pi::parse(&path, 0).state, Some(State::Working));
    fs::write(&path, format!("{header}\n{user}\n{call}\n{result}\n{done}\n")).unwrap();
    let s = pi::parse(&path, 0);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Added --flag."));
    assert_eq!(s.title.as_deref(), Some("add a flag"));
    assert_eq!(s.session_id.as_deref(), Some("p1"));
    assert_eq!(s.since, Some(1_790_000_000_123));
    let chat = pi::history(&path).unwrap().messages;
    assert_eq!(chat.len(), 3);
    assert_eq!(chat[1].text, "read · a.ts");
}

#[test]
fn gemini_replay_and_states() {
    use crate::readers::gemini;
    let dir = temp_dir("gemini");
    let path = dir.join("session.jsonl");
    let header = r#"{"sessionId":"g1","startTime":"2026-01-01T00:00:00Z","kind":"main"}"#;
    let context = r#"{"$set":{"messages":[{"id":"c","type":"user","content":[{"text":"<session_context>x"}]}]}}"#;
    let ask = r#"{"id":"u1","type":"user","content":[{"text":"rename the file"}]}"#;
    let partial = r#"{"id":"g1","type":"gemini","content":"","toolCalls":[{"name":"run_shell_command","args":{"command":"mv a b"}}]}"#;
    let tool_result = r#"{"id":"u2","type":"user","content":[{"functionResponse":{}}]}"#;
    let reply = r#"{"id":"g2","type":"gemini","timestamp":"2026-09-21T14:13:20.123Z","content":"Renamed."}"#;

    fs::write(&path, format!("{header}\n{context}\n")).unwrap();
    assert_eq!(gemini::parse(&path, 0).state, Some(State::Idle));
    fs::write(&path, format!("{header}\n{context}\n{ask}\n{partial}\n{tool_result}\n")).unwrap();
    assert_eq!(gemini::parse(&path, 0).state, Some(State::Working));
    fs::write(&path, format!("{header}\n{context}\n{ask}\n{partial}\n{tool_result}\n{reply}\n")).unwrap();
    let s = gemini::parse(&path, 0);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Renamed."));
    assert_eq!(s.title.as_deref(), Some("rename the file"));
    assert_eq!(s.since, Some(1_790_000_000_123));
    // A rewind drops everything from that message on.
    let rewind = r#"{"$rewindTo":"g2"}"#;
    fs::write(&path, format!("{header}\n{context}\n{ask}\n{partial}\n{tool_result}\n{reply}\n{rewind}\n")).unwrap();
    assert_eq!(gemini::parse(&path, 0).state, Some(State::Working));
}

#[test]
fn grok_records_and_states() {
    use crate::history::Role;
    use crate::readers::grok;
    let dir = temp_dir("grok");
    let path = dir.join("updates.jsonl");
    // Redacted copies of real `updates.jsonl` lines: the `{timestamp, method, params}` envelope,
    // `turn_completed` on `_x.ai/session/update` with `prompt_id` and `stop_reason`.
    let ask = r#"{"timestamp":1787811120,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"rename the file"},"_meta":{"modelId":"grok-4.5","promptIndex":0}},"_meta":{"eventId":"g1-1","agentTimestampMs":1787811120000}}}"#;
    let thought = r#"{"timestamp":1787811130,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"planning the rename"}},"_meta":{"eventId":"g1-2","agentTimestampMs":1787811130000}}}"#;
    let narrate = r#"{"timestamp":1787811135,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Let me look."}},"_meta":{"eventId":"g1-3","agentTimestampMs":1787811135000}}}"#;
    let call = r#"{"timestamp":1787811140,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command","rawInput":{"command":"mv a b","description":"rename the file"}},"_meta":{"eventId":"g1-4","agentTimestampMs":1787811140000}}}"#;
    let call_update = r#"{"timestamp":1787811150,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"},"_meta":{"eventId":"g1-5","agentTimestampMs":1787811150000}}}"#;
    let chunk1 = r#"{"timestamp":1787811160,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Renamed "}},"_meta":{"eventId":"g1-6","agentTimestampMs":1787811160000}}}"#;
    let chunk2 = r#"{"timestamp":1787811170,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"the file."}},"_meta":{"eventId":"g1-7","agentTimestampMs":1787811170000}}}"#;
    // Trailing bookkeeping after the final text: real turns run hooks before `turn_completed`.
    let hook = r#"{"timestamp":1787811175,"method":"_x.ai/session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"hook_execution","event_name":"session_start","runs":[{"name":"global/settings:session_start[0].hooks[0]","status":{"status":"success","elapsed_ms":4}}]},"_meta":{"eventId":"g1-8","agentTimestampMs":1787811175000}}}"#;
    let done = r#"{"timestamp":1787811180,"method":"_x.ai/session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"turn_completed","prompt_id":"p1","stop_reason":"end_turn","elapsed_ms":1000},"_meta":{"eventId":"g1-9","agentTimestampMs":1787811180000}}}"#;
    let failed = r#"{"timestamp":1787811190,"method":"_x.ai/session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"turn_completed","prompt_id":"p2","stop_reason":"error","agent_result":"API error (status 402): usage balance exhausted","elapsed_ms":621},"_meta":{"eventId":"g1-9","agentTimestampMs":1787811190000}}}"#;
    // A background-task completion: a `user_message_chunk` for the model only, which still
    // starts a turn (real sessions show the model's thoughts following it).
    let hidden = r#"{"timestamp":1787811200,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"<system-reminder>Background task \"watch\" completed (exit code: 0).</system-reminder>"},"_meta":{"modelId":"grok-4.5","promptIndex":8,"hideFromScrollback":true}},"_meta":{"eventId":"g1-10","agentTimestampMs":1787811200000}}}"#;
    // A second prompt, stopped before Grok says anything: a completion with no text and no result.
    let ask_again = r#"{"timestamp":1787811210,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"try again"},"_meta":{"modelId":"grok-4.5","promptIndex":1}},"_meta":{"eventId":"g1-11","agentTimestampMs":1787811210000}}}"#;
    let cancelled = r#"{"timestamp":1787811220,"method":"_x.ai/session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"turn_completed","prompt_id":"p3","stop_reason":"cancelled","elapsed_ms":300},"_meta":{"eventId":"g1-12","agentTimestampMs":1787811220000}}}"#;
    // The reader skips a line that isn't JSON, which would hide a broken fixture.
    for line in [ask, thought, narrate, call, call_update, chunk1, chunk2, hook, done, failed, hidden, ask_again, cancelled] {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
    let hook_json: serde_json::Value = serde_json::from_str(hook).unwrap();
    assert_eq!(hook_json["params"]["update"]["sessionUpdate"], "hook_execution");

    // A reminder alone starts a turn: the model answers next.
    fs::write(&path, format!("{hidden}\n")).unwrap();
    assert_eq!(grok::parse(&path, 0).state, Some(State::Working));
    fs::write(&path, format!("{ask}\n{thought}\n{call}\n{call_update}\n")).unwrap();
    assert_eq!(grok::parse(&path, 0).state, Some(State::Working));
    // Text → tool call → text → hook → done: only the last text is the message.
    fs::write(&path, format!("{ask}\n{thought}\n{narrate}\n{call}\n{call_update}\n{chunk1}\n{chunk2}\n{hook}\n{done}\n")).unwrap();
    let s = grok::parse(&path, 0);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Renamed the file."));
    assert_eq!(s.title.as_deref(), Some("rename the file"));
    assert_eq!(s.session_id.as_deref(), Some("g1"));
    assert_eq!(s.since, Some(1_787_811_180_000));
    // An error turn shows the error Grok recorded.
    fs::write(&path, format!("{ask}\n{thought}\n{failed}\n")).unwrap();
    let s = grok::parse(&path, 0);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("API error (status 402): usage balance exhausted"));
    // The chat shows the error too, after the prompt, as its own entry.
    let chat = grok::history(&path).expect("the fixture reads").messages;
    assert_eq!(chat.len(), 2, "the prompt and the error: {chat:?}");
    assert!(matches!(chat[0].role, Role::User));
    assert!(matches!(chat[1].role, Role::Agent));
    assert_eq!(chat[1].text, "API error (status 402): usage balance exhausted");
    assert_eq!(chat[1].at, Some(crate::model::iso(1_787_811_190_000)));
    assert_eq!(chat[1].id, Some(format!("{}.result", ask.len() + thought.len() + 2)));
    // An error turn's own text never becomes a later turn's message: the next turn ends with
    // nothing to say, so there is no last message.
    fs::write(&path, format!("{ask}\n{narrate}\n{failed}\n{ask_again}\n{cancelled}\n")).unwrap();
    let s = grok::parse(&path, 0);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message, None, "not the earlier turn's narration");
    // A reminder after the turn starts the next one; the title stays the user's words.
    fs::write(&path, format!("{ask}\n{done}\n{hidden}\n")).unwrap();
    let s = grok::parse(&path, 0);
    assert_eq!(s.state, Some(State::Working));
    assert_eq!(s.title.as_deref(), Some("rename the file"));
}

#[test]
fn grok_history_joins_chunks_and_skips_hidden() {
    use crate::history::Role;
    use crate::readers::grok;
    let dir = temp_dir("grok-history");
    let path = dir.join("updates.jsonl");
    let ask = r#"{"timestamp":1787811120,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"rename the file"},"_meta":{"modelId":"grok-4.5","promptIndex":0}},"_meta":{"eventId":"g1-1","agentTimestampMs":1787811120000}}}"#;
    let thought = r#"{"timestamp":1787811130,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"planning"}},"_meta":{"eventId":"g1-2","agentTimestampMs":1787811130000}}}"#;
    let call = r#"{"timestamp":1787811140,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"run_terminal_command","rawInput":{"command":"mv a b","description":"rename the file"}},"_meta":{"eventId":"g1-3","agentTimestampMs":1787811140000}}}"#;
    let read = r#"{"timestamp":1787811145,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"tool_call","toolCallId":"call-2","title":"read_file","rawInput":{"target_file":"/tmp/notes.md"}},"_meta":{"eventId":"g1-4","agentTimestampMs":1787811145000}}}"#;
    let call_update = r#"{"timestamp":1787811150,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"},"_meta":{"eventId":"g1-5","agentTimestampMs":1787811150000}}}"#;
    let chunk1 = r#"{"timestamp":1787811160,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Renamed "}},"_meta":{"eventId":"g1-6","agentTimestampMs":1787811160000}}}"#;
    let chunk2 = r#"{"timestamp":1787811170,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"the file."}},"_meta":{"eventId":"g1-7","agentTimestampMs":1787811170000}}}"#;
    let hidden = r#"{"timestamp":1787811190,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"<system-reminder>done</system-reminder>"},"_meta":{"hideFromScrollback":true}},"_meta":{"eventId":"g1-8","agentTimestampMs":1787811190000}}}"#;
    for line in [ask, thought, call, read, call_update, chunk1, chunk2, hidden] {
        serde_json::from_str::<serde_json::Value>(line).unwrap();
    }
    fs::write(&path, format!("{ask}\n{thought}\n{call}\n{read}\n{call_update}\n{chunk1}\n{chunk2}\n{hidden}\n")).unwrap();
    let chat = grok::history(&path).expect("the fixture reads");
    assert!(chat.whole);
    assert_eq!(chat.messages.len(), 4, "prompt, two tool calls and one joined reply: {:?}", chat.messages);
    assert!(matches!(chat.messages[0].role, Role::User));
    assert_eq!(chat.messages[0].text, "rename the file");
    assert_eq!(chat.messages[0].id.as_deref(), Some("0.0"));
    assert_eq!(chat.messages[0].at, Some(crate::model::iso(1_787_811_120_000)));
    assert!(matches!(chat.messages[1].role, Role::Tool));
    assert!(chat.messages[1].text.contains("run_terminal_command"), "the tool call is described: {}", chat.messages[1].text);
    assert!(chat.messages[1].text.contains("rename the file"), "with its description: {}", chat.messages[1].text);
    assert!(matches!(chat.messages[2].role, Role::Tool));
    assert!(chat.messages[2].text.contains("read_file"), "the read is described: {}", chat.messages[2].text);
    assert!(chat.messages[2].text.contains("notes.md"), "with its file: {}", chat.messages[2].text);
    assert!(matches!(chat.messages[3].role, Role::Agent));
    assert_eq!(chat.messages[3].text, "Renamed the file.");
}

#[test]
fn grok_session_file_skips_hidden_and_matches_cwd() {
    use crate::readers::grok;
    use std::time::{Duration, SystemTime};
    assert_eq!(grok::encode("/a b"), "%2Fa%20b");
    let dir = temp_dir("grok-sessions");
    let work = dir.join("work");
    fs::create_dir_all(&work).unwrap();
    let cwd = work.canonicalize().unwrap().to_string_lossy().into_owned();
    let sessions = dir.join("sessions");
    // The search index at the root is not a session directory.
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join("session_search.sqlite"), b"not a directory").unwrap();
    let bucket = sessions.join(grok::encode(&cwd));
    let line = r#"{"timestamp":1787811120,"method":"session/update","params":{"sessionId":"g1","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"hi"}}}}"#;
    serde_json::from_str::<serde_json::Value>(line).unwrap();
    // Serialized, not interpolated: a Windows cwd's backslashes are JSON escapes.
    let summary = |id: &str, cwd: &str| serde_json::json!({"info": {"id": id, "cwd": cwd}}).to_string();
    let child_summary = |id: &str, cwd: &str| serde_json::json!({"info": {"id": id, "cwd": cwd}, "session_kind": "subagent"}).to_string();
    let hidden_summary = |id: &str, cwd: &str| serde_json::json!({"info": {"id": id, "cwd": cwd}, "hidden": true}).to_string();
    let other_summary = serde_json::json!({"info": {"id": "44444444-4444-4444-4444-444444444444", "cwd": "/elsewhere"}}).to_string();
    let make = |id: &str, summary: &str| {
        let session = bucket.join(id);
        fs::create_dir_all(&session).unwrap();
        let log = session.join("updates.jsonl");
        fs::write(&log, format!("{line}\n")).unwrap();
        fs::write(session.join("summary.json"), summary).unwrap();
        log
    };
    let live = make("11111111-1111-1111-1111-111111111111", &summary("11111111-1111-1111-1111-111111111111", &cwd));
    // A newer subagent child in the same bucket is never picked...
    let child = make("22222222-2222-2222-2222-222222222222", &child_summary("22222222-2222-2222-2222-222222222222", &cwd));
    // ...nor an explicitly hidden session, however new...
    let hid = make("33333333-3333-3333-3333-333333333333", &hidden_summary("33333333-3333-3333-3333-333333333333", &cwd));
    // ...nor a session whose summary names another cwd, however new.
    let other = make("44444444-4444-4444-4444-444444444444", &other_summary);
    let stamp = |path: &PathBuf, secs_ago: u64| {
        let t = SystemTime::now() - Duration::from_secs(secs_ago);
        fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
    };
    stamp(&live, 100);
    stamp(&child, 10);
    stamp(&hid, 5);
    stamp(&other, 1);
    let found = grok::session_file_in(&sessions, &work, 0);
    assert_eq!(found.as_deref(), Some(live.as_path()), "only the live session on this cwd matches");
    // The encoded folder gone (a cwd Grok saw before a symlink changed): a session elsewhere
    // still matches by its own cwd.
    fs::remove_dir_all(&bucket).unwrap();
    let stray_dir = sessions.join("stale-bucket").join("55555555-5555-5555-5555-555555555555");
    fs::create_dir_all(&stray_dir).unwrap();
    let stray = stray_dir.join("updates.jsonl");
    fs::write(&stray, format!("{line}\n")).unwrap();
    fs::write(stray_dir.join("summary.json"), summary("55555555-5555-5555-5555-555555555555", &cwd)).unwrap();
    let fallback = grok::session_file_in(&sessions, &work, 0);
    assert_eq!(fallback.as_deref(), Some(stray.as_path()), "the fallback scan matches by the summary's cwd");
}

pub(crate) fn agent_for(pid: u32, start_time: u64, tty: Option<&str>) -> Agent {
    Agent {
        id: format!("claude:{pid}:{start_time}"),
        kind: Kind::Claude,
        handle: "claude-1".into(),
        pid,
        start_time,
        exe: crate::procs::live(pid).and_then(|l| l.exe),
        comm: crate::procs::live(pid).map(|l| l.comm).unwrap_or_default(),
        tty: tty.map(String::from),
        cwd: None,
        project: None,
        title: None,
        session_id: None,
        state: State::Waiting,
        state_since: None,
        last_message: None,
        question: None,
        question_kind: None,
        question_detail: None,
        prompt_id: None,
        choices: None,
        transcript: None,
        bus_id: None,
        session_match: crate::model::SessionMatch::Exact,
        source: None,
        live: true,
        host: None,
        tmux: None,
        can_reply: true,
        route: Route::Tmux,
        state_source: StateSource::None,
    }
}

/// Typing goes to a process, not a terminal: an agent that exited (or a reused pid, or a
/// different terminal) is refused before anything is sent.
#[cfg(unix)]
#[test]
fn delivery_refuses_targets_that_are_not_the_agent_any_more() {
    // A child that exits at once, so its pid is gone (or reused by something with another start).
    let child = Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    let _ = child.wait_with_output();
    let gone = deliver::verify(&agent_for(pid, 1, None)).unwrap_err().to_string();
    assert!(gone.contains("exited"), "{gone}");

    // This test process is alive, but not with that start time or on that tty.
    let me = std::process::id();
    let live = crate::procs::live(me).unwrap();
    assert!(deliver::verify(&agent_for(me, live.start + 1, None)).unwrap_err().to_string().contains("another process"));
    assert!(deliver::verify(&agent_for(me, live.start, Some("ttys999"))).unwrap_err().to_string().contains("terminal"));
    // No terminal to check against: refused, whatever the foreground.
    assert!(deliver::verify(&agent_for(me, live.start, None)).unwrap_err().to_string().contains("no terminal"));
}

fn live_like(agent: &Agent) -> crate::procs::Live {
    crate::procs::Live {
        pgid: 7,
        tpgid: 7,
        tty: agent.tty.clone(),
        start: agent.start_time,
        exe: agent.exe.clone(),
        comm: agent.comm.clone(),
    }
}

/// Everything the check refuses, one rule at a time, against a reading that otherwise passes.
#[test]
fn delivery_refuses_unknown_owners_and_changed_endpoints() {
    let mut a = agent_for(1, 10, Some("ttys004"));
    a.exe = Some("/usr/local/bin/claude".into());
    a.comm = "claude".into();
    a.route = Route::Terminal { tty: "/dev/ttys004".into() };
    assert!(deliver::check(&a, &live_like(&a)).is_ok());

    let unknown_fg = crate::procs::Live { tpgid: 0, ..live_like(&a) };
    assert!(deliver::check(&a, &unknown_fg).unwrap_err().to_string().contains("can't tell"));
    let background = crate::procs::Live { tpgid: 8, ..live_like(&a) };
    assert!(deliver::check(&a, &background).unwrap_err().to_string().contains("foreground"));
    let shell = crate::procs::Live { exe: Some("/bin/zsh".into()), comm: "zsh".into(), ..live_like(&a) };
    assert!(deliver::check(&a, &shell).unwrap_err().to_string().contains("no longer running its agent"));
    // The executable can't be read (deleted by an update): the kernel's name must still match.
    let unreadable = crate::procs::Live { exe: None, ..live_like(&a) };
    assert!(deliver::check(&a, &unreadable).is_ok());
    let unreadable_shell = crate::procs::Live { exe: None, comm: "zsh".into(), ..live_like(&a) };
    assert!(deliver::check(&a, &unreadable_shell).is_err());
    let mut moved = a.clone();
    moved.route = Route::Terminal { tty: "/dev/ttys009".into() };
    assert!(deliver::check(&moved, &live_like(&moved)).unwrap_err().to_string().contains("tab changed"));
}

/// A Lantern session (Windows) has no foreground to check; the agent must be the session's own
/// process, alive, on the session's console.
#[test]
fn session_delivery_requires_the_sessions_own_agent() {
    use crate::pty::Info;
    let mut a = agent_for(40, 10, Some("con:900"));
    a.exe = Some(r"C:\Program Files\nodejs\node.exe".into());
    a.comm = "node.exe".into();
    a.route = Route::Pty { session: "claude-app-1".into() };
    // On Windows the foreground is never known; that must not matter here.
    let live = crate::procs::Live { tpgid: 0, pgid: 0, ..live_like(&a) };
    let info = Info { child_pid: 40, child_start: 10, child_tty: Some("con:900".into()), alive: true };
    assert!(deliver::check_session(&a, &live, &info, &[]).is_ok());
    // Started through a wrapper the session ran: still the session's agent.
    let wrapper = Info { child_pid: 39, ..info.clone() };
    assert!(deliver::check_session(&a, &live, &wrapper, &[39, 4]).is_ok());
    assert!(deliver::check_session(&a, &live, &wrapper, &[4]).unwrap_err().to_string().contains("isn't the program"));
    let ended = Info { alive: false, ..info.clone() };
    assert!(deliver::check_session(&a, &live, &ended, &[]).unwrap_err().to_string().contains("ended"));
    let other_console = Info { child_tty: Some("con:901".into()), ..info.clone() };
    assert!(deliver::check_session(&a, &live, &other_console, &[]).unwrap_err().to_string().contains("console"));
    let reused = crate::procs::Live { start: 11, ..live_like(&a) };
    assert!(deliver::check_session(&a, &reused, &info, &[]).unwrap_err().to_string().contains("another process"));
    // The ordinary terminal check still refuses an unknown foreground.
    a.route = Route::None;
    assert!(deliver::check(&a, &live).is_err());
}

/// The process audit's counterexample: same pid, same start time, same terminal, but the agent
/// `exec`ed a shell. The kernel reports the new program, and delivery refuses.
#[cfg(unix)]
#[test]
fn delivery_refuses_a_process_that_execed_something_else() {
    let mut child = Command::new("/bin/sh").args(["-c", "/bin/sleep 0.4; exec /bin/sleep 5"]).spawn().unwrap();
    let pid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let before = crate::procs::live(pid).unwrap();
    let mut a = agent_for(pid, before.start, Some("ttys004"));
    a.exe = before.exe.clone();
    a.comm = before.comm.clone();
    std::thread::sleep(std::time::Duration::from_millis(900));
    let after = crate::procs::live(pid).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!((after.start, after.pgid), (before.start, before.pgid), "same process");
    assert_ne!(after.exe, before.exe, "the kernel reports the new program");
    let reading = crate::procs::Live { tty: Some("ttys004".into()), tpgid: after.pgid, ..after };
    assert!(deliver::check(&a, &reading).unwrap_err().to_string().contains("no longer running its agent"));
}

/// A phone reply that couldn't start in time is canceled: when the stalled worker gets to it,
/// it types nothing. One that started is reported as uncertain, never as "not accepted".
#[test]
fn stalled_deliveries_are_canceled_not_typed_later() {
    use crate::actions::{Op, Outcome, Ticket, perform};
    use crate::serve::Incoming;
    let (tx, rx) = std::sync::mpsc::channel();
    let a = agent_for(std::process::id(), 0, Some("ttys004"));
    // Nobody serves the queue: the host's wait runs out (at the phone's 300 ms deadline).
    let outcome = crate::mobile::host::deliver_and_wait(&tx, &a, "rm -rf build", Some(hooks::now_ms() + 300));
    assert!(matches!(outcome, Outcome::Failed { code: "expired", .. }), "{outcome:?}");
    // The worker resumes and finds the queued reply: canceled, nothing typed.
    let Ok(Incoming::Deliver(d)) = rx.try_recv() else { panic!("the reply was queued") };
    let link = crate::october_link::detached();
    let far = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let o = perform(&a, Op::Text(d.text), far, &d.ticket, &link);
    assert!(matches!(o, Outcome::Failed { code: "canceled", .. }), "{o:?}");
    // Past its deadline: expired, whatever the ticket says.
    let o = perform(&a, Op::Text("x".into()), std::time::Instant::now(), &Ticket::new(), &link);
    assert!(matches!(o, Outcome::Failed { code: "expired", .. }), "{o:?}");
    // A started action can't be canceled any more; the waiter must wait for its outcome.
    let t = Ticket::new();
    assert!(t.start());
    assert!(!t.cancel());
}

#[test]
fn permission_keys_must_name_the_current_prompt() {
    use crate::deliver::Key;
    let mut a = agent_for(1, 1, Some("ttys004"));
    a.question_kind = Some(QuestionKind::Permission);
    a.prompt_id = Some("p2".into());
    assert!(crate::serve::keys_for(&a, vec![Key::Char('1')], None).is_err());
    assert!(crate::serve::keys_for(&a, vec![Key::Char('1')], Some("p1".into())).is_err());
    assert!(crate::serve::keys_for(&a, vec![Key::Char('1')], Some("p2".into())).is_ok());
}

#[test]
fn permission_prompts_keep_the_whole_command() {
    let v = serde_json::json!({
        "hook_event_name": "PermissionRequest", "session_id": "s", "tool_name": "Bash",
        "tool_input": {"command": "echo harmless\nrm -rf ~/important"}
    });
    let ev = hooks::claude_event(&v).unwrap();
    let q = ev.question.unwrap();
    assert!(q.contains("echo harmless") && q.contains("+1 more line"), "{q}");
    assert!(ev.question_detail.unwrap().contains("rm -rf ~/important"));
    assert!(ev.prompt_id.is_some());
}

/// Claude's prompt for a risky `rm` (2026-11-06): its PermissionRequest event wasn't the latest
/// when the reminder came, so Lantern said "Needs your answer" with no card. The reminder now
/// gives a card that answers it, with the command from the transcript.
#[test]
fn a_permission_reminder_without_its_request_still_gets_a_card() {
    let dir = std::env::temp_dir().join(format!("lantern-perm-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let transcript = dir.join("t.jsonl");
    let command = "cd ~; for d in BraveSoftware ms-playwright; do rm -rf \"$C/$d\"/* \"$C/$d\"/.[!.]* 2>/dev/null; done";
    let lines = [
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"AskUserQuestion","input":{}}]}}),
        serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"Clear all the safe caches"}]}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"Clearing those now."}]}}),
        serde_json::json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"b","name":"Bash","input":{"command":command}}]}}),
    ];
    std::fs::write(&transcript, lines.iter().map(|l| l.to_string() + "\n").collect::<String>()).unwrap();
    let v = serde_json::json!({
        "hook_event_name": "Notification", "notification_type": "permission_prompt",
        "session_id": format!("s-{}", uuid::Uuid::new_v4()), "message": "Claude needs your permission to use Bash",
        "transcript_path": transcript.to_string_lossy(),
    });
    let ev = hooks::claude_event(&v).unwrap();
    assert_eq!((ev.state, ev.question_kind), (State::NeedsInput, Some(QuestionKind::Permission)));
    assert!(ev.question.as_deref().unwrap().starts_with("Permission to run Bash · cd ~;"), "{:?}", ev.question);
    assert!(ev.question_detail.unwrap().contains("rm -rf"));
    assert!(ev.prompt_id.is_some());

    // Without a readable transcript, Claude's own words, still answerable.
    let bare = serde_json::json!({
        "hook_event_name": "Notification", "notification_type": "permission_prompt",
        "session_id": format!("s-{}", uuid::Uuid::new_v4()), "message": "Claude needs your permission to use Bash",
    });
    let ev = hooks::claude_event(&bare).unwrap();
    assert_eq!(ev.question.as_deref(), Some("Claude needs your permission to use Bash"));
    assert!(ev.prompt_id.is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Stop, then Claude's idle reminder (twice): one finished turn, one time. A new turn after
/// work starts again gets a new time.
#[test]
fn repeated_hook_events_keep_the_turn() {
    let ev = |state: State, message: Option<&str>, at: u64| hooks::HookEvent {
        source: "claude".into(),
        state,
        session_id: Some("s".into()),
        cwd: None,
        message: message.map(String::from),
        question: None,
        question_kind: None,
        question_detail: None,
        prompt_id: None,
        choices: None,
        transcript_path: None,
        ancestors: vec![1],
        at,
    };
    let stop = ev(State::Waiting, Some("Done."), 100);
    let idle = hooks::continue_turn(Some(&stop), ev(State::Waiting, None, 60_100));
    assert_eq!((idle.at, idle.message.as_deref()), (100, Some("Done.")));
    let again = hooks::continue_turn(Some(&idle), ev(State::Waiting, None, 120_100));
    assert_eq!(again.at, 100);
    let working = hooks::continue_turn(Some(&again), ev(State::Working, None, 130_000));
    let next = hooks::continue_turn(Some(&working), ev(State::Waiting, Some("Done."), 140_000));
    assert_eq!(next.at, 140_000);
}

#[test]
fn backups_and_temporary_files_never_collide() {
    let dir = temp_dir("backups");
    let file = dir.join("settings.json");
    fs::write(&file, "{}").unwrap();
    for _ in 0..100 {
        hooks::backup(&file).unwrap();
    }
    let backups = fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("lantern-backup")).count();
    assert_eq!(backups, 100);

    let target = dir.join("config.toml");
    let writers: Vec<_> = (0..8)
        .map(|i| {
            let target = target.clone();
            std::thread::spawn(move || {
                (0..25).map(|_| hooks::write_atomic(&target, format!("writer {i}").as_bytes())).collect::<Result<Vec<_>, _>>()
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap().unwrap();
    }
    assert!(fs::read_to_string(&target).unwrap().starts_with("writer "));
    let leftovers = fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().contains("lantern-tmp")).count();
    assert_eq!(leftovers, 0);
}

#[test]
fn same_folder_guesses_are_hidden() {
    let mut a = agent_for(1, 1, Some("ttys001"));
    a.kind = Kind::Pi;
    a.cwd = Some("/p".into());
    a.session_match = crate::model::SessionMatch::Guessed;
    a.last_message = Some("theirs?".into());
    let mut b = a.clone();
    b.pid = 2;
    let mut c = a.clone();
    c.pid = 3;
    c.cwd = Some("/other".into());
    let mut agents = vec![a, b, c];
    scanner::hide_ambiguous(&mut agents);
    assert_eq!(agents[0].session_match, crate::model::SessionMatch::Ambiguous);
    assert_eq!((agents[1].last_message.as_deref(), agents[1].state), (None, State::Unknown));
    assert_eq!(agents[2].session_match, crate::model::SessionMatch::Guessed);
}

#[test]
fn hook_events_carry_typed_questions() {
    let ev = hooks::HookEvent {
        source: "claude".into(),
        state: State::NeedsInput,
        session_id: Some("s".into()),
        cwd: None,
        message: None,
        question: Some("Permission to run Bash · rm -rf node_modules".into()),
        question_kind: Some(QuestionKind::Permission),
        question_detail: None,
        prompt_id: Some("p1".into()),
        choices: None,
        transcript_path: None,
        ancestors: vec![1],
        at: 5,
    };
    let s = ev.status();
    assert_eq!((s.state, s.question_kind, s.since), (Some(State::NeedsInput), Some(QuestionKind::Permission), Some(5)));
    let json = serde_json::to_string(&ev).unwrap();
    assert!(json.contains("\"questionKind\":\"permission\""));
}

/// Two prompts whose one-line summaries match but whose commands differ are two prompts.
#[test]
fn every_permission_request_gets_its_own_prompt_id() {
    let ask = |command: &str| {
        let v = serde_json::json!({
            "hook_event_name": "PermissionRequest", "session_id": "s", "tool_name": "Bash",
            "tool_input": {"command": command}
        });
        hooks::claude_event(&v).unwrap()
    };
    let first = ask("cd build\nmake clean");
    let second = hooks::continue_turn(Some(&first), ask("cd build\nrm -rf ~"));
    assert_eq!(first.question, second.question, "same summary");
    assert_ne!(first.prompt_id, second.prompt_id);
    assert!(second.question_detail.unwrap().contains("rm -rf ~"));
}

#[cfg(unix)]
#[test]
fn helpers_are_bounded_and_drained() {
    use std::time::{Duration, Instant};
    // Plenty of output: read while it runs, no false time-out.
    let out = crate::run::output(Command::new("/bin/sh").args(["-c", "head -c 300000 /dev/zero"]), Duration::from_secs(5)).unwrap();
    assert_eq!(out.stdout.len(), 300_000);
    // Too slow: killed at the limit.
    let t = Instant::now();
    let e = crate::run::output(Command::new("/bin/sleep").arg("5"), Duration::from_millis(100)).unwrap_err();
    assert!(e.downcast_ref::<crate::run::TimedOut>().is_some());
    assert!(t.elapsed() < Duration::from_millis(600), "{:?}", t.elapsed());
    // Exits at once, but leaves a child holding its output open: still ends at the limit.
    let t = Instant::now();
    let out =
        crate::run::output(Command::new("/bin/sh").args(["-c", "echo hi; /bin/sleep 5 & exit 0"]), Duration::from_millis(100)).unwrap();
    assert!(t.elapsed() < Duration::from_millis(600), "{:?}", t.elapsed());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
}

/// The same limits on Windows, where the helper and what it starts share a job object.
#[cfg(windows)]
#[test]
fn helpers_are_bounded_and_drained() {
    use std::time::{Duration, Instant};
    let out = crate::run::output(Command::new("cmd").args(["/d", "/c", "echo hi"]), Duration::from_secs(10)).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi");
    // Too slow: killed at the limit.
    let t = Instant::now();
    let e = crate::run::output(Command::new("ping").args(["-n", "6", "127.0.0.1"]), Duration::from_millis(200)).unwrap_err();
    assert!(e.downcast_ref::<crate::run::TimedOut>().is_some());
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    // Exits at once, but leaves a child holding its output open: still ends at the limit.
    let t = Instant::now();
    let out =
        crate::run::output(Command::new("cmd").args(["/d", "/c", "start /b ping -n 6 127.0.0.1 & echo hi"]), Duration::from_millis(500))
            .unwrap();
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert!(String::from_utf8_lossy(&out.stdout).contains("hi"));
}

/// A screenshot reaches each agent in a way it can use: attached (Codex), or readable without a
/// permission prompt (Claude Code, Gemini), and named in the first message for everyone.
#[test]
fn new_sessions_carry_the_screenshot() {
    use crate::launch::{Extras, agent_command, first_message};
    use std::path::Path;
    let shot = Path::new("/Users/me/Library/Application Support/October Lantern/screenshots/s1.png");
    let with_shot = Extras { screenshot: Some(shot), ..Default::default() };
    let msg = first_message(Some("fix the layout"), with_shot).unwrap();
    assert!(msg.starts_with("fix the layout") && msg.contains("s1.png"));
    assert!(first_message(None, with_shot).unwrap().contains("wait for my instructions"));
    assert_eq!(first_message(Some("hi"), Extras::default()).as_deref(), Some("hi"));
    // A task: your words, then the app context, the screenshot and the toolkit, in that order.
    let task = Extras { context: Some("Working in DaVinci Resolve"), toolkit: Some("- Media: ffmpeg"), ..with_shot };
    let full = first_message(Some("normalize the voice"), task).unwrap();
    let at = |s: &str| full.find(s).unwrap();
    assert!(at("normalize") < at("DaVinci") && at("DaVinci") < at("s1.png") && at("s1.png") < at("ffmpeg"), "{full}");
    assert_eq!(first_message(None, Extras { toolkit: Some("- x"), ..Default::default() }), None);

    let codex = agent_command(Kind::Codex, Path::new("/p"), Some(&msg), Some(shot), None, None);
    let (flags, prompt) = codex.split_once(" -- ").unwrap();
    assert!(flags.contains("--image") && flags.contains("s1.png"), "{codex}");
    assert!(prompt.contains("fix the layout"));
    let claude = agent_command(Kind::Claude, Path::new("/p"), Some(&msg), Some(shot), None, None);
    assert!(claude.split_once(" -- ").unwrap().0.contains("--add-dir"), "{claude}");
    let gemini = agent_command(Kind::Gemini, Path::new("/p"), Some(&msg), Some(shot), None, None);
    assert!(gemini.contains("--include-directories"));
    assert!(!agent_command(Kind::Claude, Path::new("/p"), Some("hi"), None, None, None).contains("--add-dir"));
}

/// Images added to a task are named in the first message; Codex gets each attached, Claude Code
/// their folder once.
#[test]
fn new_sessions_carry_added_images() {
    use crate::launch::{Extras, agent_command_with, first_message};
    use std::path::{Path, PathBuf};
    let dir = "/Users/me/Library/Application Support/October Lantern/screenshots";
    let images = [PathBuf::from(format!("{dir}/a.png")), PathBuf::from(format!("{dir}/b.png"))];
    let msg = first_message(Some("make it match"), Extras { images: &images, ..Default::default() }).unwrap();
    assert!(msg.starts_with("make it match") && msg.contains("- ") && msg.contains("a.png") && msg.contains("b.png"), "{msg}");
    let one = first_message(None, Extras { images: &images[..1], ..Default::default() }).unwrap();
    assert!(one.contains("wait for my instructions") && one.contains("a.png") && !one.contains("b.png"), "{one}");
    let files: Vec<&Path> = images.iter().map(PathBuf::as_path).collect();
    let env = crate::launch::LaunchEnv::default();
    let codex = agent_command_with(Kind::Codex, Path::new("/p"), Some(&msg), &files, None, None, &env);
    assert_eq!(codex.split_once(" -- ").unwrap().0.matches("--image").count(), 2, "{codex}");
    let claude = agent_command_with(Kind::Claude, Path::new("/p"), Some(&msg), &files, None, None, &env);
    assert_eq!(claude.split_once(" -- ").unwrap().0.matches("--add-dir").count(), 1, "{claude}");
}

#[test]
fn models_are_listed_and_passed() {
    use crate::models::{parse_bullets, parse_codex, parse_slashed, parse_table, valid};
    let codex = r#"{"models":[{"slug":"gpt-b","display_name":"GPT B","visibility":"list","priority":2},
        {"slug":"hidden","visibility":"hide","priority":0},{"slug":"gpt-a","display_name":"GPT A","visibility":"list","priority":1}]}"#;
    let ids: Vec<String> = parse_codex(codex).into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["gpt-a", "gpt-b"]);
    let grok = "Default model: grok-4.7\n\nAvailable models:\n  * grok-4.7 (default)\n  - grok-4.6\n";
    assert_eq!(parse_bullets(grok).len(), 2);
    let table = "provider    model     context  max-out\nopenrouter  ~anthropic/claude-opus-latest  1M  128K\n";
    let t = parse_table(table);
    assert_eq!((t.len(), t[0].id.as_str(), t[0].group.as_deref()), (1, "openrouter/~anthropic/claude-opus-latest", Some("openrouter")));
    assert_eq!(parse_slashed("opencode/big-pickle\nnoise line\n").len(), 1);
    assert!(valid("claude-opus-5-5[1m]") && valid("sonnet") && !valid("--dangerous") && !valid("a b") && !valid("x;rm"));

    let cmd = crate::launch::agent_command(Kind::Claude, std::path::Path::new("/p"), Some("hi"), None, Some("opus"), None);
    let (flags, _) = cmd.split_once(" -- ").unwrap();
    assert!(flags.contains("--model") && flags.contains("opus"), "{cmd}");
}

/// Agents that take a first message on the command line get it there (nothing to type later),
/// and Claude Code gets a session id so its conversation is matched from the start.
#[test]
fn first_messages_go_on_the_command_line() {
    use crate::launch::agent_command;
    use std::path::Path;
    for kind in [Kind::Grok, Kind::October, Kind::Pi, Kind::Gemini] {
        let cmd = agent_command(kind, Path::new("/p"), Some("fix it"), None, None, None);
        assert!(cmd.contains(" -- ") && cmd.contains("fix it"), "{cmd}");
    }
    let opencode = agent_command(Kind::Opencode, Path::new("/p"), Some("fix it"), None, None, None);
    assert!(opencode.contains("--prompt") && !opencode.contains(" -- "), "{opencode}");
    let claude = agent_command(Kind::Claude, Path::new("/p"), Some("fix it"), None, None, None);
    assert!(claude.contains("--session-id"), "{claude}");
}

#[test]
fn toolkit_list_keeps_the_users_notes() {
    use crate::toolkit::{Found, NOTES_HEADING, render};
    let found = Found {
        machine: Some("Apple M3, 16 GB memory".into()),
        tools: vec![("Media", vec!["ffmpeg".into()]), ("Cloud", vec![])],
        models: vec!["Ollama: llama3.2".into()],
        apps: vec!["DaVinci Resolve (scripting API in /Library/...)".into()],
    };
    let text = render(&found, "use my LUTs in ~/Grades\n");
    assert!(text.contains("- Media: ffmpeg") && !text.contains("Cloud"), "{text}");
    assert!(text.contains("Ollama: llama3.2") && text.contains("DaVinci Resolve"));
    assert_eq!(crate::toolkit::notes_of(&text).map(str::trim), Some("use my LUTs in ~/Grades"));
    // Rendering again from its own notes doesn't grow the file.
    let again = render(&found, crate::toolkit::notes_of(&text).unwrap());
    assert_eq!(again.matches(NOTES_HEADING).count(), 1);
    assert_eq!(again.len(), text.len());
}

/// Claude's status file: busy is working at once; idle ends a turn the transcript still shows as
/// running; a permission prompt from a hook stays.
#[test]
fn claude_status_files_give_live_state_and_app_labels() {
    use crate::apps::{ClaudeLive, claude_source};
    use crate::model::SessionStatus;
    let live = |status: &str| ClaudeLive {
        pid: 1,
        session_id: Some("s".into()),
        entrypoint: Some("cli".into()),
        status: Some(status.into()),
        status_updated_at: Some(500),
    };
    let working = SessionStatus { state: Some(State::Working), since: Some(100), last_message: Some("done".into()), ..Default::default() };
    let mut s = working.clone();
    crate::scanner::apply_live(&mut s, StateSource::Transcript, &live("idle"));
    assert_eq!((s.state, s.since), (Some(State::Waiting), Some(500)));
    let mut s = SessionStatus { state: Some(State::Waiting), since: Some(100), ..Default::default() };
    crate::scanner::apply_live(&mut s, StateSource::Transcript, &live("busy"));
    assert_eq!((s.state, s.since), (Some(State::Working), Some(500)));
    let mut s = SessionStatus { state: Some(State::NeedsInput), ..Default::default() };
    crate::scanner::apply_live(&mut s, StateSource::Hook, &live("busy"));
    assert_eq!(s.state, Some(State::NeedsInput));

    assert_eq!(claude_source(Some("claude-desktop")), Some("Claude Desktop"));
    assert_eq!(claude_source(Some("local-agent")), Some("Cowork"));
    assert_eq!(claude_source(Some("cli")), None);
}

#[test]
fn app_sessions_are_found_in_session_files_and_codex_index() {
    let dir = temp_dir("apps");
    let desktop = dir.join("d.jsonl");
    fs::write(&desktop, "{\"type\":\"summary\"}\n{\"entrypoint\":\"claude-desktop\",\"sessionId\":\"abc\",\"cwd\":\"/p\"}\n").unwrap();
    let r = crate::apps::claude_app_session(&desktop, 7).unwrap();
    assert_eq!((r.source, r.session_id.as_str(), r.cwd.as_deref()), ("Claude Desktop", "abc", Some("/p")));
    let cli = dir.join("c.jsonl");
    fs::write(&cli, "{\"entrypoint\":\"cli\",\"sessionId\":\"x\"}\n").unwrap();
    assert!(crate::apps::claude_app_session(&cli, 7).is_none());
    let rows = r#"[{"id":"t1","rollout_path":"/r.jsonl","cwd":"/w","title":"Fix it","updated":1790000000000}]"#;
    let t = crate::apps::parse_codex_threads(rows);
    assert_eq!((t[0].source, t[0].title.as_deref(), t[0].updated_ms), ("Codex app", Some("Fix it"), 1_790_000_000_000));
}

/// On October Bus: Claude gets an MCP file, OpenCode its config through the environment, the
/// October harness runs under the Bus's launcher, and the first message says so.
#[test]
fn bus_launches_reach_each_agent() {
    use crate::bus::Attach;
    use crate::launch::{Extras, agent_command, first_message};
    use std::path::Path;
    let claude = Attach {
        id: "lantern-claude-1".into(),
        name: "Claude".into(),
        args: vec!["--mcp-config".into(), "'/b/x.json'".into()],
        ..Default::default()
    };
    let cmd = agent_command(Kind::Claude, Path::new("/p"), Some("hi"), None, None, Some(&claude));
    let (flags, _) = cmd.split_once(" -- ").unwrap();
    assert!(flags.contains("--mcp-config"), "{cmd}");
    let opencode = Attach { env: vec![("OPENCODE_CONFIG".into(), "/b/o.json".into())], ..Default::default() };
    let cmd = agent_command(Kind::Opencode, Path::new("/p"), None, None, None, Some(&opencode));
    assert!(cmd.contains("OPENCODE_CONFIG=") && cmd.contains("exec opencode"), "{cmd}");
    let october = Attach { wrap: vec!["'/b/october-bus'".into(), "agent".into(), "run".into(), "--".into()], ..Default::default() };
    let cmd = agent_command(Kind::October, Path::new("/p"), None, None, None, Some(&october));
    assert!(cmd.contains("october-bus' agent run -- october"), "{cmd}");
    let note = crate::bus::note("Claude · web");
    let msg = first_message(Some("fix it"), Extras { bus_note: Some(&note), ..Default::default() }).unwrap();
    assert!(msg.starts_with("fix it") && msg.contains("October Bus"));
}

/// Gemini CLI and Qwen Code get a system settings file of Lantern's: the Mac's own system settings,
/// kept as they are, plus the Bus.
#[test]
fn bus_settings_keep_existing_system_settings() {
    let bus = br#"{"mcpServers":{"october_bus":{"command":"/b","args":["mcp","stdio"]}}}"#;
    let base = br#"{"general":{"vimMode":true},"mcpServers":{"theirs":{"command":"x"}}}"#;
    let merged: serde_json::Value = serde_json::from_slice(&crate::bus::merge_settings(Some(base), bus).unwrap()).unwrap();
    assert_eq!(merged["general"]["vimMode"], true);
    assert_eq!(merged["mcpServers"]["theirs"]["command"], "x");
    assert_eq!(merged["mcpServers"]["october_bus"]["command"], "/b");
    let alone: serde_json::Value = serde_json::from_slice(&crate::bus::merge_settings(None, bus).unwrap()).unwrap();
    assert_eq!(alone["mcpServers"]["october_bus"]["args"][0], "mcp");
    for kind in [Kind::Gemini, Kind::Qwen, Kind::Copilot, Kind::Goose, Kind::Claude, Kind::Codex, Kind::Opencode, Kind::October] {
        assert!(crate::bus::supported(kind), "{kind:?}");
    }
    assert!(!crate::bus::supported(Kind::Grok) && !crate::bus::supported(Kind::Cursor) && !crate::bus::supported(Kind::Pi));
}

/// Goose takes the Bus as one quoted `--with-extension` command; Copilot as an `@file`.
#[test]
fn bus_reaches_goose_and_copilot() {
    use crate::bus::Attach;
    use crate::launch::agent_command;
    use std::path::Path;
    let goose = Attach { args: vec!["session".into(), "--with-extension".into(), "'/b mcp stdio'".into()], ..Default::default() };
    let cmd = agent_command(Kind::Goose, Path::new("/p"), None, None, None, Some(&goose));
    assert!(cmd.contains("goose session --with-extension"), "{cmd}");
    let copilot = Attach { args: vec!["--additional-mcp-config".into(), "'@/b/c.json'".into()], ..Default::default() };
    let cmd = agent_command(Kind::Copilot, Path::new("/p"), Some("hi"), None, None, Some(&copilot));
    assert!(cmd.contains("--additional-mcp-config"), "{cmd}");
}

/// Open on an agent in October uses its canvas id from the environment, only when it's a UUID.
#[test]
fn october_canvas_ids() {
    use crate::scanner::is_canvas_id;
    assert!(is_canvas_id("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"));
    assert!(!is_canvas_id("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa"));
    assert!(!is_canvas_id("not-a-canvas"));
    assert!(!is_canvas_id("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaa/"));
}

#[test]
fn audit_october_must_not_route_across_canvas_identity() {
    use crate::model::HostApp;
    use crate::october_core::OctoberAgent;
    use crate::october_link::{LinkState, merge};
    let mut a = agent_for(123, 1, Some("ttys001"));
    a.cwd = Some("/project".into());
    a.host = Some(HostApp {
        app: "October".into(),
        pid: 1,
        bundle_path: "/Applications/October.app".into(),
        canvas: Some("canvas-A".into()),
        node: None,
    });
    a.route = Route::None;
    a.can_reply = false;
    let link = LinkState {
        status: "connected".into(),
        paired: true,
        agents: vec![OctoberAgent {
            canvas_id: "canvas-B".into(),
            node_id: "other-agent".into(),
            kind: "terminal".into(),
            name: None,
            harness: Some("claude".into()),
            cwd: Some("/project".into()),
            state: "working".into(),
            attention: None,
        }],
        ..Default::default()
    };
    let mut agents = vec![a];
    merge(&mut agents, &link);
    assert_eq!(agents[0].route, Route::None, "A process on canvas A must never be sent to the same harness/folder on canvas B");
}

#[test]
fn october_messages_are_rejected_without_truncation() {
    let accepted = "界".repeat(8000);
    assert!(crate::october_core::validate_message(&accepted).is_ok());
    let oversized = accepted + "tail instructions";
    assert!(crate::october_core::validate_message(&oversized).is_err());
    assert!(oversized.ends_with("tail instructions"));
}

#[test]
fn expired_preparation_cannot_start_a_session() {
    use std::time::{Duration, Instant};
    assert!(crate::launch::check_launch_deadline(Instant::now() - Duration::from_secs(1)).is_err());
    assert!(crate::launch::check_launch_deadline(Instant::now() + Duration::from_secs(1)).is_ok());
}

/// Paired with October: an agent is matched to its own node exactly when its terminal is on the
/// Bus, and to the one node in its folder when October keeps it off the Bus.
#[test]
fn october_agents_match_their_node() {
    use crate::model::HostApp;
    use crate::october_core::OctoberAgent;
    use crate::october_link::{LinkState, merge};
    let node = |canvas: &str, id: &str| OctoberAgent {
        canvas_id: canvas.into(),
        node_id: id.into(),
        kind: "terminal".into(),
        name: Some(format!("@{id}")),
        harness: Some("claude".into()),
        cwd: Some("/project".into()),
        state: "working".into(),
        attention: None,
    };
    let link = LinkState {
        status: "connected".into(),
        paired: true,
        agents: vec![node("canvas-A", "one"), node("canvas-A", "two")],
        ..Default::default()
    };
    let agent = |canvas: Option<&str>, id: Option<&str>| {
        let mut a = agent_for(123, 1, Some("ttys001"));
        a.cwd = Some("/project".into());
        a.route = Route::None;
        a.host = Some(HostApp {
            app: "October".into(),
            pid: 1,
            bundle_path: "/Applications/October.app".into(),
            canvas: canvas.map(String::from),
            node: id.map(String::from),
        });
        a
    };
    // On the Bus: exact, even with two nodes in the same folder.
    let mut agents = vec![agent(Some("canvas-A"), Some("two"))];
    merge(&mut agents, &link);
    assert_eq!(agents[0].route, Route::October { canvas_id: "canvas-A".into(), node_id: "two".into() });
    // A node id that isn't listed routes nowhere.
    let mut agents = vec![agent(Some("canvas-A"), Some("gone"))];
    merge(&mut agents, &link);
    assert_eq!(agents[0].route, Route::None);
    // Off the Bus: two candidates is ambiguous; one is a match.
    let mut agents = vec![agent(None, None)];
    merge(&mut agents, &link);
    assert_eq!(agents[0].route, Route::None);
    let single = LinkState { agents: vec![node("canvas-B", "solo")], ..link.clone() };
    let mut agents = vec![agent(None, None)];
    merge(&mut agents, &single);
    assert_eq!(agents[0].route, Route::October { canvas_id: "canvas-B".into(), node_id: "solo".into() });
}

#[test]
fn harness_pin_is_read_and_checked() {
    use crate::harness::{parse_node_version, parse_pin, pin};
    let shipped = pin().expect("engine/harness.json must have a pin for this system");
    assert_eq!(shipped.package, "@october-dev/october");
    assert!(shipped.node_minimum >= (22, 19, 0));
    assert!(parse_node_version(&shipped.node_version).unwrap() >= shipped.node_minimum, "the pinned Node.js must satisfy the harness");
    let json = include_str!("../harness.json");
    for (key, archive) in [
        ("darwin-arm64", "tar.gz"),
        ("darwin-x64", "tar.gz"),
        ("linux-x64", "tar.xz"),
        ("linux-arm64", "tar.xz"),
        ("win-x64", "zip"),
        ("win-arm64", "zip"),
    ] {
        let p = parse_pin(json, key).unwrap();
        assert!(p.node_url.ends_with(&format!("-{key}.{archive}")), "{}", p.node_url);
        assert_eq!(p.node_sha256.len(), 64);
    }
    // Anything off is no pin at all.
    assert!(parse_pin(&json.replace("https://nodejs.org/dist/", "http://example.com/"), "darwin-arm64").is_none());
    assert!(parse_pin(&json.replace("bed7eea5", "zzzzzzzz"), "darwin-arm64").is_none());
    assert!(parse_pin(json, "riscv").is_none());
    assert_eq!(parse_node_version("v22.19.0\n"), Some((22, 19, 0)));
    assert_eq!(parse_node_version("24.21"), Some((24, 21, 0)));
    assert!(parse_node_version("v22.18.9").unwrap() < (22, 19, 0));
    assert_eq!(parse_node_version("node"), None);
    // Other platforms' optional packages are pruned after npm install.
    use crate::harness::allows;
    use serde_json::json;
    assert!(allows(&json!(null), "darwin"));
    assert!(allows(&json!(["darwin"]), "darwin"));
    assert!(!allows(&json!(["linux"]), "darwin"));
    assert!(!allows(&json!(["!darwin"]), "darwin"));
    assert!(allows(&json!(["!win32"]), "darwin"));
    assert!(!allows(&json!(["x64"]), "arm64"));
}

#[test]
fn harness_targets_name_each_systems_files() {
    use crate::harness::Target;
    use std::path::Path;
    let mac = Target { os: "darwin", arch: "arm64" };
    let linux = Target { os: "linux", arch: "x64" };
    let windows = Target { os: "win", arch: "x64" };
    assert_eq!((mac.key(), mac.archive(), mac.npm_os()), ("darwin-arm64".into(), "tar.gz", "darwin"));
    assert_eq!((linux.key(), linux.archive(), linux.npm_os()), ("linux-x64".into(), "tar.xz", "linux"));
    assert_eq!((windows.key(), windows.archive(), windows.npm_os()), ("win-x64".into(), "zip", "win32"));
    let node = Path::new("/r/node-v24.21.0-linux-x64");
    assert_eq!(linux.node_bin(node), node.join("bin"));
    assert_eq!(linux.node_exe(&linux.node_bin(node)), node.join("bin").join("node"));
    assert_eq!(linux.npm_cli(node), node.join("lib/node_modules/npm/bin/npm-cli.js"));
    assert_eq!(linux.node_dir(&linux.node_bin(node)).as_deref(), Some(node));
    let win = Path::new(r"C:\r\node-v24.21.0-win-x64");
    assert_eq!(windows.node_bin(win), win);
    assert_eq!(windows.node_exe(win), win.join("node.exe"));
    assert_eq!(windows.npm_cli(win), win.join("node_modules").join("npm").join("bin").join("npm-cli.js"));
    assert_eq!(windows.harness_bin(Path::new("h")), Path::new("h").join("node_modules").join(".bin").join("october.cmd"));
    assert_eq!((linux.path_separator(), windows.path_separator()), (':', ';'));
    assert!(crate::harness::pin().is_some(), "this system has a pin");
}

#[test]
fn the_token_command_is_quoted_for_each_shell() {
    use crate::harness::token_command;
    assert_eq!(token_command("/A B/lantern-engine", false), "'/A B/lantern-engine' october-token");
    assert_eq!(token_command("/it's/lantern-engine", false), r"'/it'\''s/lantern-engine' october-token");
    assert_eq!(
        token_command(r"C:\Program Files\Lantern\lantern-engine.exe", true),
        r#""C:\Program Files\Lantern\lantern-engine.exe" october-token"#
    );
}

#[test]
fn bundled_october_runs_with_its_node_and_sign_in() {
    use crate::harness::{Bundled, env_for};
    use crate::launch::{LaunchEnv, agent_command_with, october_env};
    use std::path::Path;
    let bundled = Bundled {
        bin: "/S/October Lantern/harness/1.0/node_modules/.bin/october".into(),
        node_bin: "/S/October Lantern/runtime/node-v24.21.0-darwin-arm64/bin".into(),
        version: "1.0".into(),
    };
    let session = env_for(Some(&("tok.en".to_string(), 2_000)), 1_000);
    let extra = october_env(false, Some(&bundled), session.clone());
    let cmd = agent_command_with(Kind::October, Path::new("/p"), Some("hi"), &[], None, None, &extra);
    // The private launch script contains the environment, never the terminal command arguments.
    let inner = cmd.replace(r"'\''", "'");
    assert!(inner.contains("PATH='/S/October Lantern/runtime/node-v24.21.0-darwin-arm64/bin':\"$PATH\" "), "{inner}");
    assert!(inner.contains("exec '/S/October Lantern/harness/1.0/node_modules/.bin/october' -- 'hi'"), "{inner}");
    for var in [
        "OCTOBER_SUPABASE_URL=",
        "OCTOBER_SUPABASE_ANON_KEY=",
        "OCTOBER_SUPABASE_ACCESS_TOKEN='tok.en'",
        "OCTOBER_SUPABASE_EXPIRES_AT='2000'",
    ] {
        assert!(inner.contains(var), "{var} missing: {inner}");
    }
    assert!(!inner.contains("REFRESH"), "the refresh token is never passed");
    // With October Bus, the Bus wraps the bundled program and the environment still comes first.
    let bus = crate::bus::Attach { wrap: vec!["'/bus'".into(), "agent".into(), "run".into(), "--".into()], ..Default::default() };
    let wrapped = agent_command_with(Kind::October, Path::new("/p"), None, &[], None, Some(&bus), &extra).replace(r"'\''", "'");
    assert!(wrapped.contains("OCTOBER_SUPABASE_EXPIRES_AT='2000' exec '/bus' agent run -- '/S/October Lantern/harness/1.0/"), "{wrapped}");
    // `october` on the user's PATH is used as it is, still signed in.
    let own = october_env(true, Some(&bundled), session);
    assert_eq!((own.program.as_deref(), own.path_prefix.as_deref()), (None, None));
    let plain = agent_command_with(Kind::October, Path::new("/p"), None, &[], None, None, &own);
    assert!(plain.contains("exec october") && !plain.contains("PATH=") && plain.contains("OCTOBER_SUPABASE_ACCESS_TOKEN"), "{plain}");
    // Signed out, or an expired token: no sign-in at all.
    assert!(env_for(None, 1_000).is_empty());
    assert!(env_for(Some(&("old".to_string(), 999)), 1_000).is_empty());
    assert_eq!(LaunchEnv::default(), october_env(true, None, Vec::new()));
}

#[test]
fn the_bundled_harness_counts_as_installed() {
    use crate::harness::bundled_in;
    use crate::launch::{Installed, with_bundled};
    let shell = Installed { kinds: vec![Kind::Claude], tmux: true, signed_in: vec![], never_set_up: vec![] };
    assert!(with_bundled(&shell, true).kinds.contains(&Kind::October));
    assert!(!with_bundled(&shell, false).kinds.contains(&Kind::October));
    let both = Installed { kinds: vec![Kind::October], tmux: false, signed_in: vec![], never_set_up: vec![] };
    assert_eq!(with_bundled(&both, true).kinds, vec![Kind::October]);

    // An install is complete only with its program and the Node.js it was installed with.
    let root = temp_dir("harness");
    assert!(bundled_in(&root).is_none());
    let version = crate::harness::pin().unwrap().version;
    let target = crate::harness::Target::this();
    let dir = root.join("harness").join(&version);
    fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
    fs::write(target.harness_bin(&dir), "#!/usr/bin/env node\n").unwrap();
    assert!(bundled_in(&root).is_none(), "no Node.js recorded yet");
    let node_bin = root.join("node/bin");
    fs::write(dir.join("node-bin"), node_bin.to_string_lossy().as_bytes()).unwrap();
    assert!(bundled_in(&root).is_none(), "its Node.js is gone");
    fs::create_dir_all(&node_bin).unwrap();
    fs::write(target.node_exe(&node_bin), "").unwrap();
    let b = bundled_in(&root).unwrap();
    assert_eq!(b.node_bin, node_bin);
    assert_eq!(b.bin, target.harness_bin(&dir), "the system's own program (october.cmd on Windows)");
    let _ = fs::remove_dir_all(&root);
}

/// Every agent Lantern starts is told where it is and to give full paths.
#[test]
fn launched_agents_are_asked_for_full_paths() {
    let m = crate::launch::with_guidance("find my passport".into(), std::path::Path::new("/Users/me"));
    assert!(m.starts_with("find my passport"));
    assert!(m.contains("You're in /Users/me") && m.contains("full absolute path"));
}

/// The note names the computer the agent is on, never "the Mac" elsewhere, and keeps the prefix
/// the apps hide in the conversation.
#[test]
fn launch_guidance_fits_each_platform() {
    use crate::launch::guidance_for;
    let mac = guidance_for("macos", "hi".into(), std::path::Path::new("/Users/me"));
    assert!(mac.contains("on macOS.") && mac.contains("/Users/name/") && mac.contains("mdfind"));
    let linux = guidance_for("linux", "hi".into(), std::path::Path::new("/home/me"));
    assert!(linux.contains("on Linux.") && linux.contains("/home/name/") && linux.contains("locate"));
    assert!(!linux.contains("Mac") && !linux.contains("mdfind"));
    let windows = guidance_for("windows", "hi".into(), std::path::Path::new(r"C:\Users\me"));
    assert!(windows.contains("on Windows.") && windows.contains(r"C:\Users\name\Documents") && windows.contains("Get-ChildItem"));
    assert!(!windows.contains("Mac"));
    // Administrator steps go through the system's own prompt, for the person to allow.
    assert!(windows.contains("-Verb RunAs") && mac.contains("with administrator privileges") && linux.contains("pkexec"));
    for note in [mac, linux, windows] {
        assert!(note.starts_with("hi\n\n(Started from October Lantern"));
    }
}

#[test]
fn muse_sessions_give_state_question_and_history() {
    use crate::readers::muse;
    let dir = std::env::temp_dir().join(format!("lantern-muse-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("session.jsonl");
    let ev = |seq: u64, kind: &str, event: serde_json::Value| {
        serde_json::json!({"stream": {"kind": "session", "id": "s1"}, "sequence": seq, "recorded_at": 1_791_834_142_000_000u64 + seq,
            "record_type": "event", "payload_type": "runtime.session", "payload": {"kind": kind, "event": event}})
        .to_string()
    };
    let mut log = vec![
        ev(1, "run", serde_json::json!({"kind": "started", "prompt": "check PR 215\nplease"})),
        ev(
            2,
            "run",
            serde_json::json!({"kind": "assistant_tool_calls_committed", "tool_calls": [{"name": "bash", "args": "{\"command\":\"gh pr view 215\",\"description\":\"View PR 215\"}"}]}),
        ),
        ev(
            3,
            "approval",
            serde_json::json!({"kind": "requested", "pending_action_id": "a1", "tool_name": "network", "raw_args": "https api.github.com:443"}),
        ),
        ev(4, "approval", serde_json::json!({"kind": "automated_review_started", "pending_action_id": "a1"})),
    ];
    let write = |log: &[String]| std::fs::write(&path, log.join("\n") + "\n").unwrap();
    write(&log);
    // A model is reviewing the request: still working.
    let s = muse::parse(&path, 0);
    assert_eq!((s.state, s.title.as_deref(), s.session_id.as_deref()), (Some(State::Working), Some("check PR 215"), Some("s1")));
    log.push(ev(
        5,
        "approval",
        serde_json::json!({"kind": "automated_review_completed", "pending_action_id": "a1", "status": "needs_user"}),
    ));
    write(&log);
    let s = muse::parse(&path, 0);
    assert_eq!(s.state, Some(State::NeedsInput));
    assert_eq!(s.question.as_deref(), Some("Allow network: https api.github.com:443?"));
    log.push(ev(6, "approval", serde_json::json!({"kind": "decision_applied", "pending_action_id": "a1", "decision": "approved"})));
    log.push(ev(7, "run", serde_json::json!({"kind": "assistant_message_committed", "text": "PR 215 adds chat mode."})));
    log.push(ev(8, "run", serde_json::json!({"kind": "terminal", "terminal": "completed"})));
    write(&log);
    let s = muse::parse(&path, 0);
    assert_eq!(
        (s.state, s.last_message.as_deref(), s.since),
        (Some(State::Waiting), Some("PR 215 adds chat mode."), Some(1_791_834_142_000))
    );
    let h = muse::history(&path).unwrap().messages;
    let roles: Vec<_> = h.iter().map(|m| (format!("{:?}", m.role), m.text.as_str())).collect();
    assert_eq!(
        roles,
        [("User".into(), "check PR 215\nplease"), ("Tool".into(), "bash · View PR 215"), ("Agent".into(), "PR 215 adds chat mode.")]
    );
    let root = std::path::Path::new("/h/.local/share/muse/sessions");
    assert!(muse::is_main_lock(root, &root.join("2026/10/12/s1/.session.lock")));
    assert!(!muse::is_main_lock(root, &root.join("2026/10/12/s1/subagent/x/.session.lock")));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Codex 0.16x lists `--no-daemon` among its options; older ones (and prose that mentions it)
/// don't count, so Windows only adds the flag to a Codex that takes it.
#[test]
fn codex_help_is_read_for_the_no_daemon_option() {
    use crate::launch::help_lists_no_daemon;
    let new = "Options:\n      --no-alt-screen\n          Disable alternate screen mode\n\n      --no-daemon\n          Run without the shared background server, even if it is already running\n\n  -h, --help\n";
    assert!(help_lists_no_daemon(new));
    assert!(help_lists_no_daemon(&new.replace('\n', "\r\n")), "Windows line endings");
    assert!(!help_lists_no_daemon("Options:\n      --no-alt-screen\n  -h, --help\n"));
    assert!(!help_lists_no_daemon("Error: rerun the same command with --no-daemon\n"));
    assert!(!help_lists_no_daemon(""));
}

/// When Codex's `--help` can't be read in time, its version decides: 0.160.0 is the first with the
/// daemon (and `--no-daemon`).
#[test]
fn codex_version_decides_the_no_daemon_option_when_help_cannot_be_read() {
    use crate::launch::{codex_version, version_has_no_daemon};
    assert_eq!(codex_version("codex-cli 0.160.0\n"), Some((0, 160, 0)));
    assert_eq!(codex_version("codex-cli 0.161.2\r\n"), Some((0, 161, 2)));
    assert_eq!(codex_version("codex v1.2.3-alpha.4"), Some((1, 2, 3)));
    assert_eq!(codex_version("codex-cli 0.160.0+build7"), Some((0, 160, 0)));
    assert_eq!(codex_version("codex-cli 0.160"), None);
    assert_eq!(codex_version("codex-cli 1.2.3.4"), None);
    assert_eq!(codex_version(""), None);
    assert!(version_has_no_daemon("codex-cli 0.160.0"));
    assert!(version_has_no_daemon("codex-cli 0.172.1"));
    assert!(version_has_no_daemon("codex-cli 1.0.0"));
    assert!(version_has_no_daemon("codex-cli 0.160.0-alpha.2"));
    assert!(!version_has_no_daemon("codex-cli 0.159.9"));
    assert!(!version_has_no_daemon("codex-cli 0.98.0"));
    assert!(!version_has_no_daemon("not a version"));
}

fn color_and_toppings() -> serde_json::Value {
    serde_json::json!({"questions": [
        {"question": "Which color?", "header": "Color", "multiSelect": false,
         "options": [{"label": "Red", "description": "The color red"}, {"label": "Green"}, {"label": "Blue"}]},
        {"question": "Which toppings?", "header": "Toppings", "multiSelect": true,
         "options": [{"label": "Cheese"}, {"label": "Olives"}, {"label": "Onion"}]}
    ]})
}

#[test]
fn claudes_own_questions_are_choices_not_permissions() {
    // AskUserQuestion comes through the permission hook; Allow (1) would quietly pick the first option.
    let v = serde_json::json!({"hook_event_name": "PermissionRequest", "session_id": "s", "tool_name": "AskUserQuestion",
        "tool_input": color_and_toppings()});
    let ev = hooks::claude_event(&v).unwrap();
    assert_eq!(ev.question_kind, Some(QuestionKind::Choice));
    assert_eq!(ev.question.as_deref(), Some("Which color? (+1 more)"));
    assert!(ev.prompt_id.is_some());
    let questions = ev.choices.unwrap().questions;
    assert_eq!((questions.len(), questions[1].multi_select, questions[0].options[0].label.as_str()), (2, true, "Red"));

    let plan = serde_json::json!({"hook_event_name": "PermissionRequest", "session_id": "s", "tool_name": "ExitPlanMode",
        "tool_input": {"plan": "1. Make hello.txt"}});
    let ev = hooks::claude_event(&plan).unwrap();
    assert_eq!((ev.question_kind, ev.question_detail.as_deref()), (Some(QuestionKind::Plan), Some("1. Make hello.txt")));

    // A permission offers "always" only when Claude's terminal shows it (it has suggestions).
    let bash = serde_json::json!({"hook_event_name": "PermissionRequest", "session_id": "s", "tool_name": "Bash",
        "tool_input": {"command": "npm install stripe"},
        "permission_suggestions": [{"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "npm install:*"}]}]});
    assert_eq!(hooks::claude_event(&bash).unwrap().choices.unwrap().always.as_deref(), Some("Always allow npm install:*"));
    let bare = serde_json::json!({"hook_event_name": "PermissionRequest", "session_id": "s", "tool_name": "Bash",
        "tool_input": {"command": "ls"}});
    assert_eq!(hooks::claude_event(&bare).unwrap().choices, None);
}

#[test]
fn an_open_question_in_the_transcript_needs_you_without_hooks() {
    let dir = temp_dir("claude-question");
    let path = dir.join("s.jsonl");
    let user = r#"{"type":"user","timestamp":"2026-09-23T16:51:00.000Z","message":{"role":"user","content":"pick"}}"#;
    let ask = serde_json::json!({"type": "assistant", "timestamp": "2026-09-23T16:51:05.000Z", "message": {"id": "m1",
        "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "toolu_9", "name": "AskUserQuestion", "input": color_and_toppings()}]}});
    fs::write(&path, format!("{user}\n{ask}\n")).unwrap();
    let s = transcripts::parse_claude(&path, 0);
    assert_eq!(
        (s.state, s.question_kind, s.prompt_id.as_deref()),
        (Some(State::NeedsInput), Some(QuestionKind::Choice), Some("t-toolu_9"))
    );
    assert_eq!(s.choices.unwrap().questions.len(), 2);
    // Claude's status file says busy while it waits: the question stays.
    let mut status = transcripts::parse_claude(&path, 0);
    let busy = crate::apps::ClaudeLive { pid: 1, session_id: None, entrypoint: None, status: Some("busy".into()), status_updated_at: None };
    scanner::apply_live(&mut status, StateSource::Transcript, &busy);
    assert_eq!(status.state, Some(State::NeedsInput));
    // Answered: back to work.
    let answer = r#"{"type":"user","timestamp":"2026-09-23T16:51:09.000Z","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_9","content":"Red"}]}}"#;
    fs::write(&path, format!("{user}\n{ask}\n{answer}\n")).unwrap();
    assert_eq!(transcripts::parse_claude(&path, 0).state, Some(State::Working));
}

#[test]
fn answers_become_the_terminals_keys() {
    use crate::deliver::Key::{self, Char, Escape, Tab};
    use crate::serve::{Answer, answer_keys};
    let mut a = agent_for(1, 1, Some("ttys004"));
    let keys = |a: &Agent, answer: Answer| answer_keys(a, &answer).ok();
    let picks = |p: &[&[usize]]| Answer::Picks { picks: p.iter().map(|q| q.to_vec()).collect() };

    a.question_kind = Some(QuestionKind::Permission);
    assert_eq!(keys(&a, Answer::Yes), Some(vec![Char('1')]));
    assert_eq!(keys(&a, Answer::No), Some(vec![Escape]));
    assert_eq!(keys(&a, Answer::Always), None, "only offered when the terminal shows it");
    a.choices = Some(crate::model::Choices { questions: Vec::new(), always: Some("Always allow this folder".into()) });
    assert_eq!(keys(&a, Answer::Always), Some(vec![Char('2')]));

    a.question_kind = Some(QuestionKind::Plan);
    a.choices = None;
    assert_eq!(keys(&a, Answer::Yes), Some(vec![Char('1')]));
    assert_eq!(keys(&a, Answer::No), Some(vec![Escape]));

    // As tested against Claude Code 2.1.310: one single-choice question is answered by its number;
    // otherwise numbers (Tab after a pick-many question), then 1 submits.
    a.question_kind = Some(QuestionKind::Choice);
    let questions = hooks::choice_questions(&color_and_toppings()).unwrap();
    a.choices = Some(crate::model::Choices { questions: questions[..1].to_vec(), always: None });
    assert_eq!(keys(&a, picks(&[&[1]])), Some(vec![Char('2')]));
    assert_eq!(keys(&a, picks(&[&[0, 1]])), None, "one pick for a single-choice question");
    assert_eq!(keys(&a, picks(&[&[3]])), None);
    assert_eq!(keys(&a, Answer::Yes), None);
    a.choices = Some(crate::model::Choices { questions: questions.clone(), always: None });
    let both: Vec<Key> = vec![Char('3'), Char('1'), Char('3'), Tab, Char('1')];
    assert_eq!(keys(&a, picks(&[&[2], &[2, 0, 2]])), Some(both));
    assert_eq!(keys(&a, picks(&[&[2]])), None, "every question needs an answer");
    a.choices = Some(crate::model::Choices { questions: questions[1..].to_vec(), always: None });
    assert_eq!(keys(&a, picks(&[&[1]])), Some(vec![Char('2'), Tab, Char('1')]));

    // As tested against Claude Code 2.1.317: a question showing a draft takes the number as a
    // move, so Enter picks; a plain question after it still picks by number, and 1 submits.
    let mut drafted = questions[..1].to_vec();
    for option in &mut drafted[0].options {
        option.preview = Some("0–3s  hook".into());
    }
    a.choices = Some(crate::model::Choices { questions: [drafted.clone(), drafted].concat(), always: None });
    assert_eq!(keys(&a, picks(&[&[1], &[0]])), Some(vec![Char('2'), Key::Enter, Char('1'), Key::Enter, Char('1')]));

    // Not a question Lantern answers: nothing is pressed.
    a.question_kind = Some(QuestionKind::Other);
    assert_eq!(keys(&a, Answer::No), None);
    // A question needs its prompt id, like a permission.
    a.question_kind = Some(QuestionKind::Choice);
    a.prompt_id = Some("t-1".into());
    assert!(crate::serve::keys_for(&a, vec![Char('1')], None).is_err());
    assert!(crate::serve::keys_for(&a, vec![Char('1')], Some("t-1".into())).is_ok());
}

/// By hand, against a running Bus: `LANTERN_BUS_E2E_TO=<agent's Bus id>
/// LANTERN_ENGINE_BIN=target/debug/lantern-engine cargo test -- --ignored
/// a_message_reaches_an_agent_through_a_real_bus` (with the Bus's environment).
#[test]
#[ignore]
fn a_message_reaches_an_agent_through_a_real_bus() {
    let to = std::env::var("LANTERN_BUS_E2E_TO").expect("LANTERN_BUS_E2E_TO");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let text = "Create a file called from-lantern.txt containing the word hello.";
    assert!(matches!(crate::bus::send_as_you(&to, text, "e2e-1", deadline), crate::bus::Posted::Accepted));
    // The same send again is the same message: the Bus keeps one.
    assert!(matches!(crate::bus::send_as_you(&to, text, "e2e-1", deadline), crate::bus::Posted::Accepted));
}

#[test]
fn a_send_that_waited_too_long_posts_nothing() {
    let past = std::time::Instant::now();
    assert!(matches!(crate::bus::send_as_you("lantern-x", "hi", "k", past), crate::bus::Posted::Expired));
}

#[test]
fn an_agents_bus_id_comes_from_its_bus_connection() {
    let at = |pid: u32, ppid: u32, cmd: &[&str]| Proc { pid, ppid: Some(ppid), ..proc(cmd) };
    let bus = "/Users/me/Library/Application Support/October Lantern/bin/october-bus-20b7456";
    let table = crate::procs::ProcTable {
        procs: [
            at(10, 1, &["claude"]),
            at(11, 10, &[bus, "mcp", "stdio", "--scope", "lantern", "--agent", "lantern-claude-1a2b3c4d", "--name", "Claude Code · x"]),
            // Codex's node wrapper: the Bus connection is under its native binary.
            at(20, 1, &["node", "/usr/local/bin/codex"]),
            at(21, 20, &["codex"]),
            at(22, 21, &[bus, "mcp", "stdio", "--agent", "lantern-codex-99aa00bb"]),
            // The October harness runs under `october-bus agent run`.
            at(30, 1, &[bus, "agent", "run", "--scope", "lantern", "--id", "lantern-october-0011aa22", "--", "october"]),
            at(31, 30, &["october"]),
            // Someone else's MCP server with an --agent flag isn't the Bus.
            at(40, 1, &["claude"]),
            at(41, 40, &["other-mcp", "--agent", "lantern-not-ours"]),
        ]
        .into_iter()
        .map(|p| (p.pid, p))
        .collect(),
    };
    assert_eq!(table.bus_id(10).as_deref(), Some("lantern-claude-1a2b3c4d"));
    assert_eq!(table.bus_id(20).as_deref(), Some("lantern-codex-99aa00bb"));
    assert_eq!(table.bus_id(31).as_deref(), Some("lantern-october-0011aa22"));
    assert_eq!(table.bus_id(40), None);
}

#[test]
fn a_question_keeps_the_drafts_its_options_preview() {
    let input = serde_json::json!({"questions": [{"question": "OK to build?", "options": [
        {"label": "Looks good", "preview": "0–1.5s  HOOK\n1.5–4s  chaos\n"},
        {"label": "Change something"},
    ]}]});
    let questions = hooks::choice_questions(&input).unwrap();
    assert_eq!(questions[0].options[0].preview.as_deref(), Some("0–1.5s  HOOK\n1.5–4s  chaos"));
    assert_eq!(questions[0].options[1].preview, None);
    let sent = serde_json::to_value(&questions[0].options).unwrap();
    assert_eq!(sent[1], serde_json::json!({"label": "Change something"}));
}

#[test]
fn october_runs_on_pro_for_a_paid_lantern_and_lite_otherwise() {
    crate::harness::set_pro(false);
    assert_eq!(crate::harness::default_model(), "october/claude/lite");
    crate::harness::set_pro(true);
    assert_eq!(crate::harness::default_model(), "october/claude/pro");
    crate::harness::set_pro(false);
    assert!(crate::models::valid(crate::harness::PRO_MODEL) && crate::models::valid(crate::harness::LITE_MODEL));
    let plan: serde_json::Value = serde_json::from_str(r#"{"type":"october.plan","pro":true}"#).unwrap();
    assert_eq!(plan["pro"], true);
}

/// History entries keep the same id on every read: identical-looking steps stay distinct,
/// appending doesn't renumber earlier ones, and a window cut from the end of the file names its
/// lines as a whole read does.
#[test]
fn history_ids_name_entries_for_good() {
    let dir = temp_dir("history-ids");
    let path = dir.join("s.jsonl");
    let step = r#"{"type":"assistant","timestamp":"2026-09-23T16:51:05.000Z","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#;
    let answer = r#"{"type":"assistant","timestamp":"2026-09-23T16:51:05.000Z","message":{"content":[{"type":"text","text":"Done."},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]}}"#;
    fs::write(&path, format!("{step}\n{step}\n{answer}\n")).unwrap();
    let first = history::claude(&path).unwrap().messages;
    let ids: Vec<String> = first.iter().map(|m| m.id.clone().unwrap()).collect();
    assert_eq!(first.len(), 4);
    assert_eq!(first[0].text, first[1].text);
    let unique: std::collections::HashSet<&String> = ids.iter().collect();
    assert_eq!(unique.len(), 4, "identical steps are still distinct entries: {ids:?}");

    fs::write(&path, format!("{step}\n{step}\n{answer}\n{step}\n")).unwrap();
    let more = history::claude(&path).unwrap().messages;
    assert_eq!(more[..4].iter().map(|m| m.id.clone().unwrap()).collect::<Vec<_>>(), ids, "appending keeps earlier ids");

    let (whole, from_start) = transcripts::tail_lines(&path, u64::MAX).unwrap();
    assert!(from_start);
    let len = fs::metadata(&path).unwrap().len();
    let (tail, cut) = transcripts::tail_lines(&path, len - 10).unwrap();
    assert!(!cut, "a read cut from the end doesn't start at the beginning");
    assert_eq!(tail.len(), whole.len() - 1, "the cut first line is dropped");
    assert_eq!(tail.iter().map(|(o, _)| *o).collect::<Vec<_>>(), whole[1..].iter().map(|(o, _)| *o).collect::<Vec<_>>());
}

/// The source names the session read, the same each time and different for another one.
#[test]
fn history_sources_are_stable_names() {
    assert_eq!(history::source_id("/a/s.jsonl"), history::source_id("/a/s.jsonl"));
    assert_ne!(history::source_id("/a/s.jsonl"), history::source_id("/a/t.jsonl"));
    assert_eq!(history::source_id("").len(), 16);
}

/// A Gemini record written again is the same entry updated: its id doesn't change.
#[test]
fn gemini_history_keeps_a_records_id_when_it_is_rewritten() {
    use crate::readers::gemini;
    let dir = temp_dir("gemini-ids");
    let path = dir.join("session.jsonl");
    let header = r#"{"sessionId":"g1","startTime":"2026-01-01T00:00:00Z","kind":"main"}"#;
    let pending = r#"{"id":"g1","type":"gemini","content":"","toolCalls":[{"name":"run_shell_command","args":{}}]}"#;
    let filled = r#"{"id":"g1","type":"gemini","content":"","toolCalls":[{"name":"run_shell_command","args":{"command":"pwd"}}]}"#;
    fs::write(&path, format!("{header}\n{pending}\n")).unwrap();
    let before = gemini::history(&path).unwrap().messages;
    fs::write(&path, format!("{header}\n{pending}\n{filled}\n")).unwrap();
    let after = gemini::history(&path).unwrap().messages;
    assert_eq!(after.len(), 1);
    assert_eq!(before[0].id, after[0].id);
    assert_ne!(before[0].text, after[0].text);
}

/// OpenCode's coverage comes from the session's own message count: a long session whose newest
/// message has no parts yet isn't whole. A database that can't be read is no read, not an empty
/// conversation; a short session is whole, and its entries carry their message's time.
#[test]
fn opencode_history_coverage_and_failure() {
    use crate::readers::opencode;
    let dir = temp_dir("opencode-coverage");
    let db = dir.join("opencode.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE session(id TEXT, title TEXT, directory TEXT, parent_id TEXT, time_created INTEGER);
         CREATE TABLE message(id TEXT, session_id TEXT, time_updated INTEGER, data TEXT);
         CREATE TABLE part(id TEXT, message_id TEXT, data TEXT);",
    )
    .unwrap();
    let dir_s = cwd.to_string_lossy().into_owned();
    c.execute("INSERT INTO session VALUES('ses_1','t',?1,NULL,1000)", [&dir_s]).unwrap();
    let message = |n: usize, parts: bool| {
        let id = format!("msg_{n:04}");
        let role = if n.is_multiple_of(2) { "user" } else { "assistant" };
        let data = format!("{{\"role\":\"{role}\",\"time\":{{\"created\":{}}}}}", 1_790_000_000_000u64 + n as u64);
        c.execute("INSERT INTO message VALUES(?1,'ses_1',?2,?3)", rusqlite::params![id, 1_790_000_000_000i64 + n as i64, data]).unwrap();
        if parts {
            let part = format!("{{\"type\":\"text\",\"text\":\"m{n}\"}}");
            c.execute("INSERT INTO part VALUES(?1,?2,?3)", rusqlite::params![format!("prt_{n:04}"), id, part]).unwrap();
        }
    };
    for n in 0..10 {
        message(n, true);
    }
    let short = opencode::history_in(&db, &cwd, 0).unwrap();
    assert!(short.complete, "ten messages: the whole session");
    assert_eq!(short.messages.len(), 10);
    assert_eq!(short.messages[0].id.as_deref(), Some("prt_0000"));
    assert!(short.messages[0].at.is_some(), "entries carry their message's time");

    for n in 10..100 {
        message(n, n != 99);
    }
    let long = opencode::history_in(&db, &cwd, 0).unwrap();
    assert!(!long.complete, "100 messages, the newest without parts yet: not the whole session");

    drop(c);
    fs::write(&db, b"not a database").unwrap();
    assert!(opencode::history_in(&db, &cwd, 0).is_none(), "an unreadable database is a failed read");
}

/// OpenCode writing while Lantern reads, at the 80-message edge: the coverage and the messages
/// come from the same moment, so a session growing past 80 is never read as a whole one (which
/// Ask would take as a rewind and drop what it kept).
#[test]
fn opencode_history_coverage_holds_while_opencode_writes() {
    use crate::readers::opencode;
    let dir = temp_dir("opencode-interleave");
    let db = dir.join("opencode.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE session(id TEXT, title TEXT, directory TEXT, parent_id TEXT, time_created INTEGER);
         CREATE TABLE message(id TEXT, session_id TEXT, time_updated INTEGER, data TEXT);
         CREATE TABLE part(id TEXT, message_id TEXT, data TEXT);",
    )
    .unwrap();
    c.execute("INSERT INTO session VALUES('ses_1','t',?1,NULL,1000)", [cwd.to_string_lossy().into_owned()]).unwrap();
    let message = |n: usize, parts: bool| {
        let id = format!("msg_{n:04}");
        let role = if n.is_multiple_of(2) { "user" } else { "assistant" };
        let data = format!("{{\"role\":\"{role}\",\"time\":{{\"created\":{}}}}}", 1_790_000_000_000u64 + n as u64);
        c.execute("INSERT INTO message VALUES(?1,'ses_1',?2,?3)", rusqlite::params![id, 1_790_000_000_000i64 + n as i64, data]).unwrap();
        if parts {
            let part = format!("{{\"type\":\"text\",\"text\":\"m{n}\"}}");
            c.execute("INSERT INTO part VALUES(?1,?2,?3)", rusqlite::params![format!("prt_{n:04}"), id, part]).unwrap();
        }
    };
    for n in 0..80 {
        message(n, true);
    }
    let whole = opencode::history_with(&db, &cwd, 0, || {}).unwrap();
    assert!(whole.complete, "80 messages: the whole session");
    assert_eq!(whole.messages.first().map(|m| m.text.as_str()), Some("m0"));

    // The 81st arrives after the session is chosen, before its messages are read.
    let grown = opencode::history_with(&db, &cwd, 0, || message(80, true)).unwrap();
    assert!(!grown.complete, "81 messages read as 80 of them: not the whole session");
    assert_eq!(grown.messages.first().map(|m| m.text.as_str()), Some("m1"), "the window moved on");
    assert_eq!(grown.messages.last().map(|m| m.text.as_str()), Some("m80"));

    // The 82nd, started but without its first part yet.
    let partial = opencode::history_with(&db, &cwd, 0, || message(81, false)).unwrap();
    assert!(!partial.complete);
    assert_eq!(partial.messages.last().map(|m| m.text.as_str()), Some("m80"));
}

/// Goose status and history from a current database: the session is matched by its own
/// `working_dir`, archived, scheduled and child sessions are excluded even when newer, an
/// assistant reply is your turn, and anything after it is working again.
#[test]
fn goose_status_and_history_from_a_current_database() {
    use crate::readers::goose;
    let dir = temp_dir("goose-current");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES(18);
         CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, description TEXT, working_dir TEXT,
           created_at TIMESTAMP, session_type TEXT DEFAULT 'user', archived_at TIMESTAMP, parent_session_id TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
           role TEXT, content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);",
    )
    .unwrap();
    let dir_s = cwd.to_string_lossy().into_owned();
    let session = |id: &str, dir: &str, kind: &str, archived: Option<&str>, parent: Option<&str>| {
        c.execute(
            "INSERT INTO sessions(id, name, description, working_dir, created_at, session_type, archived_at, parent_session_id) \
             VALUES(?1, 'main', '', ?2, '2026-11-01 00:00:00', ?3, ?4, ?5)",
            rusqlite::params![id, dir, kind, archived, parent],
        )
        .unwrap();
    };
    // Each decoy is newer than the real session, and each is excluded for its own reason.
    session("20261101_1", &dir_s, "user", None, None);
    session("20261101_2", &dir_s, "user", Some("2026-11-02 00:00:00"), None);
    session("20261101_3", &dir_s, "scheduled", None, None);
    session("20261101_4", &dir_s, "user", None, Some("20261101_1"));
    session("20261101_5", "/elsewhere", "user", None, None);
    let message = |session: &str, mid: &str, role: &str, content: &str, at: i64, meta: &str| {
        c.execute(
            "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) VALUES(?1,?2,?3,?4,?5,?6)",
            rusqlite::params![mid, session, role, content, at, meta],
        )
        .unwrap();
    };
    let t = 1_791_000_000i64;
    message("20261101_1", "msg_a_1", "user", r#"[{"type":"text","text":"list the files"}]"#, t, "{}");
    message(
        "20261101_1",
        "msg_a_2",
        "assistant",
        r#"[{"type":"toolRequest","id":"r1","toolCall":{"status":"success","value":{"name":"shell","arguments":{"command":"ls"}}}}]"#,
        t + 1,
        "{}",
    );
    message("20261101_1", "msg_a_3", "assistant", r#"[{"type":"thinking","thinking":"hmm"}]"#, t + 2, "{}");
    message("20261101_1", "msg_a_4", "assistant", r#"[{"type":"text","text":"three files"}]"#, t + 3, "{}");
    message("20261101_2", "msg_x_1", "user", r#"[{"type":"text","text":"archived"}]"#, t + 100, "{}");
    message("20261101_3", "msg_y_1", "user", r#"[{"type":"text","text":"scheduled"}]"#, t + 100, "{}");
    message("20261101_4", "msg_z_1", "user", r#"[{"type":"text","text":"child"}]"#, t + 100, "{}");
    message("20261101_5", "msg_w_1", "user", r#"[{"type":"text","text":"elsewhere"}]"#, t + 100, "{}");

    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("20261101_1"));
    assert_eq!(status.title.as_deref(), Some("main"));
    assert_eq!(status.state, Some(State::Waiting));
    assert_eq!(status.last_message.as_deref(), Some("three files"));

    let chat = goose::history_in(&db, &cwd, 0).unwrap();
    assert!(chat.complete, "four messages: the whole session");
    assert_eq!(chat.messages.len(), 3, "thinking is not conversation");
    assert!(matches!(chat.messages[0].role, history::Role::User));
    assert_eq!(chat.messages[0].text, "list the files");
    assert_eq!(chat.messages[0].id.as_deref(), Some("msg_a_1.0"));
    assert!(chat.messages[0].at.is_some(), "entries carry their message's time");
    assert!(matches!(chat.messages[1].role, history::Role::Tool));
    assert!(chat.messages[1].text.contains("shell"), "{}", chat.messages[1].text);
    assert_eq!(chat.messages[2].text, "three files");

    // A new prompt is working again; a tool call mid-turn is working too.
    message("20261101_1", "msg_a_5", "user", r#"[{"type":"text","text":"and again"}]"#, t + 4, "{}");
    assert_eq!(goose::status_in(&db, &cwd, 0).unwrap().state, Some(State::Working));
    // Built as JSON, so a stray brace can't silently void the tool call again.
    let tool_reply = serde_json::json!([
        {"type": "text", "text": "on it"},
        {"type": "toolRequest", "id": "r2", "toolCall": {"status": "success", "value": {"name": "shell", "arguments": {}}}},
    ])
    .to_string();
    message("20261101_1", "msg_a_6", "assistant", &tool_reply, t + 5, "{}");
    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.state, Some(State::Working), "a tool call means mid-turn, even with text");
    assert_eq!(status.last_message, None);
    // The tool call is parsed, not dropped as malformed JSON: it shows in the chat.
    let chat = goose::history_in(&db, &cwd, 0).unwrap();
    assert!(
        chat.messages
            .iter()
            .any(|m| m.id.as_deref() == Some("msg_a_6.1") && matches!(m.role, history::Role::Tool) && m.text.contains("shell")),
        "the tool call is parsed and appears in history: {:?}",
        chat.messages.iter().map(|m| &m.id).collect::<Vec<_>>()
    );

    // A message goose itself hides stays out of the chat.
    message("20261101_1", "msg_a_7", "user", r#"[{"type":"text","text":"hidden context"}]"#, t + 6, r#"{"userVisible":false}"#);
    let chat = goose::history_in(&db, &cwd, 0).unwrap();
    assert!(!chat.messages.iter().any(|m| m.text.contains("hidden context")), "userVisible:false is not conversation");
}

/// An old Goose database: no `schema_version`, none of the newer columns, millisecond clocks.
/// The title falls back to the first user text, and ids fall back to the row.
#[test]
fn goose_reads_an_old_database_without_the_new_columns() {
    use crate::readers::goose;
    let dir = temp_dir("goose-old");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, description TEXT, working_dir TEXT, created_at TIMESTAMP);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, role TEXT,
           content_json TEXT, created_timestamp INTEGER);",
    )
    .unwrap();
    c.execute("INSERT INTO sessions VALUES('20260101_1','',?1,'2026-01-01 00:00:00')", [cwd.to_string_lossy().into_owned()]).unwrap();
    c.execute(
        "INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES('20260101_1','user',?1,1767225600000)",
        [r#"[{"type":"text","text":"first line\nsecond line"}]"#],
    )
    .unwrap();
    c.execute(
        "INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES('20260101_1','assistant',?1,1767225660000)",
        [r#"[{"type":"text","text":"old reply"}]"#],
    )
    .unwrap();

    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("20260101_1"));
    assert_eq!(status.title.as_deref(), Some("first line"), "no name column: the first prompt names it");
    assert_eq!(status.state, Some(State::Waiting));
    assert_eq!(status.since, Some(1_767_225_660_000), "millisecond clocks are normalized, not divided twice");
    assert_eq!(status.last_message.as_deref(), Some("old reply"));

    let chat = goose::history_in(&db, &cwd, 0).unwrap();
    assert!(chat.complete);
    assert_eq!(chat.messages.len(), 2);
    assert_eq!(chat.messages[0].id.as_deref(), Some("1.0"), "no message_id column: the row is the id");
}

/// A database from a newer Goose is read as long as the tables and columns the reader needs are
/// there; an unreadable one, or one without them, is a failed read.
#[test]
fn goose_reads_newer_versions_and_fails_on_unreadable_databases() {
    use crate::readers::goose;
    let dir = temp_dir("goose-unknown");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();

    let db = dir.join("sessions.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES(99);
         CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
           role TEXT, content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);",
    )
    .unwrap();
    c.execute("INSERT INTO sessions VALUES('20261101_1','new',?1,'2026-11-01 00:00:00','user')", [cwd.to_string_lossy().into_owned()])
        .unwrap();
    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("20261101_1"), "schema 99 with the columns the reader needs is read");
    assert_eq!(status.state, Some(State::Idle), "no messages yet");
    assert!(goose::history_in(&db, &cwd, 0).is_some());
    drop(c);

    fs::write(&db, b"not a database").unwrap();
    assert!(goose::status_in(&db, &cwd, 0).is_none(), "an unreadable database is a failed read");
    assert!(goose::history_in(&db, &cwd, 0).is_none());

    let db = dir.join("other.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch("CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT);").unwrap();
    drop(c);
    assert!(goose::status_in(&db, &cwd, 0).is_none(), "no messages table: not a sessions database");
    assert!(goose::history_in(&db, &cwd, 0).is_none());
}

/// A session with messages only from before the process started isn't its conversation; one with
/// no messages yet is idle.
#[test]
fn goose_matches_only_sessions_active_since_the_process_started() {
    use crate::readers::goose;
    let dir = temp_dir("goose-stale");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, role TEXT,
           content_json TEXT, created_timestamp INTEGER);",
    )
    .unwrap();
    c.execute("INSERT INTO sessions VALUES('old','',?1,'2026-01-01 00:00:00','user')", [cwd.to_string_lossy().into_owned()]).unwrap();
    c.execute(
        "INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES('old','assistant',?1,1767225600)",
        [r#"[{"type":"text","text":"yesterday"}]"#],
    )
    .unwrap();
    // A clean lookup with no session for this process is Idle, not a failed read.
    let status = goose::status_in(&db, &cwd, 1_800_000_000).unwrap();
    assert_eq!(status.session_id, None, "nothing since the process started: no session");
    assert_eq!(status.state, Some(State::Idle));
    assert!(goose::history_in(&db, &cwd, 1_800_000_000).unwrap().messages.is_empty());

    c.execute("INSERT INTO sessions VALUES('new','',?1,'2026-11-12 00:00:01','user')", [cwd.to_string_lossy().into_owned()]).unwrap();
    let status = goose::status_in(&db, &cwd, 1_794_441_600).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("new"));
    assert_eq!(status.state, Some(State::Idle), "created but nothing written yet");
}

/// A resumed session writes nothing before its first prompt: another session in the folder that
/// was active just before the process started isn't this process's (no title, reply or Waiting
/// borrowed from it), and the resumed one counts once it writes.
#[test]
fn goose_does_not_borrow_a_session_active_just_before_the_process_started() {
    use crate::readers::goose;
    let dir = temp_dir("goose-resume");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, role TEXT,
           content_json TEXT, created_timestamp INTEGER);",
    )
    .unwrap();
    let dir_s = cwd.to_string_lossy().into_owned();
    let started = 1_794_441_600i64;
    // A, which this process resumed, was last used days ago; B finished 30 seconds before it started.
    c.execute("INSERT INTO sessions VALUES('a','resumed',?1,'2026-11-01 00:00:00','user')", [&dir_s]).unwrap();
    c.execute("INSERT INTO sessions VALUES('b','other',?1,'2026-11-11 00:00:00','user')", [&dir_s]).unwrap();
    let message = |session: &str, role: &str, text: &str, at: i64| {
        c.execute(
            "INSERT INTO messages(session_id, role, content_json, created_timestamp) VALUES(?1,?2,?3,?4)",
            rusqlite::params![session, role, serde_json::json!([{"type": "text", "text": text}]).to_string(), at],
        )
        .unwrap();
    };
    message("a", "assistant", "a's old reply", started - 3 * 86_400);
    message("b", "assistant", "b's reply", started - 30);

    let status = goose::status_in(&db, &cwd, started as u64).unwrap();
    assert_eq!(status.session_id, None, "B was active before this process started: not its session");
    assert_eq!(status.title, None);
    assert_eq!(status.last_message, None);
    assert_eq!(status.state, Some(State::Idle));
    assert!(goose::history_in(&db, &cwd, started as u64).unwrap().messages.is_empty());

    // Once the resumed session writes, it's this process's.
    message("a", "user", "carry on", started + 5);
    let status = goose::status_in(&db, &cwd, started as u64).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("a"));
    assert_eq!(status.state, Some(State::Working));
    let chat = goose::history_in(&db, &cwd, started as u64).unwrap();
    assert_eq!(chat.messages.last().map(|m| m.text.as_str()), Some("carry on"));
}

/// A failed turn is your turn, with the error as its last message: a provider error, the
/// turn-limit error, and exhausted credits. Ordinary notifications stay as they are.
#[test]
fn goose_failed_turns_are_waiting_with_the_error() {
    use crate::readers::goose;
    let dir = temp_dir("goose-errors");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES(18);
         CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
           role TEXT, content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);",
    )
    .unwrap();
    c.execute("INSERT INTO sessions VALUES('s1','main',?1,'2026-11-01 00:00:00','user')", [cwd.to_string_lossy().into_owned()]).unwrap();
    let message = |mid: &str, role: &str, content: &str, at: i64| {
        c.execute(
            "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
             VALUES(?1,'s1',?2,?3,?4,'{}')",
            rusqlite::params![mid, role, content, at],
        )
        .unwrap();
    };
    let t = 1_791_000_000i64;
    message("e1", "user", r#"[{"type":"text","text":"go"}]"#, t);

    // A provider failure ends the turn.
    message("e2", "assistant", r#"[{"type":"error","message":"Provider error: connection reset"}]"#, t + 1);
    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.state, Some(State::Waiting));
    assert_eq!(status.last_message.as_deref(), Some("Provider error: connection reset"));

    // So does the turn limit.
    message("e3", "user", r#"[{"type":"text","text":"again"}]"#, t + 2);
    message("e4", "assistant", r#"[{"type":"error","message":"Maximum turns reached"}]"#, t + 3);
    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.state, Some(State::Waiting));
    assert_eq!(status.last_message.as_deref(), Some("Maximum turns reached"));

    // And exhausted credits, which goose saves as a system notification.
    message("e5", "user", r#"[{"type":"text","text":"once more"}]"#, t + 4);
    message(
        "e6",
        "assistant",
        r#"[{"type":"systemNotification","notificationType":"creditsExhausted","msg":"Out of credits for today"}]"#,
        t + 5,
    );
    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.state, Some(State::Waiting));
    assert_eq!(status.last_message.as_deref(), Some("Out of credits for today"));

    // The errors are conversation: they show in the chat.
    let chat = goose::history_in(&db, &cwd, 0).unwrap();
    let agent_texts: Vec<&str> = chat.messages.iter().filter(|m| matches!(m.role, history::Role::Agent)).map(|m| m.text.as_str()).collect();
    assert!(agent_texts.contains(&"Provider error: connection reset"), "{agent_texts:?}");
    assert!(agent_texts.contains(&"Maximum turns reached"), "{agent_texts:?}");
    assert!(agent_texts.contains(&"Out of credits for today"), "{agent_texts:?}");

    // An ordinary notification is not a finished turn: on its own it leaves the card Working,
    // as before, and never becomes the last message.
    message("e7", "assistant", r#"[{"type":"systemNotification","notificationType":"inlineMessage","msg":"compacting"}]"#, t + 6);
    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.state, Some(State::Working));
    assert_eq!(status.last_message, None);
}

/// Ten older millisecond-dated sessions must not crowd out a current seconds-dated one: the
/// clock is normalized before the pick, in both status and history.
#[test]
fn goose_picks_the_active_session_across_mixed_clocks() {
    use crate::readers::goose;
    let dir = temp_dir("goose-clocks");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES(18);
         CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
           role TEXT, content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);",
    )
    .unwrap();
    let dir_s = cwd.to_string_lossy().into_owned();
    // Ten older sessions dated in milliseconds: raw, each dwarfs any seconds clock.
    for i in 0..10 {
        c.execute(
            "INSERT INTO sessions(id, name, working_dir, created_at, session_type) VALUES(?1,'old',?2,'2026-01-01 00:00:00','user')",
            rusqlite::params![format!("old_{i}"), dir_s],
        )
        .unwrap();
        c.execute(
            "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
             VALUES(?1,?2,'assistant',?3,1767225600000,'{}')",
            rusqlite::params![format!("old_{i}_m"), format!("old_{i}"), r#"[{"type":"text","text":"old"}]"#],
        )
        .unwrap();
    }
    // One current session dated in seconds.
    c.execute("INSERT INTO sessions VALUES('now','current',?1,'2026-11-12 00:00:00','user')", [&dir_s]).unwrap();
    c.execute(
        "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
         VALUES('now_u','now','user',?1,1795000000,'{}')",
        [r#"[{"type":"text","text":"current prompt"}]"#],
    )
    .unwrap();
    c.execute(
        "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
         VALUES('now_a','now','assistant',?1,1795000001,'{}')",
        [r#"[{"type":"text","text":"current reply"}]"#],
    )
    .unwrap();

    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("now"));
    assert_eq!(status.state, Some(State::Waiting));
    assert_eq!(status.last_message.as_deref(), Some("current reply"));

    let chat = goose::history_in(&db, &cwd, 0).unwrap();
    assert_eq!(chat.messages.len(), 2);
    assert_eq!(chat.messages[0].text, "current prompt");
    assert_eq!(chat.messages[1].text, "current reply");
}

/// `CLI Session` is goose's placeholder name: the card shows the first prompt you can see
/// instead, never a hidden message.
#[test]
fn goose_titles_an_unnamed_session_from_its_first_visible_prompt() {
    use crate::readers::goose;
    let dir = temp_dir("goose-title");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES(18);
         CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
           role TEXT, content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);",
    )
    .unwrap();
    c.execute("INSERT INTO sessions VALUES('s1','CLI Session',?1,'2026-11-01 00:00:00','user')", [cwd.to_string_lossy().into_owned()])
        .unwrap();
    let message = |mid: &str, role: &str, content: &str, at: i64, meta: &str| {
        c.execute(
            "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
             VALUES(?1,'s1',?2,?3,?4,?5)",
            rusqlite::params![mid, role, content, at, meta],
        )
        .unwrap();
    };
    let t = 1_791_000_000i64;
    message("t1", "user", r#"[{"type":"text","text":"hidden context"}]"#, t, r#"{"userVisible":false}"#);
    message("t2", "user", r#"[{"type":"text","text":"visible prompt\nsecond line"}]"#, t + 1, "{}");
    message("t3", "assistant", r#"[{"type":"text","text":"reply"}]"#, t + 2, "{}");

    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.title.as_deref(), Some("visible prompt"));
}

/// On Windows goose stores the plain folder, never the canonicalized (`\\?\…`) form, so the
/// reader matches the folder as given. (Unix keeps canonicalizing both sides.)
#[test]
#[cfg(windows)]
fn goose_matches_the_plain_folder_on_windows() {
    use crate::readers::goose;
    let dir = temp_dir("goose-winpath");
    let db = dir.join("sessions.db");
    let cwd = dir.join("work");
    fs::create_dir_all(&cwd).unwrap();
    // Deliberately not canonicalized: this is the form goose writes.
    assert!(!cwd.to_string_lossy().starts_with(r"\\?\"), "the test needs a plain path to prove anything");
    let c = rusqlite::Connection::open(&db).unwrap();
    c.execute_batch(
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY);
         INSERT INTO schema_version VALUES(18);
         CREATE TABLE sessions(id TEXT PRIMARY KEY, name TEXT, working_dir TEXT, created_at TIMESTAMP, session_type TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY AUTOINCREMENT, message_id TEXT, session_id TEXT,
           role TEXT, content_json TEXT, created_timestamp INTEGER, metadata_json TEXT);",
    )
    .unwrap();
    c.execute("INSERT INTO sessions VALUES('s1','main',?1,'2026-11-01 00:00:00','user')", [cwd.to_string_lossy().into_owned()]).unwrap();
    c.execute(
        "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
         VALUES('w1','s1','user',?1,1791000000,'{}')",
        [r#"[{"type":"text","text":"hi"}]"#],
    )
    .unwrap();
    c.execute(
        "INSERT INTO messages(message_id, session_id, role, content_json, created_timestamp, metadata_json) \
         VALUES('w2','s1','assistant',?1,1791000001,'{}')",
        [r#"[{"type":"text","text":"hello"}]"#],
    )
    .unwrap();

    let status = goose::status_in(&db, &cwd, 0).unwrap();
    assert_eq!(status.session_id.as_deref(), Some("s1"));
    assert_eq!(status.state, Some(State::Waiting));
}

/// A session file that can't be read is a failed read, which isn't cached as an empty one.
#[test]
fn an_unreadable_session_file_is_a_failed_read() {
    let dir = temp_dir("unreadable");
    assert!(history::claude(&dir.join("missing.jsonl")).is_none());
    assert!(crate::readers::pi::history(&dir.join("missing.jsonl")).is_none());
    assert!(crate::readers::gemini::history(&dir.join("missing.jsonl")).is_none());
    assert!(crate::readers::grok::history(&dir.join("missing.jsonl")).is_none());
    assert!(crate::readers::aider::history(&dir.join("missing.md")).is_none());
}

#[test]
fn aider_session_states_history_and_discovery() {
    use crate::readers::aider;
    let dir = temp_dir("aider");
    let sub = dir.join("src");
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    let path = dir.join(".aider.chat.history.md");

    // Header + consecutive startup notices with no blank lines between them -> Idle (no fake reply).
    let header = "# aider chat started at 2026-12-25 00:30:00\n\n> Aider v0.86.1  \n> Main model: claude-sonnet-4  \n> Git repo: .git with 10 files  \n";
    fs::write(&path, header).unwrap();
    let s = aider::parse(&path, 100);
    assert_eq!(s.state, Some(State::Idle));
    assert_eq!(s.last_message, None);
    assert_eq!(s.session_id.as_deref(), Some("aider-2026-12-25-00-30-00"));

    // Local slash command with multiline notice (terminated by two trailing spaces) stays Idle.
    let git_only = format!("{header}\n#### /git status  \n> On branch main\nnothing to commit, working tree clean  \n");
    fs::write(&path, &git_only).unwrap();
    let s = aider::parse(&path, 150);
    assert_eq!(s.state, Some(State::Idle));
    assert_eq!(s.last_message, None);

    // User prompt -> Working + title.
    let working = format!("{header}\n#### fix the parser  \n#### second line  \n");
    fs::write(&path, &working).unwrap();
    let s = aider::parse(&path, 200);
    assert_eq!(s.state, Some(State::Working));
    assert_eq!(s.title.as_deref(), Some("fix the parser"));
    assert_eq!(s.last_message, None);

    // Assistant reply with fenced `#### ` heading after a blank line + cost notice -> Waiting + full reply kept.
    let waiting = format!(
        "{working}\nFixed the parser in `lib.rs`.\n```md\nintro\n\n#### heading inside fence\n\n> quoted\n```\n\n> Tokens: 1.2k sent, 120 received.\nmultiline cost footer  \n"
    );
    fs::write(&path, &waiting).unwrap();
    let s = aider::parse(&path, 300);
    assert_eq!(s.state, Some(State::Waiting));
    let expected_reply = "Fixed the parser in `lib.rs`.\n```md\nintro\n\n#### heading inside fence\n\n> quoted\n```";
    assert_eq!(s.last_message.as_deref(), Some(expected_reply));

    // (a) Empty Enter (`#### <blank>  `) after a reply keeps Waiting and that reply; no `<blank>` in title or chat.
    let blank_enter = format!("{waiting}\n#### <blank>  \n");
    fs::write(&path, &blank_enter).unwrap();
    let s = aider::parse(&path, 305);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some(expected_reply));
    assert_eq!(s.title.as_deref(), Some("fix the parser"));
    let chat = aider::history(&path).unwrap();
    assert!(chat.whole);
    assert!(!chat.messages.iter().any(|m| m.text.contains("<blank>")));

    // (b) `confirm_ask` group echo after a reply keeps Waiting and that reply.
    let confirm_echo = format!(
        "{waiting}\n> Add file to the chat? (Y)es/(N)o/(A)ll/(S)kip all/(D)on't ask again [Yes]: s  \n\n#### Add file to the chat? (Y)es/(N)o/(A)ll/(S)kip all/(D)on't ask again [Yes]: skip  \n"
    );
    fs::write(&path, &confirm_echo).unwrap();
    let s = aider::parse(&path, 310);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some(expected_reply));

    // (c) Multi-line edit failure notice with blank line inside adds no Aider message and keeps original reply.
    let edit_err = format!(
        "{waiting}\n> # 1 SEARCH/REPLACE block failed to match!\n\n## SearchReplaceNoExactMatch: This SEARCH block failed to match.\nDid you mean to match something else?  \n"
    );
    fs::write(&path, &edit_err).unwrap();
    let s = aider::parse(&path, 315);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some(expected_reply));
    let err_chat = aider::history(&path).unwrap();
    assert_eq!(err_chat.messages.len(), 2);

    // Automatic correction reply after a terminated `> Tokens:` notice is kept as the new last_message.
    let corrected = format!("{waiting}\nCorrected the edge case too.\n");
    fs::write(&path, &corrected).unwrap();
    let s = aider::parse(&path, 320);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Corrected the edge case too."));

    // A reply opening with a Markdown blockquote (no trailing two spaces) is preserved as the reply,
    // not swallowed as a multi-line notice.
    let quoted_reply = format!("{header}\n#### explain  \n\n> quoted line\n\nHere is the explanation.\n\n> Tokens: 1k  \n");
    fs::write(&path, &quoted_reply).unwrap();
    let s = aider::parse(&path, 325);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("> quoted line\n\nHere is the explanation."));

    // (d) Interrupted reply ending inside an open fence followed by a new prompt and closed-fence reply
    // yields two user messages and two replies, with the second reply as last_message.
    let interrupted =
        format!("{header}\n#### write foo  \n\nPartial:\n```rs\nfn foo() {{\n\n#### try again  \n\nDone:\n```rs\nfn foo() {{}}\n```\n");
    fs::write(&path, &interrupted).unwrap();
    let s = aider::parse(&path, 330);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Done:\n```rs\nfn foo() {}\n```"));
    let int_chat = aider::history(&path).unwrap();
    assert_eq!(int_chat.messages.len(), 4);
    assert_eq!(int_chat.messages[0].text, "write foo");
    assert_eq!(int_chat.messages[1].text, "Partial:\n```rs\nfn foo() {");
    assert_eq!(int_chat.messages[2].text, "try again");
    assert_eq!(int_chat.messages[3].text, "Done:\n```rs\nfn foo() {}\n```");

    // Local slash command with multiline notice does not overwrite last_message or stick on Working.
    let slash = format!("{waiting}\n#### /git status  \n> On branch main\nnothing to commit  \n");
    fs::write(&path, &slash).unwrap();
    let s = aider::parse(&path, 350);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some(expected_reply));

    // `/ask <prompt>` echoes `<prompt>` when Aider invokes the model -> Working.
    let ask = format!("{slash}\n#### /ask how does auth work?  \n\n#### how does auth work?  \n");
    fs::write(&path, &ask).unwrap();
    assert_eq!(aider::parse(&path, 400).state, Some(State::Working));

    // (e) Scanner-level `state_since` stabilization: appending `> Commit ...  ` and `/add` leaves
    // `state_since` unchanged, while a new reply (even identical text) updates it via turn_offset.
    let mut scan = scanner::Scanner::new();
    fs::write(&path, &waiting).unwrap();
    let mut p1 = aider::parse_meta(&path, 1_000);
    scan.stabilize_aider_since(77, p1.turn_offset, &mut p1.status);
    assert_eq!(p1.status.since, Some(1_000));

    let with_commit = format!("{waiting}\n> Commit abc123 msg  \n");
    fs::write(&path, &with_commit).unwrap();
    let mut p2 = aider::parse_meta(&path, 2_000);
    scan.stabilize_aider_since(77, p2.turn_offset, &mut p2.status);
    assert_eq!(p2.status.since, Some(1_000), "`> Commit` must not bump state_since");

    let with_add = format!("{with_commit}\n#### /add x.py  \n> Added x.py to the chat  \n");
    fs::write(&path, &with_add).unwrap();
    let mut p3 = aider::parse_meta(&path, 3_000);
    scan.stabilize_aider_since(77, p3.turn_offset, &mut p3.status);
    assert_eq!(p3.status.since, Some(1_000), "local `/add` must not bump state_since");

    let with_new_reply = format!("{with_add}\n#### next  \n\nSecond reply.\n");
    fs::write(&path, &with_new_reply).unwrap();
    let mut p4 = aider::parse_meta(&path, 4_000);
    scan.stabilize_aider_since(77, p4.turn_offset, &mut p4.status);
    assert_eq!(p4.status.since, Some(4_000), "a new reply updates state_since");

    let with_identical_reply = format!("{with_new_reply}\n#### repeat  \n\nSecond reply.\n");
    fs::write(&path, &with_identical_reply).unwrap();
    let mut p5 = aider::parse_meta(&path, 5_000);
    scan.stabilize_aider_since(77, p5.turn_offset, &mut p5.status);
    assert_eq!(p5.status.since, Some(5_000), "a new turn with identical reply text still updates state_since");

    // Session file discovery: git root from subdir (guessed) and explicit `--chat-history-file` (exact).
    assert_eq!(aider::session_file(&sub, 0, &[]), Some((path.canonicalize().unwrap(), false)));
    let custom = dir.join("custom.md");
    fs::write(&custom, header).unwrap();
    assert_eq!(
        aider::session_file(&sub, 0, &["--chat-history-file".into(), custom.to_string_lossy().into_owned()]),
        Some((custom.canonicalize().unwrap(), true))
    );

    // (f) Interactive aider is classified; headless `-m`, `--msg`, `--message`, `-f`, `--message-file`,
    // `--commit`, `--lint`, `--test`, `--apply`, `--show-repo-map`, `--show-prompts`, `--exit` are excluded.
    assert_eq!(scanner::classify(&proc(&["aider"])), Some(Kind::Aider));
    assert_eq!(scanner::classify(&proc(&["python3", "/usr/local/bin/aider", "--model", "sonnet"])), Some(Kind::Aider));
    for headless in [
        &["aider", "-m", "fix tests"][..],
        &["aider", "-mhi"][..],
        &["aider", "--msg", "hi"][..],
        &["aider", "--msg=hi"][..],
        &["aider", "--message=fix tests"][..],
        &["aider", "-f", "msg.txt"][..],
        &["aider", "-fmsg.txt"][..],
        &["aider", "--message-file=msg.txt"][..],
        &["aider", "--commit"][..],
        &["aider", "--lint"][..],
        &["aider", "--test"][..],
        &["aider", "--apply", "patch.txt"][..],
        &["aider", "--apply=patch.txt"][..],
        &["aider", "--show-repo-map"][..],
        &["aider", "--show-prompts"][..],
        &["aider", "--exit"][..],
    ] {
        assert_eq!(scanner::classify(&proc(headless)), None, "expected headless: {headless:?}");
    }

    // Two guessed Aider processes in different subdirs sharing the same root log become Ambiguous,
    // including a third subdir process when two root processes were already marked Ambiguous.
    let mut a1 = agent_for(10, 1, Some("ttys001"));
    a1.kind = Kind::Aider;
    a1.cwd = Some("/repo/a".into());
    a1.session_match = crate::model::SessionMatch::Ambiguous;
    let mut a2 = agent_for(20, 1, Some("ttys002"));
    a2.kind = Kind::Aider;
    a2.cwd = Some("/repo/b".into());
    a2.session_match = crate::model::SessionMatch::Guessed;
    a2.state = State::Waiting;
    a2.last_message = Some("hi".into());
    let mut agents = vec![a1, a2];
    let paths = std::collections::HashMap::from([(10, path.clone()), (20, path.clone())]);
    let mut owners = std::collections::HashMap::new();
    scanner::hide_ambiguous_aider(&mut agents, &paths, &mut owners);
    assert_eq!(agents[1].session_match, crate::model::SessionMatch::Ambiguous);
    assert_eq!(agents[1].state, State::Unknown);
    assert_eq!(agents[1].last_message, None);
}

#[test]
fn aider_turn_state_edge_cases() {
    use crate::readers::aider;
    let dir = temp_dir("aider-edges");
    let path = dir.join(".aider.chat.history.md");
    let header = "# aider chat started at 2026-12-25 01:00:00\n\n> Aider v0.86.1  \n> Main model: claude-sonnet-4  \n";

    // `!pwd` as the first input leaves the session Idle.
    let bang_first = format!("{header}\n#### !pwd  \n> /repo  \n");
    fs::write(&path, &bang_first).unwrap();
    let s = aider::parse(&path, 100);
    assert_eq!(s.state, Some(State::Idle));
    assert_eq!(s.title, None);
    assert_eq!(s.last_message, None);

    // After a prior reply, `!pwd` preserves the reply and its stabilized timestamp.
    let mut scan = scanner::Scanner::new();
    let replied = format!("{header}\n#### summarize  \n\nAll good.\n");
    fs::write(&path, &replied).unwrap();
    let mut p1 = aider::parse_meta(&path, 1_000);
    scan.stabilize_aider_since(88, p1.turn_offset, &mut p1.status);
    assert_eq!(p1.status.state, Some(State::Waiting));
    assert_eq!(p1.status.since, Some(1_000));

    let after_bang = format!("{replied}\n#### !pwd  \n> /repo  \n");
    fs::write(&path, &after_bang).unwrap();
    let mut p2 = aider::parse_meta(&path, 2_000);
    scan.stabilize_aider_since(88, p2.turn_offset, &mut p2.status);
    assert_eq!(p2.status.state, Some(State::Waiting));
    assert_eq!(p2.status.last_message.as_deref(), Some("All good."));
    assert_eq!(p2.status.since, Some(1_000));

    // Prompt + Ctrl+C warning with no reply stops showing Working.
    let cancelled = format!("{header}\n#### refactor everything  \n\n>  \n> ^C again to exit  \n");
    fs::write(&path, &cancelled).unwrap();
    let s = aider::parse(&path, 300);
    assert_eq!(s.state, Some(State::Idle));
    assert_eq!(s.last_message, None);

    // Ctrl+C warning followed by a partial reply preserves the partial reply.
    let cancelled_partial = format!("{cancelled}\nStarted refactoring `main.rs`.\n");
    fs::write(&path, &cancelled_partial).unwrap();
    let s = aider::parse(&path, 310);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("Started refactoring `main.rs`."));

    // Ctrl+C warning at an idle prompt does not alter an already completed Waiting turn.
    let idle_ctrl_c = format!("{replied}\n>  \n> ^C again to exit  \n");
    fs::write(&path, &idle_ctrl_c).unwrap();
    let mut p3 = aider::parse_meta(&path, 3_000);
    scan.stabilize_aider_since(88, p3.turn_offset, &mut p3.status);
    assert_eq!(p3.status.state, Some(State::Waiting));
    assert_eq!(p3.status.last_message.as_deref(), Some("All good."));
    assert_eq!(p3.status.since, Some(1_000));

    // Declined context-limit `check_tokens` question ends the outstanding request.
    let declined = format!("{header}\n#### big prompt  \n\n> Try to proceed anyway? (Y)es/(N)o [Yes]: n  \n");
    fs::write(&path, &declined).unwrap();
    let s = aider::parse(&path, 400);
    assert_eq!(s.state, Some(State::Idle));
    assert_eq!(s.last_message, None);

    // Padded multiline shell subject (`pwd` padded to 8 chars + `npm test`), with and without
    // a padded empty line, plus confirmation and execution notices appended in separate reads.
    let shell_plain = format!("{replied}\n> pwd     \nnpm test  \n");
    fs::write(&path, &shell_plain).unwrap();
    assert_eq!(aider::parse(&path, 500).last_message.as_deref(), Some("All good."));
    assert_eq!(aider::history(&path).unwrap().messages.len(), 2);

    let shell_padded_blank = format!("{replied}\n> pwd     \n        \nnpm test  \n");
    fs::write(&path, &shell_padded_blank).unwrap();
    assert_eq!(aider::parse(&path, 510).last_message.as_deref(), Some("All good."));
    assert_eq!(aider::history(&path).unwrap().messages.len(), 2);

    let shell_confirmed = format!("{shell_padded_blank}> Run shell command? (Y)es/(N)o [Yes]: y  \n");
    fs::write(&path, &shell_confirmed).unwrap();
    assert_eq!(aider::parse(&path, 520).last_message.as_deref(), Some("All good."));
    assert_eq!(aider::history(&path).unwrap().messages.len(), 2);

    let shell_running = format!("{shell_confirmed}> Running npm test  \n");
    fs::write(&path, &shell_running).unwrap();
    assert_eq!(aider::parse(&path, 530).last_message.as_deref(), Some("All good."));
    assert_eq!(aider::history(&path).unwrap().messages.len(), 2);

    // Ordinary Markdown fourth-level headings at the beginning, middle, and end of a reply stay
    // in one assistant message and never create fake user turns or leave Working.
    let headings_reply =
        format!("{header}\n#### write docs  \n\n#### Overview\nBody paragraph.\n\n#### Details\nMore text.\n\n#### Summary\n");
    fs::write(&path, &headings_reply).unwrap();
    let s = aider::parse(&path, 600);
    assert_eq!(s.state, Some(State::Waiting));
    assert_eq!(s.last_message.as_deref(), Some("#### Overview\nBody paragraph.\n\n#### Details\nMore text.\n\n#### Summary"));
    let hchat = aider::history(&path).unwrap();
    assert_eq!(hchat.messages.len(), 2);
    assert!(matches!(hchat.messages[0].role, crate::history::Role::User));
    assert!(matches!(hchat.messages[1].role, crate::history::Role::Agent));

    // Architect handoff keeps Working without duplicating the architect reply as a user bubble.
    let arch_header =
        "# aider chat started at 2026-12-25 01:05:00\n\n> Aider v0.86.1  \n> Main model: claude-sonnet-4 with architect edit format  \n";
    let arch_handoff = format!("{arch_header}\n#### add logging  \n\nAdd tracing to main.rs.\n\n#### Add tracing to main.rs.  \n");
    fs::write(&path, &arch_handoff).unwrap();
    let s = aider::parse(&path, 700);
    assert_eq!(s.state, Some(State::Working));
    let achat = aider::history(&path).unwrap();
    assert_eq!(achat.messages.len(), 2, "architect handoff must not create a duplicate user bubble");
    assert_eq!(achat.messages[0].text, "add logging");
    assert_eq!(achat.messages[1].text, "Add tracing to main.rs.");

    // Outside architect mode, a genuine user prompt repeating the previous assistant reply stays visible.
    let non_arch_repeat = format!("{header}\n#### say ok  \n\nok\n\n#### ok  \n");
    fs::write(&path, &non_arch_repeat).unwrap();
    let s = aider::parse(&path, 800);
    assert_eq!(s.state, Some(State::Working));
    let rchat = aider::history(&path).unwrap();
    assert_eq!(rchat.messages.len(), 3, "non-architect repeated prompt must stay visible");
    assert!(matches!(rchat.messages[2].role, crate::history::Role::User));
    assert_eq!(rchat.messages[2].text, "ok");

    // Quoted `# aider chat started at ...` inside a fenced reply must not shift header_offset.
    let quoted_header = format!("{header}\n#### show format  \n\nExample:\n```md\n# aider chat started at 2026-12-25 09:99:00\n```\n");
    fs::write(&path, &quoted_header).unwrap();
    let qm = aider::parse_meta(&path, 850);
    assert_eq!(qm.header_offset, Some(0), "fenced log example must not look like a new session header");
    assert_eq!(qm.status.state, Some(State::Waiting));
}

#[test]
fn aider_ownership_boundaries_and_stable_ids() {
    use crate::readers::aider;
    let dir = temp_dir("aider-own");
    let sub = dir.join("nested");
    fs::create_dir_all(dir.join(".git")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    let root_log = dir.join(".aider.chat.history.md");
    let stale_sub_log = sub.join(".aider.chat.history.md");
    let header1 = "# aider chat started at 2026-12-25 02:00:00\n\n> Aider v0.86.1  \n";
    fs::write(&root_log, header1).unwrap();
    fs::write(&stale_sub_log, header1).unwrap();

    // Git root history file wins over a stale subfolder copy.
    assert_eq!(aider::session_file(&sub, 0, &[]), Some((root_log.canonicalize().unwrap(), false)));

    // Shared file ambiguity: explicit/explicit, guessed/explicit, and distinct explicit files.
    let explicit_a = dir.join("a.md");
    let explicit_b = dir.join("b.md");
    fs::write(&explicit_a, header1).unwrap();
    fs::write(&explicit_b, header1).unwrap();

    let make_aider = |pid: u32, start: u64, m: crate::model::SessionMatch| {
        let mut a = agent_for(pid, start, Some("ttys001"));
        a.kind = Kind::Aider;
        a.cwd = Some(dir.to_string_lossy().into_owned());
        a.session_match = m;
        a.state = State::Waiting;
        a.last_message = Some("ok".into());
        a
    };

    // Two explicit Aiders sharing one file -> both Ambiguous.
    let mut both_explicit =
        vec![make_aider(101, 10, crate::model::SessionMatch::Exact), make_aider(102, 20, crate::model::SessionMatch::Exact)];
    let paths_same = std::collections::HashMap::from([(101, explicit_a.clone()), (102, explicit_a.clone())]);
    let mut owners = std::collections::HashMap::new();
    owners.insert(
        101,
        scanner::AiderOwner {
            path: explicit_a.canonicalize().unwrap(),
            file_id: 0,
            generation: 0,
            header_offset: Some(0),
            header_stamp: None,
            contested: false,
        },
    );
    scanner::hide_ambiguous_aider(&mut both_explicit, &paths_same, &mut owners);
    assert_eq!(both_explicit[0].session_match, crate::model::SessionMatch::Ambiguous);
    assert_eq!(both_explicit[1].session_match, crate::model::SessionMatch::Ambiguous);
    assert!(owners[&101].contested, "older process on shared file must not inherit newer session after exit");

    // Guessed + explicit pointing to the same default file -> both Ambiguous.
    let mut mixed = vec![make_aider(201, 10, crate::model::SessionMatch::Guessed), make_aider(202, 10, crate::model::SessionMatch::Exact)];
    let paths_mixed = std::collections::HashMap::from([(201, root_log.clone()), (202, root_log.clone())]);
    let mut owners2 = std::collections::HashMap::new();
    scanner::hide_ambiguous_aider(&mut mixed, &paths_mixed, &mut owners2);
    assert_eq!(mixed[0].session_match, crate::model::SessionMatch::Ambiguous);
    assert_eq!(mixed[1].session_match, crate::model::SessionMatch::Ambiguous);

    // Distinct explicit files in the same folder -> both stay Exact and independent.
    let mut distinct = vec![make_aider(301, 10, crate::model::SessionMatch::Exact), make_aider(302, 10, crate::model::SessionMatch::Exact)];
    let paths_distinct = std::collections::HashMap::from([(301, explicit_a.clone()), (302, explicit_b.clone())]);
    let mut owners3 = std::collections::HashMap::new();
    scanner::hide_ambiguous_aider(&mut distinct, &paths_distinct, &mut owners3);
    assert_eq!(distinct[0].session_match, crate::model::SessionMatch::Exact);
    assert_eq!(distinct[1].session_match, crate::model::SessionMatch::Exact);

    // Quick restart: scanning a newly started Aider before it writes its own header must not publish
    // the previous run's title/answer/Waiting state or lock ownership to the previous header.
    let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let now_stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
    let old_stamp = (chrono::Local::now() - chrono::Duration::seconds(120)).format("%Y-%m-%d %H:%M:%S").to_string();

    let mk_proc = |pid: u32, start: u64, cwd: &std::path::Path, cmd: Vec<String>| crate::procs::Proc {
        pid,
        ppid: Some(1),
        start_time: start,
        start_ms: start * 1000,
        name: "aider".into(),
        exe: None,
        cmd,
        cwd: Some(cwd.to_path_buf()),
        tty: None,
    };

    let mut scan = scanner::Scanner::new();
    let s1 = format!("# aider chat started at {old_stamp}\n\n#### first  \n\nAnswer one.\n");
    fs::write(&root_log, &s1).unwrap();
    // Process started 5s AFTER the file was written: neither guessed nor explicit may publish old Waiting/history.
    let future_start = now_secs + 5;
    let proc_guessed = mk_proc(400, future_start, &dir, vec!["aider".into()]);
    let res_pre = scan.scan_aider_procs(std::slice::from_ref(&proc_guessed));
    assert_eq!(res_pre[0].state, State::Idle, "quick restart must not publish prior run's Waiting state");
    assert_eq!(res_pre[0].title, None);
    assert_eq!(res_pre[0].last_message, None);
    let h_pre = scan.history(&res_pre[0]).unwrap().unwrap();
    assert!(h_pre.messages.is_empty() && h_pre.source.is_none(), "quick restart must not return prior run's history");

    // Same pre-write rule applies to an explicit `--chat-history-file`.
    let proc_explicit_pre =
        mk_proc(402, future_start, &dir, vec!["aider".into(), "--chat-history-file".into(), explicit_a.to_string_lossy().into_owned()]);
    fs::write(&explicit_a, &s1).unwrap();
    let res_exp_pre = scan.scan_aider_procs(&[proc_explicit_pre]);
    assert_eq!(res_exp_pre[0].state, State::Idle, "explicit history file must not publish prior run before first write");
    assert!(scan.history(&res_exp_pre[0]).unwrap().unwrap().source.is_none());

    // Once the restarted process writes its own header, it owns its session cleanly.
    let s2 = format!("{s1}\n# aider chat started at {now_stamp}\n\n> Aider v0.86.1  \n\n#### fresh  \n\nFresh answer.\n");
    fs::write(&root_log, &s2).unwrap();
    let proc_restarted = crate::procs::Proc { start_time: now_secs, start_ms: now_secs * 1000, ..proc_guessed };
    let res_post = scan.scan_aider_procs(std::slice::from_ref(&proc_restarted));
    assert_eq!(res_post[0].state, State::Waiting);
    assert_eq!(res_post[0].title.as_deref(), Some("fresh"));
    assert_eq!(res_post[0].last_message.as_deref(), Some("Fresh answer."));
    let h_post = scan.history(&res_post[0]).unwrap().unwrap();
    assert_eq!(h_post.source, res_post[0].session_id, "initial conversation source must equal agent.session_id");
    assert_eq!(h_post.messages.len(), 2);

    // One-shot header arriving BETWEEN last scan and `Scanner::history`: history catches it immediately.
    let s3 = format!("{s2}\n# aider chat started at {now_stamp}\n\n> Aider v0.86.1  \n\n#### oneshot  \n\nOne-shot.\n");
    fs::write(&root_log, &s3).unwrap();
    assert!(scan.history(&res_post[0]).is_none(), "Scanner::history must withhold conversation when a new header arrives between scans");

    // Both exit orders after interleaved turns on a shared log (and same-second starts):
    // neither A nor B may inherit mixed turns after the other exits.
    for (start_a, start_b, exit_a_first) in [(now_secs, now_secs + 1, true), (now_secs, now_secs + 1, false), (now_secs, now_secs, true)] {
        let mut s = scanner::Scanner::new();
        let pa = mk_proc(501, start_a, &dir, vec!["aider".into()]);
        let pb = mk_proc(502, start_b, &sub, vec!["aider".into()]);
        let both = s.scan_aider_procs(&[pa.clone(), pb.clone()]);
        assert_eq!(both[0].session_match, crate::model::SessionMatch::Ambiguous);
        assert_eq!(both[1].session_match, crate::model::SessionMatch::Ambiguous);
        let survivor = if exit_a_first { pb } else { pa };
        let after_exit = s.scan_aider_procs(&[survivor]);
        assert_eq!(after_exit[0].session_match, crate::model::SessionMatch::Ambiguous, "survivor must stay ambiguous after overlap");
        assert!(s.history(&after_exit[0]).is_none());
    }

    // Fresh scanner observing a long-running interactive Aider after a newer one-shot header appended.
    let mut fresh_scan = scanner::Scanner::new();
    let old_start = now_secs.saturating_sub(120);
    let proc_old = mk_proc(601, old_start, &dir, vec!["aider".into()]);
    let shared_log = format!(
        "# aider chat started at {old_stamp}\n\n#### old q  \n\nOld a.\n\n# aider chat started at {now_stamp}\n\n#### oneshot  \n\nOne-shot.\n"
    );
    fs::write(&root_log, &shared_log).unwrap();
    let observed = fresh_scan.scan_aider_procs(&[proc_old]);
    assert_eq!(observed[0].session_match, crate::model::SessionMatch::Ambiguous, "fresh scanner must not lock newer header to older PID");
    assert!(fresh_scan.history(&observed[0]).is_none());

    // Distinct explicit `--chat-history-file` paths stay completely independent.
    let mut exp_scan = scanner::Scanner::new();
    fs::write(&explicit_a, format!("# aider chat started at {now_stamp}\n\n#### task A  \n\nReply A.\n")).unwrap();
    fs::write(&explicit_b, format!("# aider chat started at {now_stamp}\n\n#### task B  \n\nReply B.\n")).unwrap();
    let pe_a = mk_proc(701, now_secs, &dir, vec!["aider".into(), "--chat-history-file".into(), explicit_a.to_string_lossy().into_owned()]);
    let pe_b = mk_proc(702, now_secs, &dir, vec!["aider".into(), "--chat-history-file".into(), explicit_b.to_string_lossy().into_owned()]);
    let exp_agents = exp_scan.scan_aider_procs(&[pe_a, pe_b]);
    assert_eq!(exp_agents[0].last_message.as_deref(), Some("Reply A."));
    assert_eq!(exp_agents[1].last_message.as_deref(), Some("Reply B."));
    assert_eq!(exp_scan.history(&exp_agents[0]).unwrap().unwrap().messages[1].text, "Reply A.");
    assert_eq!(exp_scan.history(&exp_agents[1]).unwrap().unwrap().messages[1].text, "Reply B.");

    // Stable byte-offset IDs and conversation boundaries across `/clear`, `/reset`, and new headers.
    let conv1 = format!("{header1}\n#### q1  \n\na1\n\n#### q2  \n\na2\n");
    fs::write(&explicit_a, &conv1).unwrap();
    let h1 = aider::history_with_boundary(&explicit_a).unwrap();
    let (b1, c1) = (h1.boundary_offset, h1.chat);
    assert_eq!(b1, Some(0));
    assert!(c1.whole);
    let ids1: Vec<Option<String>> = c1.messages.iter().map(|m| m.id.clone()).collect();
    assert!(ids1.iter().all(|id| id.as_deref().is_some_and(|s| s.starts_with("aider-"))));

    // Appending another turn keeps earlier byte-offset IDs identical.
    let conv1_more = format!("{conv1}\n#### q3  \n\na3\n");
    fs::write(&explicit_a, &conv1_more).unwrap();
    let h1_more = aider::history_with_boundary(&explicit_a).unwrap();
    let (b1_more, c1_more) = (h1_more.boundary_offset, h1_more.chat);
    assert_eq!(b1_more, b1);
    assert_eq!(c1_more.messages[0].id, ids1[0]);
    assert_eq!(c1_more.messages[1].id, ids1[1]);

    // `/clear` changes boundary offset (while keeping header_offset unchanged!), starts empty, and resets status to Idle.
    let cleared = format!("{conv1_more}\n#### /clear  \n> All chat history cleared.  \n");
    fs::write(&explicit_a, &cleared).unwrap();
    let h_clear = aider::history_with_boundary(&explicit_a).unwrap();
    let (b_clear, c_clear) = (h_clear.boundary_offset, h_clear.chat);
    assert_eq!(h_clear.header_offset, Some(0), "`/clear` must not change session header_offset");
    assert!(b_clear > b1, "`/clear` must advance conversation boundary");
    assert!(c_clear.whole);
    assert!(c_clear.messages.is_empty());
    let sc = aider::parse(&explicit_a, 300);
    assert_eq!(sc.state, Some(State::Idle));
    assert_eq!(sc.title, None);
    assert_eq!(sc.last_message, None);

    // `/reset` after a turn changes boundary offset again and resets status to Idle.
    let reset = format!("{cleared}\n#### q4  \n\na4\n\n#### /reset  \n> All files dropped and chat history cleared.  \n");
    fs::write(&explicit_a, &reset).unwrap();
    let h_reset = aider::history_with_boundary(&explicit_a).unwrap();
    let (b_reset, c_reset) = (h_reset.boundary_offset, h_reset.chat);
    assert!(b_reset > b_clear, "`/reset` must advance conversation boundary");
    assert!(c_reset.whole);
    assert!(c_reset.messages.is_empty());
    let sr = aider::parse(&explicit_a, 400);
    assert_eq!(sr.state, Some(State::Idle));
    assert_eq!(sr.title, None);
    assert_eq!(sr.last_message, None);

    // A genuine new header advances boundary offset again.
    let new_session =
        format!("{reset}\n# aider chat started at 2026-12-25 02:10:00\n\n> Aider v0.86.1  \n\n#### fresh  \n\nFresh reply.\n");
    fs::write(&explicit_a, &new_session).unwrap();
    let h_new = aider::history_with_boundary(&explicit_a).unwrap();
    let (b_new, c_new) = (h_new.boundary_offset, h_new.chat);
    assert!(b_new > b_reset, "new header must advance conversation boundary");
    assert_eq!(c_new.messages.len(), 2);
    assert_eq!(c_new.messages[1].text, "Fresh reply.");

    // 81..=120 messages with the header in view is still a complete read (`whole == true`).
    let mut medium = String::from(header1);
    for i in 0..45 {
        medium.push_str(&format!("\n#### q{i}  \n\na{i}\n"));
    }
    fs::write(&explicit_b, &medium).unwrap();
    let med_chat = aider::history_with_boundary(&explicit_b).unwrap().chat;
    assert_eq!(med_chat.messages.len(), 90);
    assert!(med_chat.whole, "90 messages (< 120 keep_recent cap) with header in view must be complete");

    // Stable source and byte-offset IDs survive a moving 3 MiB window (even with fenced sample
    // headers/clears before the tail) AND an engine restart, `/clear` changes source, and
    // `aider_boundaries` is pruned when the PID exits.
    let big_header = format!("# aider chat started at {now_stamp}\n\n");
    let fenced_noise = concat!(
        "#### show sample  \n\n",
        "```markdown\n",
        "# aider chat started at 2020-01-01 00:00:00\n",
        "> All chat history cleared.  \n",
        "```\n\n",
    );
    let big_pad = "x".repeat(crate::history::TAIL_BYTES as usize);
    let big_before = format!("{big_header}{fenced_noise}#### pad  \n\n{big_pad}\n\n#### keep me  \n\nKept reply.\n");
    fs::write(&explicit_b, &big_before).unwrap();
    let proc_big =
        mk_proc(801, now_secs, &dir, vec!["aider".into(), "--chat-history-file".into(), explicit_b.to_string_lossy().into_owned()]);
    let mut scan_before_restart = scanner::Scanner::new();
    let big_agents_1 = scan_before_restart.scan_aider_procs(std::slice::from_ref(&proc_big));
    let hist_big_1 = scan_before_restart.history(&big_agents_1[0]).unwrap().unwrap();
    assert!(!hist_big_1.complete, "truncated 3 MiB read must report complete = false");
    let kept_user_id = hist_big_1.messages.iter().find(|m| m.text == "keep me").and_then(|m| m.id.clone());
    let kept_agent_id = hist_big_1.messages.iter().find(|m| m.text == "Kept reply.").and_then(|m| m.id.clone());
    assert!(kept_user_id.is_some() && kept_agent_id.is_some());
    assert_eq!(scan_before_restart.aider_boundaries_len(), 1);

    // Engine restart (fresh Scanner) after more text appends: same source and same surviving IDs!
    let big_after = format!("{big_before}\n#### later  \n\nLater reply.\n");
    fs::write(&explicit_b, &big_after).unwrap();
    let mut scan_after_restart = scanner::Scanner::new();
    let big_agents_2 = scan_after_restart.scan_aider_procs(std::slice::from_ref(&proc_big));
    let hist_big_2 = scan_after_restart.history(&big_agents_2[0]).unwrap().unwrap();
    assert_eq!(hist_big_2.source, hist_big_1.source, "source must stay stable across moving window and engine restart");
    assert_eq!(hist_big_2.messages.iter().find(|m| m.text == "keep me").and_then(|m| m.id.clone()), kept_user_id);
    assert_eq!(hist_big_2.messages.iter().find(|m| m.text == "Kept reply.").and_then(|m| m.id.clone()), kept_agent_id);

    // `/clear` changes source while keeping session_id (initial header) unchanged, and exit prunes boundaries.
    let big_cleared = format!("{big_after}\n#### /clear  \n> All chat history cleared.  \n");
    fs::write(&explicit_b, &big_cleared).unwrap();
    let big_agents_3 = scan_after_restart.scan_aider_procs(&[proc_big]);
    let hist_big_3 = scan_after_restart.history(&big_agents_3[0]).unwrap().unwrap();
    assert_ne!(hist_big_3.source, hist_big_2.source, "`/clear` must produce a new History::source");
    assert_eq!(big_agents_3[0].session_id, big_agents_2[0].session_id, "`/clear` must keep process session_id on initial header");
    assert!(hist_big_3.messages.is_empty());
    scan_after_restart.scan_aider_procs(&[]);
    assert_eq!(scan_after_restart.aider_boundaries_len(), 0, "aider_boundaries must be pruned when PID exits");
}

#[test]
fn aider_interrupted_fence_restart_and_streamed_reasoning() {
    use crate::readers::aider;
    let dir = temp_dir("aider-b1-b4");
    let log = dir.join(".aider.chat.history.md");

    // B1a: Interrupted fenced reply (Ctrl+C + partial code block + Ctrl+D) followed immediately by a new run.
    let interrupted_then_new = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### write foo  \n\n",
        ">  \n",
        "> ^C again to exit  \n\n",
        "```python\n",
        "def foo():\n",
        "    return 1\n\n",
        "# aider chat started at 2026-12-25 10:05:00\n\n",
        "> Aider v0.86.1  \n",
        "> Main model: sonnet  \n",
    );
    fs::write(&log, interrupted_then_new).unwrap();
    let st = aider::parse(&log, 100);
    assert_eq!(st.state, Some(State::Idle), "new run after interrupted open fence must start Idle");
    assert_eq!(st.title, None, "new run must not inherit old title");
    assert_eq!(st.last_message, None, "new run must not inherit interrupted answer");
    assert!(aider::history(&log).unwrap().messages.is_empty(), "new run must start with empty history");

    // B1b: Normal fenced header example inside a reply stays part of the current session.
    let fenced_example = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### show log format  \n\n",
        "Here is an example:\n\n",
        "```markdown\n",
        "# aider chat started at 2026-12-25 10:05:00\n",
        "#### hello  \n",
        "```\n",
    );
    fs::write(&log, fenced_example).unwrap();
    let st = aider::parse(&log, 200);
    assert_eq!(st.state, Some(State::Waiting));
    assert_eq!(st.title.as_deref(), Some("show log format"));
    assert!(st.last_message.as_deref().unwrap().contains("Here is an example:"));

    // B1c: Fenced header example with blank lines around the header stays part of the current session.
    let fenced_blank_lines = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### show spaced log  \n\n",
        "Example with blanks:\n\n",
        "```markdown\n\n",
        "# aider chat started at 2026-12-25 10:05:00\n\n",
        "> Aider v0.86.1  \n\n",
        "```\n",
    );
    fs::write(&log, fenced_blank_lines).unwrap();
    let st = aider::parse(&log, 300);
    assert_eq!(st.state, Some(State::Waiting));
    assert_eq!(st.title.as_deref(), Some("show spaced log"));
    assert!(st.last_message.as_deref().unwrap().contains("Example with blanks:"));

    // B1d: Two sample headers separated by a blank line inside one fenced block must stay intact.
    let fenced_two_headers = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### compare logs  \n\n",
        "Two sample runs:\n\n",
        "```markdown\n",
        "# aider chat started at 2026-12-25 10:05:00\n\n",
        "# aider chat started at 2026-12-25 10:06:00\n",
        "```\n",
    );
    fs::write(&log, fenced_two_headers).unwrap();
    let st = aider::parse(&log, 350);
    assert_eq!(st.state, Some(State::Waiting));
    assert_eq!(st.title.as_deref(), Some("compare logs"));
    assert!(st.last_message.as_deref().unwrap().contains("Two sample runs:"));

    // B4a: Streamed reasoning longer than card preview (> 2000 chars) followed by a short final answer.
    let long_thought = "step ".repeat(600);
    let streamed_default = format!(
        "# aider chat started at 2026-12-25 10:00:00\n\n#### summarize  \n\n\
         <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n{long_thought}\n\n\
         </thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nShort final answer.\n"
    );
    fs::write(&log, &streamed_default).unwrap();
    let st = aider::parse(&log, 400);
    assert_eq!(st.state, Some(State::Waiting));
    assert_eq!(st.last_message.as_deref(), Some("Short final answer."));
    let hist = aider::history(&log).unwrap();
    assert_eq!(hist.messages.len(), 2);
    assert_eq!(hist.messages[1].text, "Short final answer.");

    // B4a2: Streamed opener with custom closing tags (`</think>`, `</analysis>`) ignores HTML tags like `</div>`.
    for closer in ["</think>", "</analysis>"] {
        let streamed_custom = format!(
            "# aider chat started at 2026-12-25 10:00:00\n\n#### summarize  \n\n\
             <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n{long_thought}\n\n</div>\n\nstill thinking\n\n{closer}\n\nCustom-tag answer.\n"
        );
        fs::write(&log, &streamed_custom).unwrap();
        assert_eq!(aider::parse(&log, 410).last_message.as_deref(), Some("Custom-tag answer."));
    }

    // B4b: Architect handoff of the cleaned answer after streamed reasoning stays Working without duplicate user bubble.
    let arch_reasoning = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "> Main model: o3 with architect edit format  \n\n",
        "#### refactor parser  \n\n",
        "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "Considering options...\n\n",
        "</thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "Extract helper parse_row().\n\n",
        "#### Extract helper parse_row().  \n",
    );
    fs::write(&log, arch_reasoning).unwrap();
    let st = aider::parse(&log, 500);
    assert_eq!(st.state, Some(State::Working), "architect handoff of cleaned answer must stay Working");
    let hist = aider::history(&log).unwrap();
    assert_eq!(hist.messages.len(), 2, "architect handoff must not create a duplicate user bubble");
    assert_eq!(hist.messages[1].text, "Extract helper parse_row().");

    // B4c: Interruption during thinking before any answer starts must not produce a finished Waiting answer.
    let interrupted_thinking = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### explain bug  \n\n",
        ">  \n",
        "> ^C again to exit  \n\n",
        "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "Still thinking when cancelled...\n",
    );
    fs::write(&log, interrupted_thinking).unwrap();
    let st = aider::parse(&log, 600);
    assert_eq!(st.state, Some(State::Idle), "interrupted mid-thinking must not report Waiting");
    assert_eq!(st.last_message, None);
    let hist = aider::history(&log).unwrap();
    assert_eq!(hist.messages.len(), 1, "unclosed thinking must not appear as an agent answer");

    // B1 (follow-up): Extend interrupted thinking beyond EOF — subsequent prompt, thinking reply,
    // plain reply, and `/clear` / `/reset` must all recover cleanly (both incrementally and fresh).
    {
        let rec_log = dir.join("interrupted-thinking-recover.md");
        let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let stamp = {
            use chrono::TimeZone;
            chrono::Local.timestamp_opt(now_s as i64, 0).single().unwrap().format("%Y-%m-%d %H:%M:%S").to_string()
        };
        let base = format!(
            "# aider chat started at {stamp}\n\n#### explain bug  \n\n>  \n> ^C again to exit  \n\n\
             <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nStill thinking when cancelled...\n"
        );
        fs::write(&rec_log, &base).unwrap();
        let proc_r = crate::procs::Proc {
            pid: 960,
            ppid: Some(1),
            start_time: now_s,
            start_ms: now_s * 1000,
            name: "aider".into(),
            exe: None,
            cmd: vec!["aider".into(), "--chat-history-file".into(), rec_log.to_string_lossy().into_owned()],
            cwd: Some(dir.clone()),
            tty: None,
        };
        let mut s_inc = scanner::Scanner::new();
        let a0 = s_inc.scan_aider_procs(std::slice::from_ref(&proc_r));
        assert_eq!(a0[0].state, State::Idle);
        let src_before = s_inc.history(&a0[0]).unwrap().unwrap().source.unwrap();

        // Append `\n#### try again  \n`: must recover to Working and show prompt in history.
        let step_prompt = "\n#### try again  \n";
        std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&rec_log).unwrap(), step_prompt.as_bytes()).unwrap();
        let a1 = s_inc.scan_aider_procs(std::slice::from_ref(&proc_r));
        assert_eq!(a1[0].state, State::Working, "prompt after interrupted thinking must recover to Working");
        assert!(s_inc.history(&a1[0]).unwrap().unwrap().messages.iter().any(|m| m.text == "try again"));

        // Append a normal thinking answer: only the final answer appears.
        let step_think_reply = "\n<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nSecond thought.\n\n</thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nRecovered thinking answer.\n";
        std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&rec_log).unwrap(), step_think_reply.as_bytes()).unwrap();
        let a2 = s_inc.scan_aider_procs(std::slice::from_ref(&proc_r));
        assert_eq!(a2[0].state, State::Waiting);
        assert_eq!(a2[0].last_message.as_deref(), Some("Recovered thinking answer."));

        // Append a plain non-thinking turn after another interrupted thinking record.
        let step_plain = concat!(
            "\n#### third q  \n\n>  \n> ^C again to exit  \n\n",
            "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nAborted again...\n",
            "\n#### fourth q  \n\nPlain answer.\n",
        );
        std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&rec_log).unwrap(), step_plain.as_bytes()).unwrap();
        let a3 = s_inc.scan_aider_procs(std::slice::from_ref(&proc_r));
        assert_eq!(a3[0].last_message.as_deref(), Some("Plain answer."));
        // Fresh read of the completed file must match identically.
        assert_eq!(aider::parse(&rec_log, 605).last_message.as_deref(), Some("Plain answer."));

        // Interrupt thinking again, then `/clear` and `/reset`: source must change and history empty.
        let step_clear = concat!(
            "\n#### fifth q  \n\n>  \n> ^C again to exit  \n\n",
            "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nAborted before clear...\n",
            "\n#### /clear  \n> All chat history cleared.  \n",
        );
        std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&rec_log).unwrap(), step_clear.as_bytes()).unwrap();
        let a4 = s_inc.scan_aider_procs(std::slice::from_ref(&proc_r));
        let h4 = s_inc.history(&a4[0]).unwrap().unwrap();
        assert_ne!(h4.source.as_deref(), Some(src_before.as_str()), "`/clear` after interrupted thinking must change source");
        assert!(h4.messages.is_empty());

        let step_reset = "\n#### /reset  \n> All files dropped and chat history cleared.  \n";
        std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&rec_log).unwrap(), step_reset.as_bytes()).unwrap();
        let a5 = s_inc.scan_aider_procs(std::slice::from_ref(&proc_r));
        let h5 = s_inc.history(&a5[0]).unwrap().unwrap();
        assert_ne!(h5.source, h4.source, "`/reset` after interrupted thinking must change source again");
        assert!(h5.messages.is_empty());

        // B1 (token-limit exhaustion, provider error, reasoning-only usage report, and silent
        // prefill continuation + two-line cache usage report, all without Ctrl+C):
        // Both incremental appends and fresh reads must recover on the next prompt, plain answer,
        // later thinking reply, `/clear`, `/reset`, and abbreviated `/cle`.
        for (idx_case, (label, ending_record)) in [
            (
                "token-limit",
                concat!(
                    ">  \n",
                    "> Model deepseek-reasoner has hit a token limit!  \n",
                    "> Token limits are set by the model provider.  \n",
                    "> Approximate context: 8.2k tokens sent, 8.2k received.  \n",
                    "> You can try /clear to clear the chat history.  \n",
                ),
            ),
            (
                "provider-error",
                concat!(
                    "> APIError: upstream provider returned 503 Service Unavailable  \n",
                    "> Check your provider status and try again.  \n",
                ),
            ),
            ("reasoning-only-usage", "> Tokens: 8.2k sent, 8.2k received. Cost: $0.05 message, $0.12 session.  \n"),
            (
                "prefill-continuation-cache-usage",
                concat!(
                    "\nSilent prefill continuation answer text.\n\n",
                    "> Tokens: 8.2k sent, 4.0k cache hit, 1.2k cache write, 8.2k received.\n",
                    "Cost: $0.05 message, $0.12 session.  \n",
                ),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let err_log = dir.join(format!("interrupted-thinking-{label}.md"));
            let initial = format!(
                "# aider chat started at {stamp}\n\n\
                 #### initial task  \n\n\
                 Initial answer.\n\n\
                 #### failing turn  \n\n\
                 <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n\
                 Partial reasoning before {label}...\n"
            );
            fs::write(&err_log, &initial).unwrap();
            let proc_e = crate::procs::Proc {
                pid: 881 + idx_case as u32,
                ppid: Some(1),
                start_time: now_s,
                start_ms: now_s * 1000,
                name: "aider".into(),
                exe: None,
                cmd: vec!["aider".into(), "--chat-history-file".into(), err_log.to_string_lossy().into_owned()],
                cwd: Some(dir.clone()),
                tty: None,
            };
            let mut s_err = scanner::Scanner::new();
            let e0 = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            assert_eq!(e0[0].state, State::Working, "{label}: partial unclosed thinking must be Working");
            let src_orig = s_err.history(&e0[0]).unwrap().unwrap().source.unwrap();

            // Append ending record (error or usage report), then next prompt.
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), ending_record.as_bytes()).unwrap();
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), b"\n#### retry prompt  \n")
                .unwrap();
            let e1 = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            assert_eq!(e1[0].state, State::Working, "{label}: prompt after unfinished thinking must show Working");
            assert!(
                s_err.history(&e1[0]).unwrap().unwrap().messages.iter().any(|m| m.text == "retry prompt"),
                "{label}: prompt after unfinished thinking must appear in history"
            );

            // Append a plain answer.
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), b"\nRecovered plain answer.\n")
                .unwrap();
            let e2 = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            assert_eq!(e2[0].state, State::Waiting, "{label}: plain answer after unfinished thinking must reach Waiting");
            assert_eq!(e2[0].last_message.as_deref(), Some("Recovered plain answer."));
            // Fresh read must match the incremental scanner.
            let fresh_e2 = aider::parse(&err_log, 606);
            assert_eq!(fresh_e2.state, Some(State::Waiting));
            assert_eq!(fresh_e2.last_message.as_deref(), Some("Recovered plain answer."));

            // Append a later thinking reply and verify it appears under its OWN prompt.
            let later_thinking = concat!(
                "\n#### follow-up thinking  \n\n",
                "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
                "Follow-up reasoning.\n\n",
                "</thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
                "Follow-up clean answer.\n",
            );
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), later_thinking.as_bytes()).unwrap();
            let e2b = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            assert_eq!(e2b[0].state, State::Waiting);
            assert_eq!(e2b[0].last_message.as_deref(), Some("Follow-up clean answer."));
            let h2b = s_err.history(&e2b[0]).unwrap().unwrap();
            let n = h2b.messages.len();
            assert!(n >= 2);
            assert_eq!(h2b.messages[n - 2].text, "follow-up thinking", "{label}: later thinking reply must keep its own prompt");
            assert_eq!(h2b.messages[n - 1].text, "Follow-up clean answer.");
            let fresh_h2b = aider::history(&err_log).unwrap();
            assert_eq!(fresh_h2b.messages[fresh_h2b.messages.len() - 2].text, "follow-up thinking");
            assert_eq!(fresh_h2b.messages[fresh_h2b.messages.len() - 1].text, "Follow-up clean answer.");

            // Another unfinished thinking turn followed by SPLIT `/clear` (or `/cle` for usage-only):
            // sync between the user command and confirmation, then confirm source changes and
            // remains empty.
            let clear_cmd = if label == "reasoning-only-usage" { "/cle" } else { "/clear" };
            let fail_then_cmd = format!(
                "\n#### another fail  \n\n\
                 <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n\
                 Reasoning cut off again...\n\
                 {ending_record}\n\
                 #### {clear_cmd}  \n"
            );
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), fail_then_cmd.as_bytes()).unwrap();
            // Sync BEFORE confirmation arrives (split write!).
            let _ = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), b"> All chat history cleared.  \n")
                .unwrap();
            let e3 = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            let h3 = s_err.history(&e3[0]).unwrap().unwrap();
            assert_ne!(h3.source.as_deref(), Some(src_orig.as_str()), "{label}: split `{clear_cmd}` must change source");
            assert!(h3.messages.is_empty(), "{label}: split `{clear_cmd}` must start an empty conversation");
            assert!(aider::history(&err_log).unwrap().messages.is_empty(), "{label}: fresh read after `{clear_cmd}` must be empty");

            // B2: For token-limit, grow the post-clear conversation beyond 3 MiB and verify the
            // split clear's source NEVER reverts to `src_orig` once the clear leaves the 3 MiB window.
            if label == "token-limit" {
                let mut f = fs::OpenOptions::new().append(true).open(&err_log).unwrap();
                std::io::Write::write_all(&mut f, b"\n#### post-clear prompt  \n\n").unwrap();
                let short_line = "ordinary short line after split clear\n";
                for _ in 0..90_000 {
                    std::io::Write::write_all(&mut f, short_line.as_bytes()).unwrap();
                }
                let e3_grown = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
                let h3_grown = s_err.history(&e3_grown[0]).unwrap().unwrap();
                assert_eq!(
                    h3_grown.source, h3.source,
                    "split `/clear` source must remain stable after >3 MiB growth pushes clear outside window"
                );
            }

            // Split `/reset`: sync between command and confirmation.
            let fail_then_reset_cmd = format!(
                "\n#### fail before reset  \n\n\
                 <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n\
                 Reasoning cut off before reset...\n\
                 {ending_record}\n\
                 #### /reset  \n"
            );
            std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(), fail_then_reset_cmd.as_bytes())
                .unwrap();
            let _ = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            std::io::Write::write_all(
                &mut fs::OpenOptions::new().append(true).open(&err_log).unwrap(),
                b"> All files dropped and chat history cleared.  \n",
            )
            .unwrap();
            let e4 = s_err.scan_aider_procs(std::slice::from_ref(&proc_e));
            let h4 = s_err.history(&e4[0]).unwrap().unwrap();
            assert_ne!(h4.source, h3.source, "{label}: split `/reset` must change source again");
            assert!(h4.messages.is_empty(), "{label}: split `/reset` must start an empty conversation");
        }

        // B2: Cold file where `#### /clear  \n` ends the first 256 KiB indexing chunk and
        // `> All chat history cleared.  \n` starts the second 256 KiB chunk (no preceding error
        // notice). Cold index must still capture the clear boundary.
        let chunk_log = dir.join("chunk-split-clear.md");
        let mut chunk_content = format!(
            "# aider chat started at {stamp}\n\n\
             #### pre-clear  \n\n\
             <thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n"
        );
        let cmd_suffix = "\n#### /clear  \n";
        let target_chunk = 256 * 1024;
        while chunk_content.len() + cmd_suffix.len() + 64 < target_chunk {
            chunk_content.push_str("padding reasoning line to align clear command at 256 KiB end.\n");
        }
        let rem = target_chunk.saturating_sub(chunk_content.len() + cmd_suffix.len());
        if rem > 1 {
            chunk_content.push_str(&"x".repeat(rem - 1));
            chunk_content.push('\n');
        }
        chunk_content.push_str(cmd_suffix);
        assert!(chunk_content.len() <= target_chunk && chunk_content.len() + 30 > target_chunk);
        chunk_content.push_str("> All chat history cleared.  \n");
        fs::write(&chunk_log, &chunk_content).unwrap();
        let mut cold_idx = aider::AiderLogIndex::new();
        assert!(cold_idx.sync(&chunk_log));
        assert!(
            cold_idx.boundary_offset().unwrap() > 200_000,
            "cold index must capture `/clear` when command and confirmation straddle a 256 KiB chunk"
        );
        assert!(aider::history_indexed(&mut cold_idx, &chunk_log).unwrap().chat.messages.is_empty());
    }

    // B4c2: Interrupted thinking containing an ordinary closing tag (`</widget>`) in its own paragraph
    // must NOT manufacture a finished Waiting answer.
    let interrupted_widget = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### build widget  \n\n",
        ">  \n",
        "> ^C again to exit  \n\n",
        "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "Considering layout:\n\n",
        "</widget>\n\n",
        "Still thinking...\n",
    );
    fs::write(&log, interrupted_widget).unwrap();
    let st = aider::parse(&log, 610);
    assert_eq!(st.state, Some(State::Idle), "</widget> inside interrupted thinking must not produce Waiting");
    assert_eq!(st.last_message, None);
    assert_eq!(aider::history(&log).unwrap().messages.len(), 1);

    // B4e: Record-shaped lines (`>  ` blank blockquote, `> error handling  `, `#### fake prompt  `,
    // and a sample `#### /clear  \n> All chat history cleared.  `) inside default streamed reasoning
    // must NOT split the block, reset the conversation, end reasoning early, or leak thinking
    // — including when an earlier partial read ends before the genuine closer arrives.
    let reasoning_prefix = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### design api  \n\n",
        "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "First thought.\n\n",
        ">  \n\n",
        "> error handling  \n\n",
        "#### fake prompt  \n\n",
        "More reasoning before closer.\n",
    );
    let reasoning_closer = "\n</thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\nClean final answer.\n";
    fs::write(&log, reasoning_prefix).unwrap();
    let mut partial_idx = aider::AiderLogIndex::new();
    let st_partial = aider::parse_meta_indexed(&mut partial_idx, &log, 619).unwrap().status;
    assert_eq!(st_partial.state, Some(State::Working), "partial thinking with `> error handling  ` before closer must stay Working");
    assert_eq!(st_partial.last_message, None, "partial thinking before closer must keep reasoning hidden");
    std::io::Write::write_all(&mut fs::OpenOptions::new().append(true).open(&log).unwrap(), reasoning_closer.as_bytes()).unwrap();
    let st_done = aider::parse_meta_indexed(&mut partial_idx, &log, 620).unwrap().status;
    assert_eq!(st_done.state, Some(State::Waiting));
    assert_eq!(st_done.last_message.as_deref(), Some("Clean final answer."));
    let st = aider::parse(&log, 620);
    assert_eq!(st.state, Some(State::Waiting));
    assert_eq!(st.last_message.as_deref(), Some("Clean final answer."));
    let hist = aider::history(&log).unwrap();
    assert_eq!(hist.messages.len(), 2, "prompt-shaped line inside reasoning must not create a user message");
    assert_eq!(hist.messages[0].text, "design api");
    assert_eq!(hist.messages[1].text, "Clean final answer.");

    // B2: Completed reasoning containing a sample `/clear` command AND confirmation before the
    // genuine closer must neither reset the conversation nor expose the remaining reasoning.
    let reasoning_with_sample_clear = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### explain clear  \n\n",
        "<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "Example of clearing:\n\n",
        "#### /clear  \n",
        "> All chat history cleared.  \n\n",
        "Remaining secret reasoning.\n\n",
        "</thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>\n\n",
        "Use `/clear` to reset chat history.\n",
    );
    fs::write(&log, reasoning_with_sample_clear).unwrap();
    let mut sample_clear_idx = aider::AiderLogIndex::new();
    let st_sc = aider::parse_meta_indexed(&mut sample_clear_idx, &log, 625).unwrap();
    assert_eq!(st_sc.status.state, Some(State::Waiting));
    assert_eq!(st_sc.status.last_message.as_deref(), Some("Use `/clear` to reset chat history."));
    assert_eq!(sample_clear_idx.boundary_offset(), Some(0), "sample `/clear` inside completed reasoning must not move boundary");
    let hist_sc = aider::history_indexed(&mut sample_clear_idx, &log).unwrap();
    assert_eq!(hist_sc.chat.messages.len(), 2);
    assert_eq!(hist_sc.chat.messages[0].text, "explain clear");
    assert_eq!(hist_sc.chat.messages[1].text, "Use `/clear` to reset chat history.");

    // B4f: Leading inline `<think>draft</think>` with NO whitespace after `<think>` followed by answer.
    let inline_no_space =
        concat!("# aider chat started at 2026-12-25 10:00:00\n\n", "#### quick q  \n\n", "<think>draft</think>Inline final answer.\n",);
    fs::write(&log, inline_no_space).unwrap();
    let st = aider::parse(&log, 630);
    assert_eq!(st.state, Some(State::Waiting));
    assert_eq!(st.last_message.as_deref(), Some("Inline final answer."));
    assert_eq!(aider::history(&log).unwrap().messages[1].text, "Inline final answer.");

    // B4d: Ordinary Markdown mentioning literal reasoning tags is preserved untouched.
    let literal_tags = concat!(
        "# aider chat started at 2026-12-25 10:00:00\n\n",
        "#### how do tags work  \n\n",
        "Aider wraps reasoning in `<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>` or `<think>` tags.\n",
    );
    fs::write(&log, literal_tags).unwrap();
    let st = aider::parse(&log, 700);
    assert_eq!(st.state, Some(State::Waiting));
    assert!(st.last_message.as_deref().unwrap().contains("<thinking-content-7bbeb8e1441453ad999a0bbba8a46d4b>"));
    assert!(st.last_message.as_deref().unwrap().contains("<think>"));
}

#[test]
fn aider_incremental_reads_tz_dst_and_clear_stability() {
    use crate::readers::aider;
    use std::io::Write;
    let dir = temp_dir("aider-inc-b1-b3");
    let now_secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let fmt_local = |epoch: u64| {
        use chrono::TimeZone;
        chrono::Local.timestamp_opt(epoch as i64, 0).single().unwrap().format("%Y-%m-%d %H:%M:%S").to_string()
    };
    let mk_proc = |pid: u32, start: u64, log_path: &std::path::Path| crate::procs::Proc {
        pid,
        ppid: Some(1),
        start_time: start,
        start_ms: start * 1000,
        name: "aider".into(),
        exe: None,
        cmd: vec!["aider".into(), "--chat-history-file".into(), log_path.to_string_lossy().into_owned()],
        cwd: Some(dir.clone()),
        tty: None,
    };

    // B1: Instrumented test — cold read reads the 3+ MiB prefix once; subsequent small appends read
    // ONLY the appended bytes, and an already-contested process skips parsing completely.
    let big_log = dir.join("big.md");
    let pad = format!("{}\n", "p".repeat(100)).repeat((crate::history::TAIL_BYTES as usize + 64 * 1024) / 101);
    let initial = format!("# aider chat started at {}\n\n#### init  \n\n{pad}\n", fmt_local(now_secs));
    fs::write(&big_log, &initial).unwrap();
    let proc_inc = mk_proc(901, now_secs, &big_log);
    let mut scan = scanner::Scanner::new();
    let a1 = scan.scan_aider_procs(std::slice::from_ref(&proc_inc));
    assert_eq!(a1[0].state, State::Waiting);
    let (after_cold_idx, after_cold_state, _) = scan.aider_read_stats(&big_log);
    assert_eq!(after_cold_idx, initial.len() as u64, "cold read should stream the initial file once");
    assert!(after_cold_state <= 256 * 1024, "cold state_at read must be bounded by one 256 KiB checkpoint step");

    let mut total_appended = 0u64;
    for i in 1..=3 {
        let turn = format!("\n#### step {i}  \n\nReply {i}.\n");
        total_appended += turn.len() as u64;
        fs::OpenOptions::new().append(true).open(&big_log).unwrap().write_all(turn.as_bytes()).unwrap();
        let res = scan.scan_aider_procs(std::slice::from_ref(&proc_inc));
        assert_eq!(res[0].last_message.as_deref(), Some(format!("Reply {i}.").as_str()));
    }
    let (after_appends_idx, after_appends_state, _) = scan.aider_read_stats(&big_log);
    assert_eq!(
        after_appends_idx - after_cold_idx,
        total_appended,
        "successive small appends must read only the appended bytes, never the old prefix"
    );
    assert!(after_appends_state - after_cold_state <= 3 * 256 * 1024, "state_at across 3 appends must never replay the >3 MiB prefix");

    // Trigger contest by appending a new header; once contested, further appends must not be read.
    let extra_header = format!("\n# aider chat started at {}\n\n#### hijack  \n\nHijacked.\n", fmt_local(now_secs + 1));
    fs::OpenOptions::new().append(true).open(&big_log).unwrap().write_all(extra_header.as_bytes()).unwrap();
    let contested = scan.scan_aider_procs(std::slice::from_ref(&proc_inc));
    assert_eq!(contested[0].session_match, crate::model::SessionMatch::Ambiguous);
    let stats_when_contested = scan.aider_read_stats(&big_log);
    let more_noise = "\n#### ignored  \n\nShould not be parsed.\n";
    fs::OpenOptions::new().append(true).open(&big_log).unwrap().write_all(more_noise.as_bytes()).unwrap();
    let still_contested = scan.scan_aider_procs(std::slice::from_ref(&proc_inc));
    assert_eq!(still_contested[0].session_match, crate::model::SessionMatch::Ambiguous);
    assert_eq!(scan.aider_read_stats(&big_log), stats_when_contested, "already-contested process must skip parsing");

    // B2: Same-scanner replacement with a different conversation at the SAME header offset 0:
    // the previously live PID is invalidated (contested), and a new PID gets a distinct source.
    let rep_log = dir.join("replace-same-scanner.md");
    let t_orig = now_secs.saturating_sub(1);
    fs::write(&rep_log, format!("# aider chat started at {}\n\n#### orig  \n\nOrig.\n", fmt_local(t_orig))).unwrap();
    let proc_orig = mk_proc(902, t_orig, &rep_log);
    let mut scan_rep = scanner::Scanner::new();
    let r1 = scan_rep.scan_aider_procs(std::slice::from_ref(&proc_orig));
    assert_eq!(r1[0].last_message.as_deref(), Some("Orig."));
    let orig_src = scan_rep.history(&r1[0]).unwrap().unwrap().source.unwrap();
    // Replace file via atomic rename (new inode on Unix; distinct header timestamp even if Windows
    // NTFS creation_time falls in the same timer tick, first header still at offset 0).
    let rep_tmp = dir.join("replace-same-scanner.new");
    fs::write(&rep_tmp, format!("# aider chat started at {}\n\n#### replaced  \n\nReplaced.\n", fmt_local(now_secs))).unwrap();
    fs::rename(&rep_tmp, &rep_log).unwrap();
    let r2_same_pid = scan_rep.scan_aider_procs(std::slice::from_ref(&proc_orig));
    assert_eq!(
        r2_same_pid[0].session_match,
        crate::model::SessionMatch::Ambiguous,
        "replacing a file under a live PID must invalidate ownership even at header offset 0"
    );
    let proc_new_pid = mk_proc(903, now_secs, &rep_log);
    let r3_new_pid = scan_rep.scan_aider_procs(std::slice::from_ref(&proc_new_pid));
    assert_eq!(r3_new_pid[0].last_message.as_deref(), Some("Replaced."));
    let new_src = scan_rep.history(&r3_new_pid[0]).unwrap().unwrap().source.unwrap();
    assert_ne!(new_src, orig_src, "replacement file at offset 0 must have a distinct History::source");

    // B2: Same-scanner IN-PLACE rewrite (equal length AND slightly longer) with a different valid
    // session timestamp at offset 0 and changed mtime must invalidate the live owner instead of
    // publishing the replacement answer under the saved source/message IDs.
    let bump_mtime = |path: &std::path::Path, delta_secs: u64| {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        let next_t = std::time::SystemTime::now() + std::time::Duration::from_secs(delta_secs);
        f.set_modified(next_t).unwrap();
    };
    for (label, replacement_answer, pid) in [("equal-length", "Bravo.", 905u32), ("slightly-longer", "Bravo longer.", 906u32)] {
        let ip_log = dir.join(format!("inplace-{label}.md"));
        let t_a = now_secs.saturating_sub(2);
        let t_b = now_secs.saturating_sub(1);
        fs::write(&ip_log, format!("# aider chat started at {}\n\n#### mine  \n\nAlpha.\n", fmt_local(t_a))).unwrap();
        let proc_ip = mk_proc(pid, t_a, &ip_log);
        let mut scan_ip = scanner::Scanner::new();
        let s0 = scan_ip.scan_aider_procs(std::slice::from_ref(&proc_ip));
        assert_eq!(s0[0].last_message.as_deref(), Some("Alpha."));
        let h0 = scan_ip.history(&s0[0]).unwrap().unwrap();
        let saved_src = h0.source.clone().unwrap();
        let saved_ids: Vec<Option<String>> = h0.messages.iter().map(|m| m.id.clone()).collect();
        assert_eq!(saved_ids.len(), 2);
        assert!(saved_ids.iter().all(Option::is_some));

        // Rewrite the exact same file in place (same inode/file_id, same header offset 0, new mtime).
        fs::write(&ip_log, format!("# aider chat started at {}\n\n#### mine  \n\n{replacement_answer}\n", fmt_local(t_b))).unwrap();
        bump_mtime(&ip_log, 2);

        let s1 = scan_ip.scan_aider_procs(std::slice::from_ref(&proc_ip));
        assert_eq!(s1[0].session_match, crate::model::SessionMatch::Ambiguous, "{label} in-place rewrite must invalidate the live owner");
        assert_ne!(s1[0].last_message.as_deref(), Some(replacement_answer));
        if let Some(Ok(h1)) = scan_ip.history(&s1[0]) {
            assert_ne!(h1.source.as_deref(), Some(saved_src.as_str()), "{label} rewrite must not return under saved source");
        }
    }

    // B2: Removing the log for one scan and recreating it with another run's header while the
    // original PID stays live must NOT allow the original process to inherit the new run.
    let vanish_log = dir.join("vanish-and-recreate.md");
    let t_v1 = now_secs.saturating_sub(2);
    let t_v2 = now_secs.saturating_sub(1);
    fs::write(&vanish_log, format!("# aider chat started at {}\n\n#### orig  \n\nOriginal.\n", fmt_local(t_v1))).unwrap();
    let proc_v = mk_proc(907, t_v1, &vanish_log);
    let mut scan_v = scanner::Scanner::new();
    let v0 = scan_v.scan_aider_procs(std::slice::from_ref(&proc_v));
    assert_eq!(v0[0].last_message.as_deref(), Some("Original."));
    fs::remove_file(&vanish_log).unwrap();
    let v1 = scan_v.scan_aider_procs(std::slice::from_ref(&proc_v));
    assert_eq!(v1[0].state, State::Idle);
    fs::write(&vanish_log, format!("# aider chat started at {}\n\n#### other  \n\nOther run.\n", fmt_local(t_v2))).unwrap();
    let v2 = scan_v.scan_aider_procs(std::slice::from_ref(&proc_v));
    assert_eq!(
        v2[0].session_match,
        crate::model::SessionMatch::Ambiguous,
        "temporary file removal must not let a live process inherit a recreated run"
    );
    assert_ne!(v2[0].last_message.as_deref(), Some("Other run."));

    // B2: Empty file followed by first complete header, and a header split across two writes.
    let split_log = dir.join("empty-and-split.md");
    fs::write(&split_log, "").unwrap();
    let proc_split = mk_proc(904, now_secs, &split_log);
    let mut scan_split = scanner::Scanner::new();
    let sp0 = scan_split.scan_aider_procs(std::slice::from_ref(&proc_split));
    assert_eq!(sp0[0].state, State::Idle, "empty new file must stay Idle without locking headerless owner");
    assert!(scan_split.history(&sp0[0]).unwrap().unwrap().source.is_none());
    // Write first half of header (no trailing `\n`).
    fs::write(&split_log, "# aider chat started at ").unwrap();
    let sp1 = scan_split.scan_aider_procs(std::slice::from_ref(&proc_split));
    assert_eq!(sp1[0].state, State::Idle, "partial header line must be carried into next update");
    // Complete the split header + first turn.
    let rest_hdr = format!("{}\n\n#### hello  \n\nHi there.\n", fmt_local(now_secs));
    fs::OpenOptions::new().append(true).open(&split_log).unwrap().write_all(rest_hdr.as_bytes()).unwrap();
    let sp2 = scan_split.scan_aider_procs(std::slice::from_ref(&proc_split));
    assert_eq!(sp2[0].state, State::Waiting, "completed split header must establish ownership cleanly");
    assert_eq!(sp2[0].last_message.as_deref(), Some("Hi there."));

    // B2: Append between `sync()` and window reading must NOT leak unverified foreign session bytes.
    let race_log = dir.join("race-sync-window.md");
    fs::write(&race_log, format!("# aider chat started at {}\n\n#### mine  \n\nMy answer.\n", fmt_local(now_secs))).unwrap();
    let mut idx_race = aider::AiderLogIndex::new();
    assert!(idx_race.sync(&race_log));
    let foreign = format!("\n# aider chat started at {}\n\n#### foreign  \n\nForeign answer.\n", fmt_local(now_secs));
    fs::OpenOptions::new().append(true).open(&race_log).unwrap().write_all(foreign.as_bytes()).unwrap();
    let h_race = aider::history_after_sync(&mut idx_race, &race_log).unwrap();
    assert!(
        !h_race.chat.messages.iter().any(|m| m.text.contains("Foreign")),
        "bounded window read must stop at verified sync length and never leak post-sync appends"
    );
    assert_eq!(h_race.chat.messages.last().map(|m| m.text.as_str()), Some("My answer."));

    // B2: In-place rewrite between `sync()` and bounded window reading must withhold the read (`None`).
    let rewrite_race = dir.join("race-sync-rewrite.md");
    fs::write(&rewrite_race, format!("# aider chat started at {}\n\n#### mine  \n\nAlpha.\n", fmt_local(now_secs.saturating_sub(2))))
        .unwrap();
    let mut idx_rw = aider::AiderLogIndex::new();
    assert!(idx_rw.sync(&rewrite_race));
    fs::write(&rewrite_race, format!("# aider chat started at {}\n\n#### mine  \n\nBravo.\n", fmt_local(now_secs.saturating_sub(1))))
        .unwrap();
    assert!(
        aider::history_after_sync(&mut idx_rw, &rewrite_race).is_none(),
        "in-place rewrite between sync() and window read must withhold uncertain history"
    );

    // B2a: Short-gap one-off case — A starts at T, header at T+1, one-off at T+10, fresh scanner at T+12.
    let short_gap_log = dir.join("short-gap.md");
    let t0 = now_secs.saturating_sub(12);
    let short_gap_body = format!(
        "# aider chat started at {}\n\n#### main  \n\nMain reply.\n\n# aider chat started at {}\n\n#### oneshot  \n\nOne-shot reply.\n",
        fmt_local(t0 + 1),
        fmt_local(t0 + 10),
    );
    fs::write(&short_gap_log, &short_gap_body).unwrap();
    let mut fresh_short = scanner::Scanner::new();
    let proc_a = mk_proc(910, t0, &short_gap_log);
    let res_short = fresh_short.scan_aider_procs(std::slice::from_ref(&proc_a));
    assert_eq!(
        res_short[0].session_match,
        crate::model::SessionMatch::Ambiguous,
        "fresh scanner must mark A ambiguous when two headers were written after A started (10s gap)"
    );
    assert!(fresh_short.history(&res_short[0]).is_none());

    // B2b: Legitimate delayed startup — A starts at T, writes its sole header 90s later at T+90.
    let delayed_log = dir.join("delayed.md");
    let delayed_start = now_secs.saturating_sub(100);
    let delayed_body = format!("# aider chat started at {}\n\n#### slow boot  \n\nReady.\n", fmt_local(delayed_start + 90));
    fs::write(&delayed_log, &delayed_body).unwrap();
    let mut scan_delayed = scanner::Scanner::new();
    let proc_delayed = mk_proc(911, delayed_start, &delayed_log);
    let res_delayed = scan_delayed.scan_aider_procs(std::slice::from_ref(&proc_delayed));
    assert_eq!(res_delayed[0].state, State::Waiting, "legitimate 90s startup delay must not be contested");
    assert_eq!(res_delayed[0].last_message.as_deref(), Some("Ready."));

    // B2c: Different writer TZ (America/Los_Angeles, Asia/Kolkata) and unknown TZ format.
    {
        use chrono::TimeZone;
        let la_stamp =
            chrono_tz::America::Los_Angeles.timestamp_opt(now_secs as i64, 0).single().unwrap().format("%Y-%m-%d %H:%M:%S").to_string();
        let tz_log = dir.join("tz-la.md");
        fs::write(&tz_log, format!("# aider chat started at {la_stamp}\n\n#### west coast  \n\nLA reply.\n")).unwrap();
        let mut scan_tz = scanner::Scanner::new();
        scan_tz.set_aider_test_env(912, "America/Los_Angeles");
        let proc_tz = mk_proc(912, now_secs, &tz_log);
        let res_tz = scan_tz.scan_aider_procs(std::slice::from_ref(&proc_tz));
        assert_eq!(res_tz[0].state, State::Waiting, "writer with TZ=America/Los_Angeles must keep status");
        assert_eq!(res_tz[0].last_message.as_deref(), Some("LA reply."));

        // POSIX `UTC0` with 1 header (accepted) and 2 short-gap headers (ambiguous).
        let utc_stamp = chrono::DateTime::from_timestamp(now_secs as i64, 0).unwrap().format("%Y-%m-%d %H:%M:%S").to_string();
        let utc_log = dir.join("tz-utc0.md");
        fs::write(&utc_log, format!("# aider chat started at {utc_stamp}\n\n#### utc q  \n\nUTC reply.\n")).unwrap();
        let mut scan_utc = scanner::Scanner::new();
        scan_utc.set_aider_test_env(914, "UTC0");
        let proc_utc = mk_proc(914, now_secs, &utc_log);
        assert_eq!(scan_utc.scan_aider_procs(std::slice::from_ref(&proc_utc))[0].last_message.as_deref(), Some("UTC reply."));

        // Unknown/non-IANA TZ string: single recent session (even with older history) is accepted,
        // while 2 headers within the process's elapsed span (short-gap one-off) are marked Ambiguous.
        let mut scan_unk = scanner::Scanner::new();
        scan_unk.set_aider_test_env(913, "CUSTOM3ZONE");
        let proc_unk = mk_proc(913, now_secs, &tz_log);
        let res_unk = scan_unk.scan_aider_procs(std::slice::from_ref(&proc_unk));
        assert_eq!(res_unk[0].state, State::Waiting, "unknown TZ with 1 recent header must not falsely contest");

        let mut scan_unk_two = scanner::Scanner::new();
        scan_unk_two.set_aider_test_env(915, "CUSTOM3ZONE");
        let proc_unk_two = mk_proc(915, t0, &short_gap_log);
        let res_unk_two = scan_unk_two.scan_aider_procs(std::slice::from_ref(&proc_unk_two));
        assert_eq!(
            res_unk_two[0].session_match,
            crate::model::SessionMatch::Ambiguous,
            "unknown TZ with 2 plausible headers in short-gap span must be Ambiguous"
        );
        assert!(scan_unk_two.history(&res_unk_two[0]).is_none());
    }

    // B2d: Ambiguous DST fall-back local time (`2026-11-01 01:30:00` in America/New_York).
    {
        let ht = aider::header_instants("2026-11-01 01:30:00", Some("America/New_York"));
        let aider::HeaderTime::Instants(ref ts) = ht else { panic!("expected two DST instants") };
        assert_eq!(ts.len(), 2, "fall-back local time must produce two distinct instants");
        let edt_0130 = ts[0];
        let est_0130 = ts[1];
        assert_eq!(est_0130 - edt_0130, 3600);
        // Process started at 01:45 EDT (halfway between the two instants!), now = 01:46 EDT:
        // 01:30 EST is in the future so only 01:30 EDT is plausible, and 01:30 EDT < 01:45 EDT -> false!
        assert_eq!(aider::instant_at_or_after(&ht, (edt_0130 + 900) as u64, edt_0130 + 960), Some(false));
        // Process started at 01:25 EDT, now = 01:35 EDT -> 01:30 EDT >= 01:25 EDT -> true!
        assert_eq!(aider::instant_at_or_after(&ht, (edt_0130 - 300) as u64, edt_0130 + 300), Some(true));
    }

    // B3a: Interrupted Python code block -> `/clear` -> >3 MiB growth pushes clear out of window:
    // source MUST remain the post-clear source on BOTH existing scanner AND fresh scanner!
    let clear_grow_log = dir.join("clear-grow.md");
    let earlier_run = format!("# aider chat started at {}\n\n#### ancient  \n\nOld.\n\n", fmt_local(now_secs.saturating_sub(300)));
    let step1 = format!("{earlier_run}# aider chat started at {}\n\n> Aider v0.86.1  \n", fmt_local(now_secs));
    fs::write(&clear_grow_log, &step1).unwrap();
    let proc_cg = mk_proc(920, now_secs, &clear_grow_log);
    let mut scan_cg = scanner::Scanner::new();
    let a_cg1 = scan_cg.scan_aider_procs(std::slice::from_ref(&proc_cg));
    let src_initial = scan_cg.history(&a_cg1[0]).unwrap().unwrap().source.unwrap();

    // Step 2: prompt + Ctrl+C warning + partial answer ending inside an unclosed Python code block.
    let step2 =
        concat!("\n#### write code  \n\n", ">  \n", "> ^C again to exit  \n\n", "```python\n", "def partial():\n", "    return 1\n",);
    fs::OpenOptions::new().append(true).open(&clear_grow_log).unwrap().write_all(step2.as_bytes()).unwrap();

    // Step 3: `/clear` -> source changes and conversation starts empty.
    let step3 = "\n#### /clear  \n> All chat history cleared.  \n";
    fs::OpenOptions::new().append(true).open(&clear_grow_log).unwrap().write_all(step3.as_bytes()).unwrap();
    let a_cg3 = scan_cg.scan_aider_procs(std::slice::from_ref(&proc_cg));
    let h_cg3 = scan_cg.history(&a_cg3[0]).unwrap().unwrap();
    let src_after_clear = h_cg3.source.clone().unwrap();
    assert_ne!(src_after_clear, src_initial, "`/clear` after interrupted Python block must change source");
    assert!(h_cg3.messages.is_empty());

    // Step 4: Append >3 MiB of many short unfenced lines pushing clear & interrupted block outside window.
    let short_lines = format!("{}\n", "short line of text".repeat(4)).repeat((crate::history::TAIL_BYTES as usize + 64 * 1024) / 73);
    let big_unfenced = format!("\n#### after clear  \n\n{short_lines}\n#### final q  \n\nFinal answer.\n");
    fs::OpenOptions::new().append(true).open(&clear_grow_log).unwrap().write_all(big_unfenced.as_bytes()).unwrap();

    // Step 5: Both existing scanner AND fresh scanner MUST keep `src_after_clear`, and subsequent
    // small appends on the fresh scanner must NOT replay the >3 MiB prefix in `state_at`!
    let a_cg5 = scan_cg.scan_aider_procs(std::slice::from_ref(&proc_cg));
    let h_cg5 = scan_cg.history(&a_cg5[0]).unwrap().unwrap();
    assert_eq!(h_cg5.source.as_deref(), Some(src_after_clear.as_str()), "existing scanner must keep post-clear source");

    let mut fresh_cg = scanner::Scanner::new();
    let a_fresh_cg = fresh_cg.scan_aider_procs(std::slice::from_ref(&proc_cg));
    let h_fresh_cg = fresh_cg.history(&a_fresh_cg[0]).unwrap().unwrap();
    assert_eq!(h_fresh_cg.source.as_deref(), Some(src_after_clear.as_str()), "fresh scanner must keep post-clear source");
    let (fresh_idx_0, fresh_state_0, _) = fresh_cg.aider_read_stats(&clear_grow_log);
    assert!(fresh_state_0 <= 2 * 256 * 1024, "fresh scanner state_at must use committed checkpoints, not byte 0");
    for i in 1..=3 {
        let small = format!("\n#### follow {i}  \n\nFollow {i}.\n");
        fs::OpenOptions::new().append(true).open(&clear_grow_log).unwrap().write_all(small.as_bytes()).unwrap();
        let af = fresh_cg.scan_aider_procs(std::slice::from_ref(&proc_cg));
        let hf = fresh_cg.history(&af[0]).unwrap().unwrap();
        assert_eq!(hf.source.as_deref(), Some(src_after_clear.as_str()));
    }
    let (fresh_idx_1, fresh_state_1, _) = fresh_cg.aider_read_stats(&clear_grow_log);
    assert!(fresh_idx_1 - fresh_idx_0 < 1024, "fresh scanner subsequent appends must read only appended bytes");
    assert!(
        fresh_state_1 - fresh_state_0 <= 6 * 256 * 1024,
        "fresh scanner state_at on subsequent appends must stay bounded to <=256 KiB per window read"
    );

    // B3b: Interrupted restart followed by a later interrupted reply with a bare opening ` ``` ` fence
    // must NOT invalidate the previously accepted header.
    let bare_fence_log = dir.join("bare-fence.md");
    let bf1 = format!(
        "# aider chat started at {}\n\n#### write foo  \n\n>  \n> ^C again to exit  \n\n```python\ndef foo():\n    return 1\n\n# aider chat started at {}\n\n> Aider v0.86.1  \n",
        fmt_local(now_secs.saturating_sub(60)),
        fmt_local(now_secs),
    );
    fs::write(&bare_fence_log, &bf1).unwrap();
    let proc_bf = mk_proc(921, now_secs, &bare_fence_log);
    let mut scan_bf = scanner::Scanner::new();
    let a_bf1 = scan_bf.scan_aider_procs(std::slice::from_ref(&proc_bf));
    assert_eq!(a_bf1[0].state, State::Idle);
    let initial_sid = a_bf1[0].session_id.clone();

    let bf2 = "\n#### second q  \n\n>  \n> ^C again to exit  \n\n```\nbare interrupted code\n";
    fs::OpenOptions::new().append(true).open(&bare_fence_log).unwrap().write_all(bf2.as_bytes()).unwrap();
    let a_bf2 = scan_bf.scan_aider_procs(std::slice::from_ref(&proc_bf));
    assert_ne!(a_bf2[0].session_match, crate::model::SessionMatch::Ambiguous, "later bare fence must not invalidate earlier header");
    assert_eq!(a_bf2[0].session_id, initial_sid);

    // Cold read of the same file must also keep the second header.
    let mut scan_bf_cold = scanner::Scanner::new();
    let a_bf_cold = scan_bf_cold.scan_aider_procs(std::slice::from_ref(&proc_bf));
    assert_eq!(a_bf_cold[0].session_id, initial_sid);

    // B3c / N3: Fenced example genuinely LONGER than 3 MiB (many short lines) so the 3 MiB read
    // window starts INSIDE the open fence: fake prompt stays inside fence and fragment ID != aider-0.
    let span_log = dir.join("span-fence.md");
    let fence_lines =
        format!("{}\n", "fenced sample content line".repeat(3)).repeat((crate::history::TAIL_BYTES as usize + 128 * 1024) / 79);
    let span_body = format!(
        "# aider chat started at {}\n\n#### show big fence  \n\n```markdown\n{fence_lines}\n#### fake inside fence  \n```\n\n#### real tail  \n\nReal answer.\n",
        fmt_local(now_secs),
    );
    fs::write(&span_log, &span_body).unwrap();
    let h_span = aider::history(&span_log).unwrap();
    assert!(
        !h_span.messages.iter().any(|m| m.text == "fake inside fence"),
        "prompt-shaped line inside a fence spanning the window start must not become a user message"
    );
    assert!(
        !h_span.messages.iter().any(|m| m.id.as_deref() == Some("aider-0")),
        "mid-fence surviving assistant fragment must have a real byte-offset ID, never aider-0"
    );
    assert_eq!(h_span.messages.last().map(|m| m.text.as_str()), Some("Real answer."));
}

#[test]
fn npm_errors_say_what_went_wrong_not_where_the_log_is() {
    let refused = "npm error code ECONNREFUSED\nnpm error FetchError: request to http://127.0.0.1:9/-/ping failed, reason: connect ECONNREFUSED 127.0.0.1:9\nnpm error     at x\nnpm error A complete log of this run can be found in: /x.log\n";
    assert_eq!(crate::harness::npm_reason(refused), "connect ECONNREFUSED 127.0.0.1:9");
    assert_eq!(crate::harness::npm_reason("npm error code E404\nnpm error 404 Not Found\nnpm error A complete log\n"), "E404");
    assert_eq!(crate::harness::npm_reason(""), "no details");
}

/// Copilot's event envelope, as its shipped `session-events.schema.json` pins it.
fn copilot_ev(n: u64, typ: &str, data: serde_json::Value) -> String {
    serde_json::json!({
        "id": format!("00000000-0000-4000-8000-{n:012}"),
        "timestamp": format!("2026-11-12T10:00:{n:02}.000Z"),
        "parentId": if n == 0 { serde_json::Value::Null } else { format!("00000000-0000-4000-8000-{:012}", n - 1).into() },
        "type": typ,
        "data": data,
    })
    .to_string()
}

fn copilot_session(dir: &std::path::Path, id: &str, workspace: &str) -> PathBuf {
    let session = dir.join("session-state").join(id);
    fs::create_dir_all(&session).unwrap();
    fs::write(session.join("workspace.yaml"), workspace).unwrap();
    session.join("events.jsonl")
}

/// The normal lifecycle, as 1.0.110 writes it: a tools round ends mid-turn (even with
/// narration and completed tools), an approval waits in its actual position, and only a
/// round with no tools finishes with the reply.
#[test]
fn copilot_sessions_give_state_question_and_history() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-session");
    let cwd = dir.join("proj");
    fs::create_dir_all(&cwd).unwrap();
    let log = copilot_session(&dir, "s1", &format!("id: s1\ncwd: {}\nupdated_at: 2026-11-12T10:00:00.000Z\n", cwd.display()));
    let at = |n: u64| crate::model::epoch_ms(&format!("2026-11-12T10:00:{n:02}.000Z")).unwrap();
    let mut events = vec![
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s1"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "refactor the parser\nplease"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(
            3,
            "assistant.message",
            serde_json::json!({"messageId": "m1", "content": "", "toolRequests": [{"toolCallId": "c1", "name": "bash", "arguments": {"command": "ls"}}]}),
        ),
        copilot_ev(4, "tool.execution_start", serde_json::json!({"toolCallId": "c1", "toolName": "bash"})),
    ];
    let write = |events: &[String]| fs::write(&log, events.join("\n") + "\n").unwrap();
    write(&events);
    // A tool call is open: working.
    let s = copilot::parse(&log, 0);
    assert_eq!(s.state, Some(State::Working));
    assert_eq!((s.title.as_deref(), s.session_id.as_deref(), s.since), (Some("refactor the parser"), Some("s1"), Some(at(4))));

    // The approval waits where the CLI puts it: after the tool starts, before it completes.
    events.push(copilot_ev(
        5,
        "permission.requested",
        serde_json::json!({"requestId": "r1", "permissionRequest": {"kind": "shell", "toolCallId": "c1", "fullCommandText": "rm -rf /tmp/x"}}),
    ));
    write(&events);
    let s = copilot::parse(&log, 0);
    assert_eq!(s.state, Some(State::NeedsInput));
    assert_eq!(s.question.as_deref(), Some("Allow rm -rf /tmp/x?"));
    assert_eq!((s.question_kind, s.since), (Some(QuestionKind::Other), Some(at(5))));

    // Subagent traffic and future event types are not the conversation.
    events.push(
        serde_json::json!({"id": "sub-1", "timestamp": "2026-11-12T10:00:06.000Z", "parentId": null,
            "type": "assistant.message", "agentId": "sub1", "data": {"messageId": "sm1", "content": "subagent reply"}})
        .to_string(),
    );
    events.push(copilot_ev(6, "session.holo_deck", serde_json::json!({"on": true})));
    events.push(copilot_ev(7, "permission.completed", serde_json::json!({"requestId": "r1", "result": {"kind": "approved"}})));
    events.push(copilot_ev(8, "tool.execution_complete", serde_json::json!({"toolCallId": "c1", "success": true})));
    write(&events);
    // Approved and done, but the round goes on: still working.
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Working), None));

    // Narration plus completed tools plus the round's end is still mid-task: the round
    // asked for tools, so it isn't the final answer.
    events.push(copilot_ev(9, "assistant.message", serde_json::json!({"messageId": "m2", "content": "Let me look."})));
    events.push(copilot_ev(10, "assistant.turn_end", serde_json::json!({"turnId": "0"})));
    write(&events);
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Working), None));

    events.push(copilot_ev(11, "assistant.turn_start", serde_json::json!({"turnId": "1"})));
    events.push(copilot_ev(12, "assistant.message", serde_json::json!({"messageId": "m3", "content": "Done."})));
    events.push(copilot_ev(13, "assistant.turn_end", serde_json::json!({"turnId": "1"})));
    write(&events);
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref(), s.since), (Some(State::Waiting), Some("Done."), Some(at(13))));

    events.push(copilot_ev(14, "user.message", serde_json::json!({"content": "thanks"})));
    write(&events);
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Working), None));

    let h = copilot::history(&log).unwrap();
    assert!(h.whole);
    let roles: Vec<_> = h.messages.iter().map(|m| (format!("{:?}", m.role), m.text.as_str())).collect();
    assert_eq!(
        roles,
        [
            ("User".into(), "refactor the parser\nplease"),
            ("Tool".into(), "bash · ls"),
            ("Agent".into(), "Let me look."),
            ("Agent".into(), "Done."),
            ("User".into(), "thanks")
        ]
    );
}

#[test]
fn copilot_matches_by_in_use_marker_then_folder() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-match");
    let cwd = dir.join("proj");
    let other = dir.join("other");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&other).unwrap();
    let live = copilot_session(&dir, "live", &format!("id: live\ncwd: {}\n", cwd.display()));
    fs::write(&live, copilot_ev(0, "session.start", serde_json::json!({"sessionId": "live"})) + "\n").unwrap();
    let marker = live.parent().unwrap().join("inuse.4242.hold");
    fs::write(&marker, "").unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();

    // One marker, held open: exact.
    assert_eq!(copilot::session_for_pid_in(&dir, 4242, now - 60, std::slice::from_ref(&marker)).as_deref(), Some(live.as_path()));
    // One marker, not held open: a stale leftover, not this process.
    assert_eq!(copilot::session_for_pid_in(&dir, 4242, now - 60, &[dir.join("elsewhere")]), None);
    // Where open files can't be read, the marker must not predate the process.
    assert_eq!(copilot::session_for_pid_in(&dir, 4242, now - 60, &[]).as_deref(), Some(live.as_path()));
    assert_eq!(copilot::session_for_pid_in(&dir, 4242, now + 3600, &[]), None, "marker predates the process: stale");
    assert_eq!(copilot::session_for_pid_in(&dir, 4242, 0, &[]).as_deref(), Some(live.as_path()));
    assert_eq!(copilot::session_for_pid_in(&dir, 9999, 0, &[]), None);
    assert_eq!(copilot::session_for_pid_in(&dir.join("missing"), 4242, 0, &[]), None);

    // A marker without a log names a session before its first write (`/clear`).
    let bare = dir.join("session-state").join("bare");
    fs::create_dir_all(&bare).unwrap();
    fs::write(bare.join("inuse.5555.hold"), "").unwrap();
    assert_eq!(copilot::session_for_pid_in(&dir, 5555, 0, &[]).as_deref(), Some(bare.join("events.jsonl").as_path()));

    // Two sessions claim the pid (a crash leftover plus a live one after a pid reuse):
    // not an exact ownership, never the newest log.
    fs::write(live.parent().unwrap().join("inuse.7777.hold"), "").unwrap();
    fs::write(bare.join("inuse.7777.hold"), "").unwrap();
    assert_eq!(copilot::session_for_pid_in(&dir, 7777, 0, &[]), None, "several matches are ambiguous");

    // Without the marker, the newest session for the folder since the process started.
    assert_eq!(copilot::session_file_in(&dir, &cwd, 0).as_deref(), Some(live.as_path()));
    assert_eq!(copilot::session_file_in(&dir, &other, 0), None, "no session for this folder");
    assert_eq!(copilot::session_file_in(&dir, &cwd, now + 3600), None, "the session predates the process");
    assert_eq!(copilot::session_file_in(&dir.join("missing"), &cwd, 0), None);
}

#[test]
fn copilot_scanner_and_history_keep_each_conversation_with_its_owner() {
    use crate::model::SessionMatch;
    let dir = temp_dir("copilot-ownership");
    let cwd = dir.join("proj");
    fs::create_dir_all(&cwd).unwrap();
    let home_str = dir.to_string_lossy().into_owned();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let started = now.saturating_sub(60);

    let live = copilot_session(&dir, "live", &format!("id: live\ncwd: {}\n", cwd.display()));
    fs::write(
        &live,
        format!(
            "{}\n{}\n{}\n{}\n",
            copilot_ev(0, "session.start", serde_json::json!({"sessionId": "live"})),
            copilot_ev(1, "user.message", serde_json::json!({"content": "hello live"})),
            copilot_ev(2, "assistant.message", serde_json::json!({"content": "reply from live"})),
            copilot_ev(3, "assistant.turn_end", serde_json::json!({})),
        ),
    )
    .unwrap();
    fs::write(live.parent().unwrap().join("inuse.4242.hold"), "").unwrap();

    // PID 7777 has duplicate markers (cannot resolve exact); PID 8888 has no marker at all.
    let bare = dir.join("session-state").join("bare");
    fs::create_dir_all(&bare).unwrap();
    fs::write(live.parent().unwrap().join("inuse.7777.hold"), "").unwrap();
    fs::write(bare.join("inuse.7777.hold"), "").unwrap();

    let scan_copilot = |s: &mut scanner::Scanner, pids: &[u32]| -> Vec<Agent> {
        let inputs: Vec<_> = pids
            .iter()
            .map(|&pid| {
                let home = match pid {
                    9999 => "..", // Same home as 4242 via proj/..
                    6666 => ".",  // Independent home under proj
                    _ => home_str.as_str(),
                };
                scanner::CopilotScanInput { pid, child: None, cwd: Some(&cwd), start_time: started, copilot_home: Some(home) }
            })
            .collect();
        s.resolve_copilot_matches(&inputs);
        let mut out: Vec<Agent> = pids
            .iter()
            .map(|&pid| {
                let (status, session_match) = s.copilot_status(pid, Some(&cwd));
                let status = status.unwrap_or_default();
                let mut a = agent_for(pid, started, None);
                a.id = format!("copilot:{pid}:{started}");
                a.kind = Kind::Copilot;
                a.cwd = Some(cwd.to_string_lossy().into_owned());
                a.state = status.state.unwrap_or(State::Unknown);
                a.last_message = status.last_message;
                a.session_id = status.session_id;
                a.session_match = session_match;
                a
            })
            .collect();
        scanner::hide_ambiguous(&mut out);
        out
    };

    // Exact owner + second process with duplicate or missing markers, in EITHER scan order:
    // only the exact owner shows `live`; the second process is withheld as ambiguous.
    for other_pid in [7777, 8888, 9999] {
        for order in [[4242, other_pid], [other_pid, 4242]] {
            let mut s = scanner::Scanner::new();
            let agents = scan_copilot(&mut s, &order);
            let owner = agents.iter().find(|a| a.pid == 4242).unwrap();
            let other = agents.iter().find(|a| a.pid == other_pid).unwrap();
            assert_eq!(owner.session_match, SessionMatch::Exact, "order {order:?}");
            assert_eq!(owner.state, State::Waiting, "order {order:?}");
            assert_eq!(owner.last_message.as_deref(), Some("reply from live"), "order {order:?}");
            let h = s.history(owner).unwrap().unwrap();
            assert_eq!(h.messages.len(), 2, "owner history should contain live conversation");

            assert_eq!(other.session_match, SessionMatch::Ambiguous, "order {order:?}");
            assert_eq!(other.state, State::Unknown, "order {order:?}");
            assert_eq!(other.last_message, None, "order {order:?}");
            assert!(s.history(other).is_none(), "ambiguous card must not show owner's history");
        }
    }

    let independent = copilot_session(&cwd, "live", &format!("id: live\ncwd: {}\n", cwd.display()));
    fs::write(independent, copilot_ev(0, "user.message", serde_json::json!({"content": "other home"})) + "\n").unwrap();
    let mut s = scanner::Scanner::new();
    let pair = scan_copilot(&mut s, &[4242, 6666]);
    assert_eq!(pair[1].session_match, SessionMatch::Guessed);
    assert_eq!(s.history(&pair[1]).unwrap().unwrap().messages[0].text, "other home");

    // Two distinct exact matches in the same folder both keep their own conversations.
    let second = copilot_session(&dir, "second", &format!("id: second\ncwd: {}\n", cwd.display()));
    fs::write(
        &second,
        format!(
            "{}\n{}\n{}\n{}\n",
            copilot_ev(0, "session.start", serde_json::json!({"sessionId": "second"})),
            copilot_ev(1, "user.message", serde_json::json!({"content": "hello second"})),
            copilot_ev(2, "assistant.message", serde_json::json!({"content": "reply from second"})),
            copilot_ev(3, "assistant.turn_end", serde_json::json!({})),
        ),
    )
    .unwrap();
    fs::write(second.parent().unwrap().join("inuse.5555.hold"), "").unwrap();
    {
        let mut s = scanner::Scanner::new();
        let agents = scan_copilot(&mut s, &[4242, 5555]);
        let a1 = agents.iter().find(|a| a.pid == 4242).unwrap();
        let a2 = agents.iter().find(|a| a.pid == 5555).unwrap();
        assert_eq!((a1.session_match, a1.last_message.as_deref()), (SessionMatch::Exact, Some("reply from live")));
        assert_eq!((a2.session_match, a2.last_message.as_deref()), (SessionMatch::Exact, Some("reply from second")));
        assert_eq!(s.history(a1).unwrap().unwrap().messages[1].text, "reply from live");
        assert_eq!(s.history(a2).unwrap().unwrap().messages[1].text, "reply from second");
    }

    // Removing a marker between scan and history while an unrelated recent log exists must not
    // jump to the unrelated log; moving the marker to a fresh session with no log yet recovers
    // cleanly without cross-session history.
    {
        let mut s = scanner::Scanner::new();
        let agents = scan_copilot(&mut s, &[4242]);
        let owner = &agents[0];
        assert_eq!(owner.session_match, SessionMatch::Exact);

        fs::remove_file(live.parent().unwrap().join("inuse.4242.hold")).unwrap();
        let unrelated = copilot_session(&dir, "unrelated", &format!("id: unrelated\ncwd: {}\n", cwd.display()));
        fs::write(
            &unrelated,
            format!(
                "{}\n{}\n",
                copilot_ev(0, "user.message", serde_json::json!({"content": "other prompt"})),
                copilot_ev(1, "assistant.message", serde_json::json!({"content": "unrelated reply"})),
            ),
        )
        .unwrap();
        // History still uses the scan's chosen log (`live`), never jumping to `unrelated`.
        let h = s.history(owner).unwrap().unwrap();
        assert_eq!(h.messages[1].text, "reply from live");

        // Move marker to a new session with no log yet (`/clear`), then scan again.
        let fresh = dir.join("session-state").join("fresh");
        fs::create_dir_all(&fresh).unwrap();
        fs::write(fresh.join("inuse.4242.hold"), "").unwrap();
        let agents = scan_copilot(&mut s, &[4242]);
        let owner = &agents[0];
        assert_eq!(owner.session_match, SessionMatch::Exact);
        assert_eq!(owner.state, State::Idle);
        assert_eq!(owner.session_id.as_deref(), Some("fresh"));
        assert!(s.history(owner).unwrap().unwrap().messages.is_empty(), "no cross-session history before first write");

        // Once the new session writes a message, history picks it up.
        fs::write(
            fresh.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                copilot_ev(0, "user.message", serde_json::json!({"content": "fresh prompt"})),
                copilot_ev(1, "assistant.message", serde_json::json!({"content": "fresh reply"})),
            ),
        )
        .unwrap();
        let h = s.history(owner).unwrap().unwrap();
        assert_eq!(h.messages.len(), 2);
        assert_eq!(h.messages[1].text, "fresh reply");
    }
}

/// A moved marker re-resolves on the next scan (`/clear` switches sessions); an absence
/// caches briefly, like Codex's.
#[test]
fn copilot_marker_answers_revalidate_on_the_next_scan() {
    let dir = temp_dir("copilot-revalidate");
    let first = copilot_session(&dir, "first", "id: first\ncwd: /tmp\n");
    fs::write(&first, copilot_ev(0, "session.start", serde_json::json!({"sessionId": "first"})) + "\n").unwrap();
    fs::write(first.parent().unwrap().join("inuse.4242.hold"), "").unwrap();
    let mut t = crate::transcripts::Transcripts::default();
    // `open_files` of a test pid is empty, so the filename match decides.
    assert_eq!(t.copilot_path_for_pid(&dir, 4242, 0).as_deref(), Some(first.as_path()));
    // `/clear` moves the marker to a session with no log yet.
    fs::remove_file(first.parent().unwrap().join("inuse.4242.hold")).unwrap();
    let second = dir.join("session-state").join("second");
    fs::create_dir_all(&second).unwrap();
    fs::write(second.join("inuse.4242.hold"), "").unwrap();
    assert_eq!(t.copilot_path_for_pid(&dir, 4242, 0).as_deref(), Some(second.join("events.jsonl").as_path()));
    // An exit removes it: gone on the next scan, and absences stick briefly.
    fs::remove_file(second.join("inuse.4242.hold")).unwrap();
    assert_eq!(t.copilot_path_for_pid(&dir, 4242, 0), None);
    fs::write(second.join("inuse.4242.hold"), "").unwrap();
    assert_eq!(t.copilot_path_for_pid(&dir, 4242, 0), None, "absences cache briefly");
}

#[test]
fn copilot_tolerates_unknown_events_torn_tails_and_empty_logs() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-unknown");
    let log = copilot_session(&dir, "s9", "id: s9\n");
    // Only future event types: unknown, never misread — but still this session.
    fs::write(&log, copilot_ev(0, "session.holo_deck", serde_json::json!({"on": true})) + "\n").unwrap();
    let s = copilot::parse(&log, 7);
    assert_eq!((s.state, s.session_id.as_deref(), s.since), (Some(State::Unknown), Some("s9"), Some(7)));
    // A killed writer's torn final line keeps its prefix.
    fs::write(&log, copilot_ev(1, "user.message", serde_json::json!({"content": "hi"})) + "\n{\"torn\": ").unwrap();
    assert_eq!(copilot::parse(&log, 0).state, Some(State::Working));
    // Nothing written yet: opened but idle, still this session.
    fs::write(&log, "").unwrap();
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.session_id.as_deref()), (Some(State::Idle), Some("s9")));
    // A session that only started is idle.
    fs::write(&log, copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s9"})) + "\n").unwrap();
    assert_eq!(copilot::parse(&log, 0).state, Some(State::Idle));
    // A marker with no log yet (`/clear` before its first write) reads the same way.
    let fresh = dir.join("session-state").join("fresh");
    fs::create_dir_all(&fresh).unwrap();
    let s = copilot::parse(&fresh.join("events.jsonl"), 0);
    assert_eq!((s.state, s.session_id.as_deref()), (Some(State::Idle), Some("fresh")));
    assert!(copilot::history(&dir.join("session-state").join("s9").join("missing.jsonl")).is_none());
}

#[test]
fn copilot_reads_workspace_metadata_and_home_override() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-meta");
    let yaml = dir.join("workspace.yaml");
    fs::write(&yaml, "id: s1\ncwd: \"/tmp/my proj\"\nname: 'Fix the parser'\nupdated_at: 2026-11-12T10:00:00.000Z\n").unwrap();
    let ws = copilot::read_workspace(&yaml).unwrap();
    assert_eq!((ws.cwd.as_deref(), ws.name.as_deref()), (Some("/tmp/my proj"), Some("Fix the parser")));
    assert_eq!(ws.updated_secs, crate::model::epoch_ms("2026-11-12T10:00:00.000Z").unwrap() / 1000);
    assert!(copilot::read_workspace(&dir.join("missing.yaml")).is_none());

    // An indented key inside a block scalar must not overwrite a top-level one.
    fs::write(&yaml, "cwd: /top\nsummary: |\n  cwd: /indented\n  name: shadowed\n").unwrap();
    let ws = copilot::read_workspace(&yaml).unwrap();
    assert_eq!((ws.cwd.as_deref(), ws.name.as_deref()), (Some("/top"), None));

    // A named session takes its title from the name, not the first prompt.
    let log = copilot_session(&dir, "s1", "id: s1\ncwd: /tmp\nname: Fix the parser\n");
    fs::write(&log, copilot_ev(1, "user.message", serde_json::json!({"content": "do it"})) + "\n").unwrap();
    assert_eq!(copilot::parse(&log, 0).title.as_deref(), Some("Fix the parser"));

    // `$COPILOT_HOME` (from the agent's environment) replaces the whole path; a relative
    // one joins the agent's folder. No process-global environment changes to check that.
    assert_eq!(copilot::root_for_env(dir.join("proj").as_path(), Some(dir.to_str().unwrap())).as_path(), dir.as_path());
    assert_eq!(
        copilot::root_for_env(dir.join("proj").as_path(), Some(".copilot-rel")).as_path(),
        dir.join("proj").join(".copilot-rel").as_path()
    );
    assert_eq!(copilot::root_for_env(dir.as_path(), None), crate::transcripts::home().join(".copilot"));
}

/// A confirmed cancellation ends the turn with or without committed text, and the next
/// prompt recovers: open tools and pending approvals don't leak past the abort.
#[test]
fn copilot_abort_ends_the_turn_and_later_prompts_recover() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-abort");
    let with_text = copilot_session(&dir, "s1", "id: s1\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s1"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "write the essay"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(3, "assistant.message", serde_json::json!({"messageId": "m1", "content": "An essay in progress"})),
        copilot_ev(4, "assistant.turn_end", serde_json::json!({"turnId": "0"})),
        copilot_ev(5, "abort", serde_json::json!({})),
    ];
    fs::write(&with_text, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&with_text, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Idle), Some("An essay in progress")));

    // Without committed text: idle with nothing to show. An open tool and a pending
    // approval die with the turn either way.
    let bare = copilot_session(&dir, "s2", "id: s2\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s2"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "run it"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(
            3,
            "assistant.message",
            serde_json::json!({"messageId": "m1", "content": "", "toolRequests": [{"toolCallId": "c1", "name": "bash", "arguments": {}}]}),
        ),
        copilot_ev(4, "tool.execution_start", serde_json::json!({"toolCallId": "c1", "toolName": "bash"})),
        copilot_ev(
            5,
            "permission.requested",
            serde_json::json!({"requestId": "r1", "permissionRequest": {"kind": "shell", "toolCallId": "c1", "fullCommandText": "make"}}),
        ),
        copilot_ev(6, "assistant.turn_end", serde_json::json!({"turnId": "0"})),
        copilot_ev(7, "abort", serde_json::json!({})),
    ];
    fs::write(&bare, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&bare, 0);
    assert_eq!((s.state, s.last_message.as_deref(), s.question.as_deref()), (Some(State::Idle), None, None));

    // The next prompt starts a working turn that finishes normally.
    let mut events = events.to_vec();
    events.push(copilot_ev(8, "user.message", serde_json::json!({"content": "try again"})));
    fs::write(&bare, events.join("\n") + "\n").unwrap();
    assert_eq!(copilot::parse(&bare, 0).state, Some(State::Working));
    events.push(copilot_ev(9, "assistant.turn_start", serde_json::json!({"turnId": "1"})));
    events.push(copilot_ev(10, "assistant.message", serde_json::json!({"messageId": "m2", "content": "Recovered."})));
    events.push(copilot_ev(11, "assistant.turn_end", serde_json::json!({"turnId": "1"})));
    fs::write(&bare, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&bare, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Waiting), Some("Recovered.")));
}

/// A tool that never completes is dropped by the next model round: its results would have
/// fed that call, so anything still open is abandoned.
#[test]
fn copilot_orphan_tools_do_not_stick_past_the_next_round() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-orphan");
    let log = copilot_session(&dir, "s1", "id: s1\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s1"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "go"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(
            3,
            "assistant.message",
            serde_json::json!({"messageId": "m1", "content": "", "toolRequests": [{"toolCallId": "c1", "name": "bash", "arguments": {}}]}),
        ),
        copilot_ev(4, "tool.execution_start", serde_json::json!({"toolCallId": "c1", "toolName": "bash"})),
        // No completion ever arrives for c1.
        copilot_ev(5, "assistant.turn_end", serde_json::json!({"turnId": "0"})),
        copilot_ev(6, "assistant.turn_start", serde_json::json!({"turnId": "1"})),
        copilot_ev(7, "assistant.message", serde_json::json!({"messageId": "m2", "content": "All good."})),
        copilot_ev(8, "assistant.turn_end", serde_json::json!({"turnId": "1"})),
    ];
    fs::write(&log, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Waiting), Some("All good.")));
}

/// A cold resume abandons open tools and pending prompts; a resume that was still active
/// (or explicitly continues pending work) keeps them.
#[test]
fn copilot_cold_resume_abandons_and_continued_resume_keeps() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-resume");
    let cold = copilot_session(&dir, "cold", "id: cold\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "cold"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "go"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(3, "tool.execution_start", serde_json::json!({"toolCallId": "c1", "toolName": "bash"})),
        copilot_ev(
            4,
            "permission.requested",
            serde_json::json!({"requestId": "r1", "permissionRequest": {"kind": "shell", "toolCallId": "c1", "fullCommandText": "make"}}),
        ),
        copilot_ev(5, "session.shutdown", serde_json::json!({})),
        copilot_ev(6, "session.resume", serde_json::json!({"sessionWasActive": false})),
    ];
    fs::write(&cold, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&cold, 0);
    assert_eq!((s.state, s.question.as_deref()), (Some(State::Idle), None));

    let kept = copilot_session(&dir, "kept", "id: kept\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "kept"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "go"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(3, "tool.execution_start", serde_json::json!({"toolCallId": "c1", "toolName": "bash"})),
        copilot_ev(
            4,
            "permission.requested",
            serde_json::json!({"requestId": "r1", "permissionRequest": {"kind": "shell", "toolCallId": "c1", "fullCommandText": "make"}}),
        ),
        copilot_ev(5, "session.resume", serde_json::json!({"sessionWasActive": true})),
    ];
    fs::write(&kept, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&kept, 0);
    assert_eq!((s.state, s.question.as_deref()), (Some(State::NeedsInput), Some("Allow make?")));

    let continued = copilot_session(&dir, "continued", "id: continued\ncwd: /tmp\n");
    let mut events = events.to_vec();
    events[5] = copilot_ev(5, "session.resume", serde_json::json!({"sessionWasActive": false, "continuePendingWork": true}));
    fs::write(&continued, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&continued, 0);
    assert_eq!((s.state, s.question.as_deref()), (Some(State::NeedsInput), Some("Allow make?")));
}

/// An `ask_user` tool with no completion yet needs you; its question shows, answered in
/// the terminal, and clears on completion whether answered or cancelled. Without its
/// question text it stays an ordinary open tool.
#[test]
fn copilot_ask_user_needs_input_until_answered_or_cancelled() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-ask");
    let log = copilot_session(&dir, "s1", "id: s1\ncwd: /tmp\n");
    let at = |n: u64| crate::model::epoch_ms(&format!("2026-11-12T10:00:{n:02}.000Z")).unwrap();
    let mut events = vec![
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s1"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "pick for me"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(
            3,
            "assistant.message",
            serde_json::json!({"messageId": "m1", "content": "", "toolRequests": [{"toolCallId": "c1", "name": "ask_user", "arguments": {}}]}),
        ),
        copilot_ev(
            4,
            "tool.execution_start",
            serde_json::json!({"toolCallId": "c1", "toolName": "ask_user", "arguments": {"message": "Which color?", "requestedSchema": {}}}),
        ),
    ];
    fs::write(&log, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&log, 0);
    assert_eq!(s.state, Some(State::NeedsInput));
    assert_eq!(s.question.as_deref(), Some("Which color?"));
    assert_eq!((s.question_kind, s.since), (Some(QuestionKind::Other), Some(at(4))));

    events.push(copilot_ev(5, "human_response.recorded", serde_json::json!({})));
    events.push(copilot_ev(6, "tool.execution_complete", serde_json::json!({"toolCallId": "c1", "success": true})));
    events.push(copilot_ev(7, "assistant.turn_end", serde_json::json!({"turnId": "0"})));
    fs::write(&log, events.join("\n") + "\n").unwrap();
    // Answered, but the asking round isn't the final answer.
    assert_eq!(copilot::parse(&log, 0).state, Some(State::Working));
    events.push(copilot_ev(8, "assistant.turn_start", serde_json::json!({"turnId": "1"})));
    events.push(copilot_ev(9, "assistant.message", serde_json::json!({"messageId": "m2", "content": "Blue it is."})));
    events.push(copilot_ev(10, "assistant.turn_end", serde_json::json!({"turnId": "1"})));
    fs::write(&log, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Waiting), Some("Blue it is.")));

    // A cancelled question clears the same way.
    let cancel = copilot_session(&dir, "s2", "id: s2\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s2"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "pick for me"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(
            3,
            "assistant.message",
            serde_json::json!({"messageId": "m1", "content": "", "toolRequests": [{"toolCallId": "c9", "name": "ask_user", "arguments": {}}]}),
        ),
        copilot_ev(
            4,
            "tool.execution_start",
            serde_json::json!({"toolCallId": "c9", "toolName": "ask_user", "arguments": {"message": "Which number?", "requestedSchema": {}}}),
        ),
        copilot_ev(5, "human_response.recorded", serde_json::json!({})),
        copilot_ev(
            6,
            "tool.execution_complete",
            serde_json::json!({"toolCallId": "c9", "success": true, "result": {"content": "User cancelled the request."}}),
        ),
        copilot_ev(7, "assistant.turn_end", serde_json::json!({"turnId": "0"})),
        copilot_ev(8, "assistant.turn_start", serde_json::json!({"turnId": "1"})),
        copilot_ev(9, "assistant.message", serde_json::json!({"messageId": "m2", "content": "You cancelled the prompt."})),
        copilot_ev(10, "assistant.turn_end", serde_json::json!({"turnId": "1"})),
    ];
    fs::write(&cancel, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&cancel, 0);
    assert_eq!((s.state, s.question.as_deref()), (Some(State::Waiting), None));

    // Without its question text there is nothing to show: an ordinary open tool.
    let vague = copilot_session(&dir, "s3", "id: s3\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s3"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "pick for me"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(3, "tool.execution_start", serde_json::json!({"toolCallId": "c2", "toolName": "ask_user"})),
    ];
    fs::write(&vague, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&vague, 0);
    assert_eq!((s.state, s.question.as_deref()), (Some(State::Working), None));
}

/// A session error is not a terminal state on its own: retries aren't visible here, so
/// whatever follows decides.
#[test]
fn copilot_session_errors_do_not_end_the_turn() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-error");
    let log = copilot_session(&dir, "s1", "id: s1\ncwd: /tmp\n");
    let mut events = vec![
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s1"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "go"})),
        copilot_ev(2, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(3, "session.error", serde_json::json!({"message": "transient failure"})),
    ];
    fs::write(&log, events.join("\n") + "\n").unwrap();
    assert_eq!(copilot::parse(&log, 0).state, Some(State::Working));
    events.push(copilot_ev(4, "assistant.message", serde_json::json!({"messageId": "m1", "content": "Recovered."})));
    events.push(copilot_ev(5, "assistant.turn_end", serde_json::json!({"turnId": "0"})));
    fs::write(&log, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&log, 0);
    assert_eq!((s.state, s.last_message.as_deref()), (Some(State::Waiting), Some("Recovered.")));
}

/// Empty and memory-kept prompts are bookkeeping: never the title, never the chat.
#[test]
fn copilot_skips_empty_and_memory_prompts_for_title_and_chat() {
    use crate::readers::copilot;
    let dir = temp_dir("copilot-title");
    let log = copilot_session(&dir, "s1", "id: s1\ncwd: /tmp\n");
    let events = [
        copilot_ev(0, "session.start", serde_json::json!({"sessionId": "s1"})),
        copilot_ev(1, "user.message", serde_json::json!({"content": "", "source": "memory"})),
        copilot_ev(2, "user.message", serde_json::json!({"content": "   "})),
        copilot_ev(3, "user.message", serde_json::json!({"content": "do the thing"})),
        copilot_ev(4, "assistant.turn_start", serde_json::json!({"turnId": "0"})),
        copilot_ev(5, "assistant.message", serde_json::json!({"messageId": "m1", "content": "Doing it."})),
        copilot_ev(6, "assistant.turn_end", serde_json::json!({"turnId": "0"})),
    ];
    fs::write(&log, events.join("\n") + "\n").unwrap();
    let s = copilot::parse(&log, 0);
    assert_eq!(s.title.as_deref(), Some("do the thing"));
    let h = copilot::history(&log).unwrap();
    let texts: Vec<_> = h.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(texts, ["do the thing", "Doing it."]);
}

/// Native GitHub Copilot and the npm loader are agents; AWS's deploy tool and one-shot
/// helpers are not.
#[test]
fn classifies_copilot_launch_shapes() {
    // Native installs (install script, Homebrew, WinGet): bare is interactive.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/opt/homebrew/bin/copilot", "--resume=abc"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--allow-all"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "sessions"])), Some(Kind::Copilot));
    // The npm package's platform binary bears its origin in its path.
    assert_eq!(scanner::classify(&proc(&["/x/node_modules/@github/copilot-darwin-arm64/copilot"])), Some(Kind::Copilot));
    // npm launches: the linked bin and the loader itself.
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/.bin/copilot"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js"])), Some(Kind::Copilot));
    // AWS's deploy tool shares the name but none of the shape.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "svc", "logs"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "app", "show"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "env", "ls"])), None);
    // One-shot helpers aren't agents you can answer.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "init"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "app"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "version"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-p", "hi"])), None);
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "-p", "hi"])), None);
    // AWS takes options before its command; those stay rejected...
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--name=web", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--name", "web", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-nweb", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--unknown", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "run", "local"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "completion", "bash"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "help", "deploy"])), None);
    // An AWS option value can look like a GitHub management command.
    for args in [
        ["/usr/local/bin/copilot", "--app", "config", "deploy"],
        ["/usr/local/bin/copilot", "-a", "config", "deploy"],
        ["/usr/local/bin/copilot", "--profile", "sessions", "deploy"],
    ] {
        assert_eq!(scanner::classify(&proc(&args)), None);
    }
    // ...while GitHub's own option values that read as AWS words stay visible: `--yolo`
    // takes no value and `-n`/`--name` takes one, so `deploy` is the session's name.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--yolo"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--yolo", "-n", "deploy"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-n", "deploy"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--name", "deploy"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-nweb"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--name=my feature"])), Some(Kind::Copilot));
    // Other interactive launch forms: values consumed (`-i`, `-C`, `--model`), optional
    // values (`-r`, `--resume`, `--share`), greedy values (`--allow-tool`), combined
    // shorts (`-sn`), and flags the list predates.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-i", "fix it"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-C", "/tmp", "--model", "gpt-6-sol"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--effort", "high"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--resume", "abc"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-r", "abc"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--resume", "--model", "x", "--yolo"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--allow-tool", "bash", "read"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "-sn", "my feature"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--future-flag"])), Some(Kind::Copilot));
    // Interactive remote-control sessions and Lantern's own MCP launch stay visible.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--remote"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--remote", "-n", "deploy"])), Some(Kind::Copilot));
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/.bin/copilot", "--remote"])), Some(Kind::Copilot));
    assert_eq!(
        scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "--remote", "-n", "deploy"])),
        Some(Kind::Copilot)
    );
    assert_eq!(
        scanner::classify(&proc(&[
            "/usr/local/bin/copilot",
            "--additional-mcp-config",
            "@/x.json",
            "--allow-all-tools",
            "--allow-all-paths",
        ])),
        Some(Kind::Copilot)
    );
    // Words after `--` are never subcommands (GitHub errors on them).
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--", "deploy"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--", "sessions"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--"])), Some(Kind::Copilot));
    // One-shot and server modes stay out, native and npm alike.
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--prompt=fix it"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--prompt", "fix it"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--acp"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--server"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--server", "--remote"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--headless"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--headless", "--remote"])), None);
    assert_eq!(scanner::classify(&proc(&["/usr/local/bin/copilot", "--help"])), None);
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "--prompt=fix it"])), None);
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "--acp"])), None);
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "--server", "--remote"])), None);
    assert_eq!(scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "--headless", "--remote"])), None);
    assert_eq!(
        scanner::classify(&proc(&["node", "/x/node_modules/@github/copilot/npm-loader.js", "--yolo", "-n", "deploy"])),
        Some(Kind::Copilot)
    );
}
