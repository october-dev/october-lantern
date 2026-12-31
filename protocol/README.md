# Lantern engine protocol (v3)

The app starts `lantern-engine serve`. The two sides exchange one JSON object per line. The engine writes to stdout and reads from stdin. Anything the engine writes to stderr is a log.

## Engine → app

### `hello`
Sent once at startup. The app only talks to an engine whose `protocol` matches its own; otherwise it stops the engine and asks the user to reinstall.
```json
{"type":"hello","protocol":3,"version":"0.3.0"}
```

### `snapshot`
Sent when anything changes, and at least every 10 seconds.
```json
{
  "type": "snapshot",
  "generatedAt": 1790181234567,
  "agents": [Agent, ...]
}
```

`Agent`:

| Field | Type | Notes |
|---|---|---|
| `id` | string | `"<kind>:<pid>:<start time>"`. Stable while the process lives; a reused pid is a different agent. |
| `kind` | string | `claude`, `codex`, `opencode`, `pi`, `october` (the October harness), `gemini`, `grok`, `cursor`, `qwen`, `goose`, `aider`, `amp`, `copilot`, `kimi`, `droid`, `muse`, `crush`, `auggie`. Clients should accept unknown values. |
| `handle` | string | Display handle, e.g. `"claude-2"`. Numbered per kind. A number stays with its agent for the agent's whole life, and a new agent takes the lowest free number. |
| `pid` | number | |
| `startTime` | number | Seconds since the epoch when the process started. Delivery checks the process still has it. |
| `tty` | string? | e.g. `"ttys004"`, `"pts/3"`; on Windows `"con:<pid>"`, the agent's console host (one per console window or terminal tab) |
| `cwd` | string? | Current working directory |
| `project` | string? | Last path component of `cwd` |
| `title` | string? | Session title (Claude's `ai-title`, or the first prompt in a Codex session) |
| `sessionId` | string? | |
| `state` | `"working" \| "waiting" \| "needs_input" \| "idle" \| "unknown"` | `waiting` means the agent finished its turn and it's your turn. `needs_input` means it's blocked on a question or permission (known only from hooks). `unknown` means the session file didn't say (for Codex, a turn longer than the part of the file the engine reads). |
| `stateSince` | number? | Epoch ms of the event that produced `state`: the session file's own timestamp for that event, or the time the hook first reported this state (a repeat, such as Claude's idle reminder after `Stop`, keeps the first time). Only falls back to the file's modification time when the file has no timestamps. Together with `id` it identifies a turn. |
| `lastMessage` | string? | The agent's last message to you (truncated to 2,000 characters) |
| `question` | string? | For `needs_input`: what it's asking |
| `questionKind` | `"permission" \| "choice" \| "plan" \| "other"`? | For `needs_input`: `permission` is a tool permission prompt (from a hook); `choice` is Claude Code's own multiple-choice question (AskUserQuestion) and `plan` its plan waiting for approval (ExitPlanMode), from a hook or, without hooks, from the transcript; `other` is anything else, to be answered in the terminal. The first three are answered with `answer`. |
| `questionDetail` | string? | The whole request behind `question`: a permission prompt's full command (every line) or tool input. `question` is one line and says how many lines it leaves out. Cut at 20,000 characters, with a note saying so. |
| `promptId` | string? | Identifies one prompt (`permission`, `choice` or `plan`). `answer` and `keys` for it must carry it; the engine refuses them for a prompt that has since been answered or replaced. |
| `busId` | string? | Its October Bus id, for an agent Lantern started on the Bus (read from its Bus connection process). `send` goes there. |
| `choices` | object? | What the prompt offers: `questions` (for `choice`: each `{question, header?, multiSelect, options: [{label, description?, preview?}]}`, in the terminal's order, at most nine options each; `preview` is the draft the terminal shows beside an option, such as a script) and `always` (for `permission`: the terminal's "don't ask again" option, as Lantern words it, only when Claude Code offers it). |
| `sessionMatch` | `"exact" \| "guessed" \| "ambiguous" \| "none"` | How the session file was matched to this process. `exact`: a hook, `--session-id`/`--resume`, or the open file (Codex). `guessed`: the newest session in the folder that started after the process. `ambiguous`: another agent of the same kind in the same folder is also only guessed, so `state` is `unknown` and `lastMessage`, `question`, `title` and history are withheld (replies still work: they go to the process's own terminal). |
| `host` | `{ "app": string, "pid": number, "bundlePath": string }?` | The GUI app the agent runs inside (Terminal, iTerm2, Ghostty, cmux, ...) |
| `tmux` | `{ "socket": string?, "target": string, "paneId": string }?` | Present when the agent runs inside a tmux pane |
| `canReply` | bool | `true` when the engine can type a reply into the agent (`route.via` isn't `none`) |
| `route` | object | How replies reach the agent. `{"via":"tmux"}`, `{"via":"cmux","workspace":"…","surface":"…"}`, `{"via":"terminal","tty":"/dev/ttys004"}`, `{"via":"iterm","tty":"…"}`, `{"via":"october","canvasId":"…","nodeId":"…"}` (through October Desktop, when Lantern is connected to it), `{"via":"pty","session":"…"}` (one of Lantern's own sessions on Windows) or `{"via":"none"}`. Single keys (`keys`) work for tmux, cmux, iterm and pty. |
| `stateSource` | `"hook" \| "transcript" \| "none"` | Where the state came from ("transcript" covers every session reader) |

### `installed`
Sent shortly after `hello`, again when October Harness finishes installing, and in answer to `installed.refresh` (`{"type":"installed.refresh"}`: look again, so an agent installed since the engine started shows up). Lists the agents that can be started: executable files on the same final PATH used for launches (the once-harvested exported login environment, with standard install folders appended), plus `october` when Lantern's own October Harness is installed. `tmux` is whether there's a tmux to run sessions in: the user's own, or the one bundled in the Mac app. `signedIn` lists the installed agents signed in to the user's own plan, best first; `neverSetUp` lists an installed Claude Code or Codex that has never been signed in (no saved sign-in and no API key in the environment). `harness` is October Harness's status (as in the `harness` event below).
```json
{"type":"installed","installed":{"kinds":["claude","codex","opencode","october"],"tmux":true,"signedIn":["claude"],"neverSetUp":["codex"]},"harness":{"status":"ready","source":"bundled","version":"0.87.1-october.3"}}
```

### `harness`
October Harness (the `october` agent, npm `@october-dev/october`) is built in: when `october` isn't on the user's PATH, the engine installs the version pinned in `engine/harness.json` into its support folder the first time it's needed (Node.js from October Desktop's runtime folder when a compatible one, >= 22.19, is there, otherwise the pinned Node.js tarball from nodejs.org checked against its SHA-256; then `npm install --ignore-scripts` of the pinned harness). Answers `harness.prepare`: once with `installing` when an install starts, and again when it's `ready` or `failed`. `status` is `ready` (`source`: `path` for the user's own `october`, `bundled` for Lantern's), `installing`, `failed` (with `message`) or `missing` (not installed yet; installed on first use). `requestId` echoes the request's, when it had one.
```json
{"type":"harness","status":"installing","version":"0.87.1-october.3"}
{"type":"harness","status":"ready","source":"bundled","version":"0.87.1-october.3"}
{"type":"harness","status":"failed","version":"0.87.1-october.3","message":"downloading Node.js: …"}
```

### `launchResult` / `attachResult`
`launch` is the session's id in `cards`, when it got the card tools. `launchResult` comes after the first message has been typed, for agents that take it that way (up to about 30 seconds). Its `session` is the tmux session the agent runs in; the app opens that agent's conversation as soon as it appears. `attachResult` answers `attach` and `focus`.
```json
{"type":"launchResult","requestId":"l1","ok":true,"session":"codex-myproj-12345","launch":"bde61a3f-…"}
{"type":"attachResult","requestId":"a1","ok":false,"message":"agent is not in a tmux session"}
```

### `cards`
Every session Lantern started with its card tools, newest first (from the last three days, or with a card waiting; at most 40, each with its last 30 cards), sent whenever one changes. They're kept in a private database (`cards/cards.db` in Lantern's support folder) and outlive the agent. See **Cards** below.
```json
{"type":"cards","launches":[{"id":"bde61a3f-…","kind":"october","cwd":"/Users/me/trip","title":"Book the flight","agentId":"october:4242:1790180000",
 "tools":true,"createdAt":1793076316073,"endedAt":null,"status":"Comparing prices","revision":4,
 "steps":[{"id":"search","title":"Search flights","done":true},{"id":"book","title":"Book it","done":false}],
 "cards":[{"id":"4495…","kind":"ask","state":"waiting","revision":1,"createdAt":1793076366474,"resolvedAt":null,"answer":null,
           "question":"Morning or evening flight?","details":null,"options":["Morning","Evening"]},
          {"id":"77a1…","kind":"handOff","state":"delivered","revision":2,"createdAt":…,"resolvedAt":…,"answer":{"done":true},
           "reason":"signIn","step":"Sign in to airline.example","why":"To see your saved card","instructions":[],"url":"https://airline.example/login"},
          {"id":"90c2…","kind":"result","state":"shown","revision":1,"createdAt":…,"resolvedAt":null,"answer":null,
           "summary":"Booked the 7:40 flight.","outcome":"done","files":[{"path":"/Users/me/trip/ticket.pdf","name":"ticket.pdf","folder":false}]}]}]}
```
A launch's `agentId` is the agent running in its terminal session, once seen (it stays after the agent exits); `endedAt` is when that agent went away; `tools` is whether the agent's card server started. A card's `kind` is `ask` (`question`, `details?`, `options` of up to 6), `handOff` (`reason`: `signIn`, `verification`, `payment`, `identity`, `physical` or `other`; `step`, `why?` (the agent's words), `instructions` of up to 3, `url?`: an http(s) address, https for `signIn`, never with a user name or password) or `result` (`summary`, `outcome`: `done`, `partial` or `failed`, as the agent reports it; `files`: full paths that existed when reported, symbolic links followed). `state` is `waiting`, `answered` (saved; the agent's call hasn't taken it yet), `delivered` (the agent's call took it), `unconfirmed` (saved, but the call went away before taking it), `expired` (nobody answered within 25 minutes), `stopped` (the agent's call stopped waiting: it exited or was interrupted), `cancelled` (the agent cancelled the call) or `shown` (a result). Only `waiting` cards take an answer; closing a card in the app never answers it.

### `cardResult`
Answers `card.answer`: whether the answer was saved. `message` says why not (the agent isn't waiting any more, the card changed, the answer doesn't fit it).
```json
{"type":"cardResult","requestId":"c1","cardId":"4495…","ok":true}
```

### `historyResult`
The recent conversation with an agent (up to 120 messages from the end of its session file). `supported` is `false` for harnesses whose sessions Lantern can't read yet.
```json
{"type":"historyResult","requestId":"h1","agentId":"codex:4242:1790180000","supported":true,
 "source":"3f9a0c2e7d1b4a56","complete":true,
 "messages":[{"role":"user","text":"fix the test","at":"2026-09-23T17:03:00Z","id":"10422.0"},
             {"role":"tool","text":"Run · npm test","id":"10811.0"},
             {"role":"agent","text":"Fixed. The test was racing the timer.","id":"11290.0"}]}
```
`role` is `user`, `agent` or `tool` (a one-line summary of a command or tool call).

`source` names the session the messages were read from: an opaque, stable string (not a path), different after `/clear`, `/new` or any other session change in the same process. It's absent when there's no session to read yet. A client that keeps messages for a conversation compares it, so a reply read from one session (including one in flight while the agent switched) is never taken for another's.

Where Lantern only guesses an agent's session (by folder and start time: Pi, the October harness, Gemini CLI, Grok, OpenCode, Goose, Aider, Copilot without its in-use marker, and Claude Code or Codex without an exact match), a session counts as the agent's only once it was written after the process started, compared to the millisecond where the platform gives the start time (macOS, Linux, Windows); Goose compares whole seconds. Until then the newest session in that folder may belong to an earlier process, so the result has no `source` and no messages. A session the process resumed shows from its first write. This is evidence from timing, not proof of which process wrote the file: two live processes in one folder are reported as ambiguous instead.

`complete` is `true` when the messages start at the session's beginning (nothing older was left out by the 120-message, file-size, OpenCode message-count or Goose 80-message limits; OpenCode counts the session's messages, including ones with no parts yet, and Goose counts its messages, each in the same statement that reads them, so the count and the window come from one snapshot). An entry missing from a complete read has been taken back (a rewind), not pushed out of the window.

`id` names an entry within its `source`, the same on every read: its line's place in an append-only session file, OpenCode's part id, Gemini's record id, or Goose's message id (its row when the database predates that column). Two entries that look the same have different ids; an entry with a known id and new text is that entry updated (OpenCode saves a tool call first with no input, then fills it in), so it replaces the earlier version rather than adding one. Readers that can't name an entry omit it.

### `replyResult`
```json
{"type":"replyResult","requestId":"r1","ok":true}
{"type":"replyResult","requestId":"r1","ok":false,"error":"not_reachable","message":"..."}
```
`error` is one of:
- `unknown_agent`, `not_reachable`, `bad_request`: refused before anything was queued.
- `send_failed`: nothing was typed; `message` says why.
- `expired`: it couldn't start within 15 seconds (another send to the same terminal, or macOS's Automation prompt, took too long). Nothing was typed.
- `canceled`: canceled before typing started. Nothing was typed.
- `prompt_changed`: the permission prompt was answered or replaced. Nothing was pressed.
- `uncertain`: typing started, but Lantern can't tell whether it all went in (a helper ran out of time, or the text went in and Enter didn't). Sending again could repeat it.

A reply is only `ok` after the text and Enter reached the terminal. Replies, keys and focus requests run on one worker per terminal, off the scan loop. Immediately before typing (after any Automation prompt has been answered), the engine checks that the terminal still belongs to the agent: the same process (pid and start time), still running the same program (a process that `exec`ed a shell is refused), on the same tty, and in the foreground of that tty, with the route's own terminal (tmux pane, Terminal/iTerm tab) still on that tty. When the foreground is unknown it refuses.

### `october`
The connection to October Desktop, sent whenever it changes.
```json
{"type":"october","october":{"status":"connected","coreVersion":"1.0.52","paired":true,"pairingCode":null,"message":null,"agentCount":3}}
```
`status` is `notInstalled`, `notRunning`, `readOnly` (October is running; Lantern lists its terminals with the credential October gives its own command-line tool), `connected` (the user allowed Lantern in October), `pairing` (`pairingCode` is the 6-digit code October shows) or `error`. Agents that run inside October get `route.via == "october"` while `status` is `connected`.

## App → engine

```json
{"type":"refresh"}
{"type":"reply","requestId":"r1","agentId":"claude:83630:1790180000","text":"Use Postgres"}
{"type":"send","requestId":"s1","agentId":"claude:83630:1790180000","text":"Also add tests for the toggle","key":"5f0c…"}
```

```json
{"type":"launch","requestId":"l1","kind":"codex","cwd":"/Users/me/proj","prompt":"write tests","screenshot":"/Users/me/Library/Application Support/October Lantern/screenshots/screen-20260924-130501-1a2b.png","model":"gpt-6-sol","background":false}
{"type":"launch","requestId":"l2","kind":"claude","cwd":"/Users/me/Movies/video-3","prompt":"normalize the voice","context":"I'm working in DaVinci Resolve on this Mac. Its front window is \"video-3\".","toolkit":true,"background":false}
{"type":"models","requestId":"models-1","kind":"codex"}
{"type":"toolkit.refresh"}
{"type":"installed.refresh"}
{"type":"harness.prepare","requestId":"p1"}
{"type":"october.session","accessToken":"<October Supabase access token>","expiresAt":1791234567}
{"type":"october.session"}
{"type":"attach","requestId":"a1","agentId":"codex:4242:1790180000"}
{"type":"history","requestId":"h1","agentId":"codex:4242:1790180000"}
{"type":"october.plan","pro":true}
```

```json
{"type":"keys","requestId":"k1","agentId":"claude:4242:1790180000","keys":["1"],"promptId":"9f2c41d07a3b5e18"}
{"type":"answer","requestId":"k2","agentId":"claude:4242:1790180000","promptId":"t-toolu_01","answer":{"kind":"picks","picks":[[1],[0,2]]}}
{"type":"focus","requestId":"f1","agentId":"claude:4242:1790180000"}
```

```json
{"type":"october.pair"}
{"type":"october.cancelPair"}
{"type":"october.forget"}
```

`send` is Ask Lantern's message for a running agent. For an agent still running with Lantern's card tools, the engine adds a line to the end reminding it to ask the person with `ask_person` (not in its reply) and finish with `show_result`. For an agent with a `busId`, the engine posts it on October Bus as Lantern's identity (`lantern-you`, registered and linked to the agent for the message by running `october-bus agent run … -- lantern-engine bus-post`) and then types a one-line nudge into its terminal to check its inbox; otherwise, or when the Bus refused it before accepting anything, it types the message in like `reply`. `key` (optional, default `requestId`) names the send: the app reuses it when the person tries again, and it is the Bus message's idempotency key, so the agent never gets two copies. When the post's outcome is unknown, nothing is typed: the result is `uncertain`. The whole send, including waiting for another send and the Bus starting, stays within the action's deadline. The result comes back as `sendResult` (`"delivery":"bus"` when it went through the Bus; `uncertain` when it's in the inbox but the nudge didn't go in). `answer` answers the agent's question with what the person chose: `{"kind":"yes"}` (allow once; start on the plan), `{"kind":"always"}` (a permission's "don't ask again", only when `choices.always` is set), `{"kind":"no"}` (deny; keep planning; leave Claude's question unanswered) or `{"kind":"picks","picks":[[…],…]}` (0-based options for each of Claude's questions, one for a single-choice question). The engine presses Claude Code's keys for it: `1`, `2` or Escape; an option's number for one single-choice question; otherwise the numbers for each question (Tab after a pick-many one) and `1` to submit. It checks the prompt like `keys` does, and the result comes back as `replyResult`. `keys` presses single keys without Enter (`"1"`, `"Escape"`, `"Tab"`), e.g. to answer a permission prompt, after the same target check as `reply`; the result comes back as `replyResult`. For an agent at a permission prompt, `promptId` is required and must name the current prompt, both when the request arrives and again immediately before the key is pressed. `focus` brings the agent's own tab or pane to the front (for a tmux session nobody is attached to, it opens a Terminal window attached to it; for an agent inside a connected October Desktop, it shows the agent on the canvas); the result comes back as `attachResult`.

`launch` starts a new session. `timeoutMs` is the preparation deadline (default and maximum 45,000 ms): the engine checks it before creating a terminal/session. Once creation has begun, the app keeps the launch pending until the engine reports its outcome. Both app and engine refuse overlapping launches; a UI timeout does not mean it is safe to start another. On Unix, the terminal command refers to a private single-use script: credentials and prompt are not serialized into shell/tmux arguments; the noninteractive reader removes the file before exec. With tmux, it runs on Lantern's tmux server (`-L lantern`), and `background: false` also opens a Terminal window attached to it. Without tmux, it runs directly in a new Terminal window, and `background: true` fails. Claude Code, Codex, Grok, Gemini CLI, Pi and October get `prompt` as the last command-line argument (after `--`, so a message starting with `-` isn't read as an option), and OpenCode as `--prompt`. Claude Code also gets a `--session-id` chosen by Lantern, so its conversation is matched exactly from the start. Other agents have it typed in once the normal scanner identifies the expected interactive harness as a descendant of the launched pane process and the delivery checks confirm that it owns the terminal foreground and its screen has stopped changing or it has been up 5 seconds, within 30 seconds; without tmux they can't be given a first message, and `launch` says so instead of dropping it. `bus: true` connects the agent to October Bus (Claude Code through `--mcp-config`, where Lantern's own Cua Driver and card servers are marked `alwaysLoad` so their tools aren't deferred behind tool search, Codex through `-c` overrides, OpenCode through `OPENCODE_CONFIG`, GitHub Copilot through `--additional-mcp-config`, Goose through `--with-extension`, Gemini CLI and Qwen Code through a system-settings file of Lantern's that keeps any existing system settings, the October harness under `october-bus agent run`; Grok, Cursor and Pi start without it), links it with the other agents Lantern started in the `lantern` scope once it has registered, and adds a line about it to the first message; if the Bus can't be used, the agent starts without it and `launchResult` carries a `warning`. The first message is your `prompt`, then `context` (optional: what you're working in, sent by the app for a Task), then the screenshot's path, then the toolkit list when `toolkit` is true; with no prompt and no screenshot nothing is sent. The toolkit list is `toolkit.md` in Lantern's support folder: the engine rebuilds it at start when it's more than a day old, and `toolkit.refresh` rebuilds it now (answered with `{"type":"toolkit","ok":true,"path":"…"}`). `model` (optional) is passed as the agent's `--model` (Claude Code, Codex, Grok, OpenCode, Pi, October, Gemini CLI, Qwen Code, Aider, Cursor, Copilot); other agents refuse a model, and ids with spaces or shell characters are refused. `models` asks which models an agent offers; the engine answers `{"type":"models","requestId":"models-1","kind":"codex","choosable":true,"models":[{"id":"gpt-6-sol","label":"GPT-6-Sol","group":null}],"error":null}`, listed by the agent itself where it can (`codex debug models`, `grok models`, `opencode models`, `--list-models` for Pi and signed-out October; other CLI lists are cached ten minutes) and otherwise the short names the agent takes (Claude Code: fable, opus, sonnet, haiku; Gemini CLI: auto, pro, flash, flash-lite). A signed-in October app account uses authenticated `GET https://www.october.dev/v1/models`; each returned gateway id is passed to the harness as `october/<gateway-id>` without dropping any namespace. October requests are uncached, and an expired app account or catalogue failure returns an empty `models` list and a visible `error`, never a different provider's list. Both clients match `requestId` and discard superseded/account-change responses. Default follows the harness's own saved configuration. `screenshot` (optional) is a PNG the app saved in `~/Library/Application Support/October Lantern/screenshots`; a path anywhere else is refused. Its path is added to the first message (a first message is made if there isn't one), Codex also gets it with `--image`, and Claude Code (`--add-dir`) and Gemini CLI (`--include-directories`) may read that folder without asking. `images` (optional) lists more images in that same folder, ones you added to the task (pasted, dropped or picked in Ask Lantern): their paths are listed in the first message after the screenshot's, Codex gets each with `--image`, and Claude Code and Gemini CLI get their folder once. `attach` opens a Terminal window attached to an agent's tmux session.

Unix startup captures exported zsh/bash/fish environment once per engine lifetime with stdin closed, piped output, no controlling terminal, a three-second deadline and a 256 KiB combined output cap. Random NUL-delimited start/end markers separate startup banners from a complete environment snapshot; incomplete, malformed or unsuccessful captures are discarded. The owned harvest process group is terminated on timeout, overflow and completion. Failure or an unsupported shell uses the sanitized base plus standard install directories; logs contain the outcome only. `installed.refresh` rechecks files on that PATH; restart the engine to reload shell exports.

Merge order is sanitized inherited environment → harvested exports → terminal defaults → launch environment → private Bus/card environment → launch-owned runtime PATH prefix and approval-mode values. Inherited Claude/Anthropic context is removed before harvest; exports deliberately set in the user's startup files survive. Inherited Lantern/Bus/October account identities and shell startup controls (`BASH_ENV`, `ENV`, shell options) are excluded; launch-specific identities/account credentials are explicit. Relative, empty and package-manager `node_modules/.bin`/`node-gyp-bin` PATH entries are removed. Only executable files are resolved, using the same final PATH passed to the child. Aliases and shell functions are not installations.

The environment snapshot is never returned over IPC or included in diagnostics and has no durable cache. A launch's 0600 single-use payload in its private 0700 folder contains its environment and command; the clean POSIX reader deletes it before exporting values and exec. tmux receives `/usr/bin/env`, `-i`, `/bin/sh` and the private filename as separate arguments, so its default shell does not run. Terminal-window fallback uses the same clean reader. Wrapper/tmux command arguments contain neither credentials nor prompt text; the agent's native CLI may take its first message as an argument, as documented above.

`kind: "october"` runs the user's own `october` when it's on their PATH, and otherwise Lantern's October Harness (see `harness`), by its full path with its Node.js `bin` folder first on `PATH`. If October Harness isn't installed yet, the launch installs it first, within `timeoutMs` (a first install usually takes longer, so the app sends `harness.prepare` ahead and launches once it's `ready`). October launches also get the October sign-in the app last sent with `october.session`, as October Desktop gives it: `OCTOBER_SUPABASE_URL`, `OCTOBER_SUPABASE_ANON_KEY`, `OCTOBER_SUPABASE_ACCESS_TOKEN` and `OCTOBER_SUPABASE_EXPIRES_AT` (unix seconds). The refresh token is never sent to the engine or the agent. Unless the launch names a `model`, October runs on `october/claude/pro` (Pro AI) when the app's last `october.plan` said `pro: true` (the account's Lantern is paid: Lantern Lifetime, a trial or an October plan, i.e. `lantern.byok` in `/api/plan`, and the person hasn't picked Lite AI), and on `october/claude/lite` (Lite AI) otherwise; both are Claude through October's gateway, which decides who may use which. `models` for `kind: "october"` answers with just these two, labelled Pro AI and Lite AI. Without a session (signed out, or the token has expired) October starts without it and asks you to `/login` itself. To keep a long session signed in, the harness asks `lantern-engine october-token` for a fresh token (`OCTOBER_TOKEN_COMMAND`); Lantern keeps the current access token for that in `~/Library/Application Support/October Lantern/october-token.json` (only you can read it; access token only, never the refresh token; deleted when you sign out).

`harness.prepare` installs October Harness in the background if `october` isn't on PATH and it isn't installed yet (answered with `harness`; an engine that already has it answers `ready` at once). `october.session` hands the engine the current October access token and its expiry, or no token after sign-out; the engine keeps only the latest, in memory. The app sends it after sign-in, on every refresh, after sign-out, and whenever a new engine process says `hello`.

`replyResult` may carry `delivery: "queued"` and `message: "Queued in October"` when October accepted the entire reply without confirming final typing. October replies over 8,000 Unicode scalar values fail with `message_too_long`; nothing is truncated and the draft remains.

`historyResult` may carry `busy: true` when the bounded reader is occupied, or when the session couldn't be read just now (a file error, or a busy, slow or failed database query); retry later without clearing the displayed conversation. A failed read is never sent as an empty conversation. Clients allow one outstanding history request per conversation and match the returned request id before applying it.

`reply` types the text into the agent's terminal (see `route`), then presses Enter. For agents with `route.via == "none"` it returns `not_reachable`, and the app falls back to copying the text and bringing the host app forward. `october.pair` asks October Desktop to allow Lantern (October shows a code to compare), `october.cancelPair` withdraws that, and `october.forget` drops the credential October issued (Lantern then goes back to listing October's terminals read-only).

## Cards

`card.answer` answers a waiting card, at the `revision` the person saw: `answer` is `{"choice": "<one of its options>"}` or `{"text": "…"}` for an `ask` card, and `{"done": true|false, "text"?: "…"}` for a `handOff`. The engine saves it only if the card is still waiting at that revision and the agent's call is still waiting for it; a second answer (another window, a double click) is refused. Then the agent's waiting call takes it.
```json
{"type":"card.answer","requestId":"c1","cardId":"4495…","revision":1,"answer":{"choice":"Evening"}}
```

Every `launch` of Claude Code, Codex or October is registered first (whatever `bus` and `computer` say) and its agent gets one more MCP server, `lantern`: `lantern-engine cards-mcp <launch id>` (the engine's copy in Lantern's support folder), an MCP server over stdio built on the official Rust SDK (rmcp). Claude Code gets it in its `--mcp-config` file with `timeout`, Codex through `-c mcp_servers.lantern.*` with `tool_timeout_sec`, and October through `--mcp-config` (its MCP adapter, `pi-mcp-adapter`, one of October's default packages) with `lifecycle: "eager"`, `directTools: true` and `requestTimeoutMs`. Each is 27 minutes, longer than a card waits. Other agents don't get it yet: Lantern can't raise their tool timeouts per launch. The first message says the tools are there, and the server's MCP instructions say so even when there's no first message. If the Bus can't be used, the agent still gets the card tools and Cua Driver.

Tools: `ask_person(question, details?, options?, files?, links?)` and `hand_off(step, reason, why?, instructions?, url?)` / `need_sign_in(url, why?)` wait for the person (up to 25 minutes) and return their answer, or that nobody answered (never a yes); `set_status(text)`, `set_steps(steps: [{id, title}])` and `step_done(id)` show progress; `show_person(title, text?, files?, links?)` shows something to look at without waiting (a `show` card); `show_result(summary, outcome, files?)` shows the result. Files are full paths that must exist (at most 10); links are http or https addresses, localhost included (at most 5). Text is bounded (a question 500 characters, details 4,000, an option 80, a summary 4,000, a shown title 200 and its text 8,000) and control characters are refused; at most 4 cards wait at once per session.

The card server keeps no state. It reads its launch's key from `cards/keys/<launch id>` (only this user can read it) and sends each request to the engine over a private local connection, one line of JSON each way, one request per connection: a Unix socket at `cards/engine.sock` in Lantern's support folder (the folder is private to the user; when that path is too long for a socket, `/tmp/october-lantern-<uid>/cards.sock`, refused unless it's this user's and private), or the named pipe `\\.\pipe\lantern-cards-<profile-hash>` on Windows (only this user and the system can open it; remote clients are refused, and clients verify the server token belongs to the current user). One engine serves cards at a time. A call waiting for an answer asks again every 5 seconds, which renews the card's 20-second lease; a card whose lease runs out is `stopped` (or `unconfirmed`, if it was answered), so an answer is never given to a call that has gone, and an old answer is never typed in later. While the engine restarts, a waiting call keeps trying for 15 seconds. The key ties a card to its launch; anything running as the same user can read it, so it doesn't protect cards from the agent's own shell.

## Hook events (written by `lantern-engine hook <source>`)

Hooks write one JSON file per session to `~/Library/Application Support/October Lantern/events/<source>-<session>.json`, replacing it atomically. The hook process reduces the harness's payload to Lantern's vocabulary before writing:

```json
{"source":"claude","state":"needs_input","sessionId":"...","cwd":"...","message":null,
 "question":"Permission to run Bash · rm -rf node_modules","questionKind":"permission",
 "questionDetail":"rm -rf node_modules","promptId":"9f2c41d07a3b5e18",
 "transcriptPath":"...","ancestors":[1234,1200],"at":1790181234567}
```

The engine matches a hook file to a running agent by `ancestors`, the process ids above the hook command (the agent is one of them). Claude Code hooks: `PermissionRequest` (the moment a permission prompt appears, with the tool and command), `Notification` (`permission_prompt`, `idle_prompt`, `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input`; other notification types are ignored), `Stop` (with `last_assistant_message`), `UserPromptSubmit`, `PostToolUse` and `PostToolUseFailure`. Codex: the `notify` program (`agent-turn-complete`).

Installing and removing hooks takes a lock, backs each file up under a new name (`<file>.lantern-backup-<ms>[-n]`, never overwriting an earlier backup), writes through a temporary file of its own, and writes Claude's and Codex's files together: if the second write fails, the first gets its old contents back. `lantern-engine hooks status` prints `{"claude":bool,"claudeOutdated":bool,"codex":bool}`; `claudeOutdated` means an older Lantern's hooks that lack events this version needs.

## Phone (October phone app)

Lantern can act as an October host computer, so the October phone app pairs with it and reaches Lantern's agents through October's relay. The engine implements the same protocol as October Desktop:
- signed control calls to October's Supabase `mobile-*` functions
- relay tickets and the relay WebSocket (`wss://relay.afteroctober.xyz/v1/host/{hostId}`) with acknowledged outer frames
- a Noise_XX_25519_ChaChaPoly_BLAKE2b responder, with the phone's key pinned to October's records
- inner frames, and pairing with a 6-digit code

See `engine/src/mobile/`.

App → engine:
```json
{"type":"phone.token","accessToken":"<October Supabase access token>"}
{"type":"phone.pair"}
{"type":"phone.cancelPair"}
{"type":"phone.decide","intentId":"<displayed intent uuid>","bind":"<displayed phone bind>","code":"123456","allow":true}
{"type":"phone.retry"}
{"type":"phone.revoke","bind":"<device bind uuid>"}
{"type":"phone.stop"}
```

`phone.token` carries the user's current October access token: the engine starts hosting for the phone app if it isn't already, or hands the running host the refreshed token. The app sends it after sign-in, on every token refresh, and again whenever a new engine process says `hello`, so an engine restart brings hosting back by itself. `phone.stop` (sign-out) ends hosting.

Engine → app: the whole phone state, sent whenever it changes.
```json
{"type":"phone","status":"offline|connecting|connected|plan-required|signed-out|error","message":null,
 "errorCode":null,"outcome":null,"busy":false,"installUrl":"<October app install URL>",
 "hostId":"…","devices":[{"bind":"…","label":"Example iPhone","platform":"ios","pairedAt":1790000000000,"lastSeenAt":1790000001000,"removalPending":false}],
 "pairing":{"intentId":"…","bind":"…","qr":null,"expiresAt":1790000300000,"code":"123456","label":"Example iPhone","platform":"ios","finishing":false}}
```
`error` (with `hostId` null) means the host couldn't start, for example because `phone/host.json` is corrupt; `message` says why.

The apps expose **Connections → Phone → Pair**, also reached by **Connect your phone** in an empty agent list. Sign-in comes first, with the same account's email shown during setup. **Pair** immediately sends `phone.pair`; the signed-in empty-state shortcut does too, unless a pairing already exists or an operation is in flight. Rendering/reopening the panel never regenerates a live code. Both UIs place **Get the October app** beside the pairing QR, using `protocol/phone-app.json` as their single install destination, delivered by the engine as `installUrl`. There is no install QR or installation gate. New users install, sign in and scan, choosing **New code** if needed. The pairing QR contains exactly the full `https://october.dev/pair#<base64url JSON>` URL, with `{v:2,hostId,hostStatic,intentId,secret,exp}`. UUIDs must be canonical, `exp` is epoch milliseconds, and a malformed create response is refused instead of inventing missing fields. URLs and plaintext pairing credentials stay in memory, never settings, logs or analytics; the deliberate clipboard fallback copies the link to the user's clipboard. Camera universal-link delivery and the uninstalled-app `/pair` website fallback must be validated with the phone; no deferred secret handoff across installation is assumed.

Before the phone's handshake, `pairing.qr` contains the URL and `code`, `bind`, `label` and `platform` are null. After the handshake the URL is hidden (`qr:null`) and those comparison fields are populated. A new comparison raises Connections at Phone. A decision must match the displayed intent, bind and code; stale decisions are rejected. The QR expires at the advertised deadline; an approved phone has up to 60 seconds to acknowledge/finalize. A disconnected comparison is discarded, requiring a new code. Pending credentials are not saved as paired devices; only their hashes are saved after finalization succeeds.

`outcome` is `paired`, `denied`, `expired`, `removed` or null. `busy` gates repeated UI actions while a command runs. `phone.retry` retries the failed command (including a failed approval/removal), retries an acknowledged finalization, or reconnects the relay. Decision recovery after a lost response reads the authoritative intent and requires the same bind, device keys and a newer version; it never assumes the earlier request committed. Error codes distinguish `plan_required` (Upgrade), `plan_authority_unavailable`/`service_unavailable` (Retry), `SESSION_REQUIRED` (Sign in again), `PAIRING_EXPIRED`/`PAIRING_USED`/`PAIRING_DISCONNECTED` (New code), `PAIRING_DENIED` (Start again) and `PAIRING_REJECTED` (same-account guidance). Failed **consume** calls, such as a wrong-account phone, do not reach Lantern; the phone owns those errors, and Lantern always displays “Sign in to the phone with <email>” beside its QR.

`lastSeenAt` is authenticated activity seen by this host, coalesced to at most one disk write per minute; null means it has not yet authenticated since pairing. Remove cancels pending deliveries, closes the phone's session and blocks its credential and push locally before calling October's revoke endpoint. If that call fails, the row remains with `removalPending:true` and **Retry removal**; it is removed from the list only once October confirms revocation. Neither UI promises phone access or alerts while this computer is asleep or Lantern is closed.


On the phone, Lantern appears as one canvas whose nodes are Lantern's agents. Lantern supports these requests:
- `core.handshake` (with the HMAC proof)
- `core.status`
- `bus.query` `listCanvases` / `currentSnapshot`
- `facts.query` `listNotifications` / `listNodeWorkflows` / `listPrObservations`
- `ui.list`, `terminal.list`, `agent.list`, `devServer.list`, `chat.history` (empty lists)
- `remote.push.register` (`{"token":"ExponentPushToken[…]"}` → `{"registered":true}`; anything that isn't an Expo push token gets `INVALID_ARGUMENT`), `remote.push.unregister` (`{}` → `{"unregistered":true}`) and `remote.push.mute` (`{"muted":bool}` → `{"muted":bool}`), which store the asking phone's push settings (a phone that isn't paired gets `UNAUTHENTICATED`)
- `bus.mutate userSend`, which types the reply into the agent's terminal through the same path as a reply from the app. It answers:
  - `{"accepted":true,"delivery":"delivered"}` only after the reply was typed;
  - `{"accepted":false,"reason":"…"}` when nothing was typed (including a reply that couldn't start in time, which is canceled and never typed later);
  - `{"accepted":true,"delivery":"queued","reason":"not-confirmed-check-the-terminal"}` when typing started but Lantern can't confirm it finished. `accepted:false` would invite a retry that could type it twice.

Checks on `userSend`:
- A request's `deadlineAt` (epoch ms; `0` or absent means none) must be a number. One that has passed is refused with `DEADLINE_EXCEEDED`.
- The optional fourth argument `expiresInMs` must be a number. The sooner of the two is the deadline for typing to start (at most 20 seconds).
- The node must be `{"id":…,"kind":"terminal"}` and the canvas Lantern's own, or the request is refused (`INVALID_ARGUMENT` / `NOT_FOUND`).

The answer to a request with an `idempotencyKey` is remembered per phone (the last 256, for as long as the engine runs). A retry of the same request gets the same answer, re-addressed to the retry's `requestId`, without typing again. The same key on a different request is refused with `INVALID_ARGUMENT`.

It emits the `bus.changed`, `facts.changed`, `core.lifecycle`, `cursor.reset` and `cursor.heartbeat` events. Anything else returns `PERMISSION_DENIED`.

`core.handshake` and `core.status` include `"capabilities":{"push":true,"chatHistory":false,"historyRoles":false,"permissionReplies":false}`. A Lantern without `capabilities.push` doesn't send notifications, so the phone keeps them off for it.

Push notifications: when an agent starts waiting for the person (finished its turn, or asking a question) and stays that way for 2 seconds, the engine posts one notification per phone that registered a token and isn't muted to Expo's push service (`https://exp.host/--/api/v2/push/send`), whether or not the relay is connected. It's sent once per attention episode: not again until the agent has been seen doing something else (a question after a finished turn is new attention), and never for attention that began before the engine started. The title names only the agent's handle (`@claude-1 needs you` / `@claude-1 finished`) with generic body text; no agent output is sent. `data` is `{"hostId","canvasId","nodeId","kind":"needs_input"|"done","notificationId"}`, which the phone opens as that agent; `notificationId` is the same id `listNotifications` gives that episode. A token Expo reports as `DeviceNotRegistered` is forgotten; revoking a phone forgets its token.

Identity and paired phones are stored in `~/Library/Application Support/October Lantern/phone/`, with the folder at 0700 and the files at 0600:
- `host.json` holds the hostId, the Ed25519 seed, the X25519 static key and the canvas id. A file with invalid keys is refused rather than replaced (October's servers pin the keys per host).
- `devices.json` holds only a SHA-256 hash of each phone's credential, plus the phone's Expo push token and mute switch once it turns notifications on.

Phone deliveries are polled on the host loop rather than waited on there (maximum 16 pending deliveries). Requests for other phones, pings and local stop/revoke commands remain available during a slow delivery. Cancel frames cancel the matching request on the current phone connection if typing has not begun. Disconnect/revoke/stop cancel outstanding unstarted operations. Retries sharing an in-flight idempotency key share the original operation and its eventual result, with up to eight response waiters; changing the request under that key is refused.

## Lantern browser signup

The account card exposes **Create account** and **Forgot password?** in both clients. Signup uses the existing native Supabase PKCE flow; no new relay or token format is introduced.

Lantern binds its existing loopback listener (`127.0.0.1:54547`) before opening:

```text
https://lantern.october.dev/signup?redirect_to=http%3A%2F%2Flocalhost%3A54547%2Fcallback&code_challenge=<base64url-sha256>&code_challenge_method=s256
```

The verifier stays only in the initiating app's memory. The website must forward that exact challenge/method into the shared October Supabase signup or provider authorization, with the fixed return URL `http://localhost:54547/callback`. It must not generate a browser-owned verifier or exchange the native flow's code. After verification/authorization, Supabase returns `?code=…` to the listener; Lantern exchanges it using `grant_type=pkce`, `auth_code` and `code_verifier`, then uses its existing OS credential storage and plan refresh. The callback page says “Finishing sign-in in Lantern”; only the app can confirm exchange success. Signup waits up to five minutes. Cancel/new-attempt fencing rejects late results. A timed-out or cancelled signup can still create the account on the website; the user then signs in again in Lantern.

**Forgot password?** opens `https://lantern.october.dev/forgot-password` without account data. Recovery is a separate website flow, followed by normal email/password sign-in in Lantern. Recovery tokens must not be repurposed as native signup grants.

These website routes are a coordinated deployment prerequisite; the client URL tests do not prove the pages are live. The [backend handoff](../docs/LANTERN-ACCOUNT-HANDOFF.md) specifies strict callback validation, verification/resend behavior, recovery and end-to-end acceptance. Phone links and the `lantern-` core version prefix are unaffected. User-facing phone instructions are now **Connections → Phone → Pair**; the phone app must use those labels. The internal `october` panel identifier remains unchanged.

## Linux client and paths

`desktop/` is a native Rust UI that starts `lantern-engine serve` as a sidecar;
it uses protocol version 3 unchanged. Keep the UI and engine executable together,
or set `LANTERN_ENGINE` to an explicit engine path. On Linux, support files (events,
phone identity, toolkit, launch artifacts) live in
`${XDG_DATA_HOME:-~/.local/share}/october-lantern` rather than the macOS Library.
Process identity, controlling tty (`pts/N`), foreground process group and open
session files come from procfs. Direct replies use tmux with the existing safety
checks. Terminal launch/attach uses a supported Linux terminal emulator.

## Windows

The same `desktop/` and engine build for Windows. Support files live in
`%LOCALAPPDATA%\October Lantern`. Processes come from a Toolhelp snapshot; a process's
`tty` is `con:<pid>` of its console host (`conhost.exe`, or `OpenConsole.exe` behind a
Windows Terminal or VS Code tab). Windows has no foreground process group, so for an
agent in an ordinary terminal the delivery check can't confirm the agent is in front:
`reply` and `keys` are refused, `route` is `{"via":"none"}`, and `focus` brings the
`host` app's window to the front.

`launch` starts the agent in one of Lantern's own sessions instead of tmux: a detached
`lantern-engine pty-host <name>` runs it in a pseudo console (ConPTY) and records itself
in `pty/<name>.json` in the support folder. The agent runs directly, not through a shell
or `cmd.exe` (an npm `.cmd` shim is unwrapped to Node and its script), so the prompt is
passed as one argument, and the session ends when the agent exits. Its agents have
`route` `{"via":"pty","session":"<name>"}` and no `host`. Before typing, the engine asks
the host about its agent: the target must be the process the session started (or run
under it), with the same start time and program, alive, and on the session's console.
`focus`/`attach` bring a window showing the session forward or open a new one
(`lantern-engine attach <name>`, in Windows Terminal when installed). `background: false`
also opens that window when the session starts.

Sessions, their windows and October Bus run from copies in the support folder's `bin`
(`lantern-engine.exe`, the hooks' copy, and `october-bus-<commit>.exe`, copied from the
bundled `october-bus.exe`), so updating or reinstalling the app never replaces a running
program. `launch` with `bus: true` passes the Bus's arguments, environment and wrapper to the
agent as separate arguments, with no shell quoting.


## Local control and routines

The durable hold is restored before card IPC begins accepting calls. Restoring it cancels old waits and stops an orphaned private driver only after acquiring the profile's ownership lock. Cua shutdown must acknowledge endpoint release; failed status/session calls do not prove stopping. Unknown outcomes keep dispatch held and publish an unconfirmed message. Driver PID files are profile-local; Windows endpoints are `\\.\pipe\october-lantern-cua-<profile-hash>`.

`{"type":"task.control","requestId":"<uuid>","action":"pause|continue|stop","launchId":"<optional launch uuid>"}` returns `controlResult` with the same request ID, `ok` and `message`. `stop` requires the launch. `computerHold` publishes `held` and a message. The hold gates Lantern app access, not arbitrary background shell work. Continue uses a fresh owned driver and does not replay old actions or answers.

`routine` requests use `action: "list"`, `"save"`, `"change"`, or `"run"`. Mutations carry `requestId`; editing/changing/running an existing routine also carries `id` and `revision`. Save carries `draft: {name,prompt,cwd,kind,model?,timezone,cadence,hour,minute,weekday,preferences}`. Change uses `change: "pause|enable|delete"`. Snapshots are `routines {items,error?}`, sent when they change and after every command; mutation receipts are `routineResult {requestId,ok,message?}`. `items` include the draft, enabled flag, revision, nextRun and lastRun. The cards SQLite store also owns occurrence admissions and the saved scheduler tick: written on the first tick, then on every tick while a routine is enabled, and moved back if the system clock was set back.

The MCP tools additionally include `show_me(question)` (a hand-off waiting for the person) and `suggest_routine(name,prompt)` (a draft card that must be explicitly reviewed and saved in the app). Supported launch failures refuse to start when card tools cannot be attached. Every card creation uses a stable operation ID across IPC retries.

## Show me

`show.start {runId}` → `showCapture {runId,step,captureId}`. The app captures one selected display and sends `show.captured {runId,captureId,step,display:{x,y,w,h},imageWidth,imageHeight,excludePids,markedOnly,appWatchesScreen}`. `display` is the actual desktop rectangle, not the resized image dimensions: Mac uses Cua points; Windows/X11 use physical desktop pixels, including negative origins. The renderer alone converts physical pixels into its viewport's points. Image and display coordinates scale independently on each axis. A marked-only portal capture has picture-local bounds because the portal provides no global monitor geometry; it never authorizes a global cue. The card explains that this picture may include all displays.

`markedOnly:true` means the client lacks a usable global overlay/click observer. Windows/X11 send it only for unavailable capabilities (including an X11 desktop without a compositor/EWMH/input support or failure to create a native overlay). Wayland/XWayland cannot reliably observe the full native desktop and use this mode, with an explicit explanation in the card. Otherwise the desktop sends `appWatchesScreen:true`: it owns native window/click observation and the coordinator does not use Cua geometry or its polling watch for that capture. Mac leaves this false and keeps its Cua control/watch path. Desktop window metadata stays local; it is not added to October's request.

The engine emits `showQuery {runId,step,round,captureId,goalId,elements,shown}`; the app sends that bounded context and its in-memory JPEG to `/api/lantern/ask` with `mode:"show"`. A `done` frame carries guidance, never a task. `show.result {runId,round,captureId,result}` returns it to the coordinator. `showState {runId,step,round,captureId,phase,...}` publishes the validated target in `target.image:[x,y,w,h]`. A `showing` state authorizes a native cue only with `live:true`, `issuedAt <= now < expiresAt`, a current matching capture and a functioning native observer. Lease expiry, Stop, engine exit or the next state removes it.

`show.changed {runId,captureId,step}` is a native observer's window/foreground-change notice, not a completed step. It is accepted only for the current app-watched capture while asking/showing; it hides the cue and requests another capture of the same step, invalidating any previous answer. Old/foreign capture IDs, steps and guides have no effect. Windows/X11 also invalidate a picture if its windows change before October answers. The watch compares visible foreign window IDs, stacking order, bounds, foreground identity and monitor geometry, excluding Lantern's own windows; it cannot detect content-only changes within one unchanged window.

`show.next {runId,step}`, `show.again {runId}` and `show.stop {runId}` are explicit person actions. A non-consuming click inside the drawn ring plus 16 OS points hides it immediately and schedules `show.next` about one second later. That timer is fenced by the current capture/run and cancelled by another action/capture; the observer stops watching that completed cue so the click's window change cannot race the delayed Next. The cue is a topmost, borderless, transparent, non-activating, click-through native window, at least 44 OS points, with pulse/glow, arrow and step label kept on screen. OS reduce-motion preferences disable animation; unknown preferences are still. The marked picture remains available as a backup.

Off, pause, sign-out, cancellation or engine exit ends the guide. Late captures and results cannot reopen it. Native UI regression tests run on disposable Windows/X11 CI desktops; multi-monitor hardware and compositor-specific behavior need their own qualification.

Ask/Point & Ask use only the current Lantern endpoint; removed gateway and mode fallbacks never silently drop pictures or turn a work request into an ordinary answer. A backend `taskError` in `done` is an explicit failed answer and starts no agent. An explicit absolute project folder is used exactly and must exist on this computer.
