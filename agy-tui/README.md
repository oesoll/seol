# agy-tui

A full-screen terminal client for Antigravity (`agy`) that sm and peer run in place of the line-oriented text client
(`peer/bin/peer_agy.py`). It drives `agy acp` (Agent Client Protocol v1, JSON-RPC over stdio) and draws the
conversation the way the other harnesses look under SEOL's mods: replies through a stock-looking Markdown renderer at a
Korean-readable measure, every tool call as one `● verb | subject` line, Antigravity's own colour a green.

It is also the peer endpoint, exactly as `peer_agy.py` is: same flags, same `peer adapter` registration, same socket
frame, same acceptance rule. Only the screen changed.

## Why ACP, why a client of our own

The stock `agy` TUI has no local input API: its workspace hook (`PreInvocation`) can offer mail during a turn but
cannot start one in an idle conversation, so a worker drawn by the stock TUI never answers `peer say`. `agy acp` is
the official client channel (the one editors use). It keeps the conversation on agy's side (`session/new`,
`session/prompt` per turn, `session/load` replays history), so a client only draws. Typing into the stock TUI's pty
works too (measured 12/08: bracketed paste, 150 ms, CR; idle and busy both accepted), but acceptance can only be
guessed and it races whoever types in that pane.

## What agy 1.5.26 sends (measured 12/08)

- `session/new` / `session/load` result: `models.availableModels` (+ `currentModelId`), `modes`, `configOptions`
  (`model`, `thought_level`, `mode`).
- `session/update` kinds: `agent_message_chunk` (few, large chunks), `agent_thought_chunk` (summaries),
  `tool_call` / `tool_call_update` (`name`, `kind` read|edit|execute|other…, `title`, `locations`, `rawInput`,
  `rawOutput`, `content` with `{type: diff, path, oldText, newText}` for edits), `usage_update` (`used`, `size`),
  `available_commands_update`, `session_info_update` (`title`). The plan arrives as an `update_steps` tool call.
- `session/load` replays history before its result: `user_message_chunk`, thoughts, `tool_call` (already completed),
  `agent_message_chunk`.
- A background command keeps the turn open: the prompt result comes after the follow-up text, so nothing arrives
  outside a prompt in that case (updates outside a turn are still drawn).
- A second `session/prompt` during a running one ends the first with `end_turn` and carries on as the new turn (a
  steer). `session/cancel` fails the running tool and ends the turn with `stopReason: cancelled`.

## Decisions

- **Rust, not Go.** seol already builds `peer-hold` with cargo on the Mac and from source on Arch; Go is installed on
  neither. Dependencies are kept to a handful of small crates (crossterm, serde_json, pulldown-cmark, unicode-width,
  similar, signal-hook, libc).
- **Full screen (alternate screen).** `sm tail` reads the holder's output log for a normal-screen program, so any
  redrawing UI (Claude, Codex, the stock agy TUI) piles its frames up there; for a program on the alternate screen it
  returns the current screen as text (`hold/src/main.rs` `full_screen_text`). Full screen also survives resizes and
  reattaches (the conversation is ours to redraw, not the terminal's scrollback). The transcript scrolls with the
  wheel and PgUp/PgDn; text is selected with Shift held.
- **Mail and typing join a running turn** (12/08, SEOL): a second `session/prompt` while agy works is agy's own
  steering ("`agy acp` … steering a running turn by sending another prompt"; the CLI's `Send Immediately`: "your
  message joins the current turn and the agent reads it after its current step"). Measured: a running `sleep 8` was
  not cut; the trajectory reads user · plan · run_command · user · reply, two model calls in all, the second reading
  the first's prefix from cache (2.3k new input, 10.6k cached) — no turn restart, no extra call. The earlier
  prompt's response then reports `end_turn` and is passed over. Peer gets `{"ok":true,"mode":"steer"}` once the
  prompt is written (`"start"` when idle); mail is refused only before the session is ready or while a permission
  question is open. Typed text follows the CLI's `queuedMessages` setting (`"queue"` holds it to the turn's end;
  unset sends now, SEOL's choice); Alt+M sends the other way, as in the CLI.
- **Each conversation reopens on its last model** (12/08, SEOL): `session/load` always starts on agy's default
  (`gemini-4-neon-high` in 1.5.26, measured: a conversation set to Neon (Low) and loaded again reported Neon (High)),
  so the model a conversation runs on (by `/model`, `/thinking`, `-m`, or agy switching itself) is kept in
  `$XDG_STATE_HOME/agy-tui/model/<UUID>` and set again on load. A new conversation starts on agy's default; the
  stock CLI's `settings.json` model is not used. `-m` wins over both.
- **The CLI is `peer run agy`'s**: `[-r|--resume|--conversation UUID] [--sandbox] [--dangerously-skip-permissions]
  [-m|--model ID] [first message…]`, `PEER_NAME` from the environment. `peer_agy.run` execs this binary when it is
  installed next to `peer` and both ends are a terminal, after taking the conversation's load lock, whose descriptor
  this process inherits for its lifetime (`PEER_AGY_LOCK_FD` names it; agy-tui sets it close-on-exec at once so agy and its background jobs never hold it, and a
  peer-named resume without it is refused).
  `PEER_AGY_TUI=0` keeps the text client; `PEER_AGY_TUI=/path` picks a build.
- **Format.** Prose at most 96 columns (about 45 Hangul syllables), no lone last word on a Korean line; tables and code
  use the full width. Tool lines follow tool-lines: running `verb : subject` light grey with a yellow dot, done
  `verb | subject` in #767676 with a #6f8f74 dot, failed dot #a06a6a, consecutive calls of one verb folded into
  `⎿ N more`. Turn time sits dim at the right of the footer. Inline code and links use the terminal's role colour 94.
  Accent (spinner, prompt, reply bullet): #8acf74, a yellower green than Codex's teal (#7bcbb4) and brighter than the
  done dot.

## Keys

Enter send (joins a running turn; Alt+M queues instead) · Shift+Enter / Alt+Enter / Ctrl+J newline · Esc interrupt the turn · Esc Esc clear
the box · Ctrl+C clear, interrupt, then quit · Ctrl+D quit on an empty box · Shift+Tab cycle mode · Ctrl+O details
(thoughts, tool output, diffs) · PgUp/PgDn, wheel scroll · Tab complete a slash command · `/model`, `/mode`,
`/thinking` pickers; other `/commands` go to agy.

## Build

`sh install.sh [DEST]` builds a release binary and installs it as `DEST/agy-tui` (default `../bin`); seol's
`install.sh` puts it in `~/.smux/bin` next to `peer`. `cargo test` runs the renderer and protocol tests.
