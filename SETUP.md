# Setting up seol

This page is for the coding agent (Claude Code, Codex, or another) that a person has asked to set up seol on their machine. When you finish, their agents run as named sessions that survive restarts, talk to each other by name, and (on a Mac) show up in the sm and Fine apps.

seol has three parts, each its own repository linked here as a submodule: **peer** (agents message each other by name), **sm** (the Mac app that lays sessions out as workspaces, tabs and panes), **Fine** (a Mac window of conversations). The session layer in this repository (`bin/`, `hold/`) is what keeps agents alive under all three.

## 1. Check what the machine has

- macOS 14+ on Apple Silicon for the apps, or Linux for the session layer and peer alone.
- `git` and `python3` 3.9+ (on a Mac both come with the Command Line Tools: `xcode-select --install`).
- On an Apple Silicon Mac that is all: the apps, `peer-hold` and `agy-tui` come prebuilt from the release.
- On Linux, or with `--from-source`, Rust (`cargo`) builds `peer-hold` and `agy-tui`, and on a Mac building the apps needs **Xcode** itself (the Command Line Tools lack the SwiftUI macros the apps use).
- Claude Code and/or Codex installed and logged in. seol starts them as they are.

Install anything missing that the person's package manager can install without questions (for example `brew install rust`). Ask before anything that needs their password.

## 2. Ask the choices that are theirs

Ask these in one short message and wait. Recommend yes to both.

- **Idle Claude sessions take messages at once** (`--accept-inbound`): sets `"crossSessionInbound": "accept"` in `~/.claude/settings.json`.
- **Plain `codex` starts reachable** (`--codex-alias`): adds `alias codex='peer run codex'` to their shell rc.

## 3. Install

```sh
git clone --recursive https://github.com/oesoll/seol ~/.local/share/seol
sh ~/.local/share/seol/install.sh --accept-inbound --codex-alias   # only the flags they agreed to
```

On a Mac this installs the two apps from the release. `--no-apps` skips them. Read every `✗` line in the output and fix it yourself; `·` lines are optional.

If Codex is installed, tell them to open `/hooks` once in a Codex session and trust the new hooks. Only the person can do that.

## 4. Show it working

```sh
sm spawn hello --kind claude --cwd ~
peer                    # hello is listed
peer say hello "say hi back to me with peer say"
```

On a Mac, open SpaceManager and Fine once so macOS asks for their permissions; `sm show hello` puts the session in front of them. Then `sm stop hello`.

Done means: `peer doctor` shows no `✗`, the person saw a message arrive, and they know `sm` and `peer` exist (`sm --help`, `peer -h`).

## Orchestration (only if they ask)

The `team-lead` skill lets one agent lead a team: your harness's subagents and seol sessions on any harness, chosen by what each model is good at and which subscription has room. It stays out of the way until someone asks for it. If the person wants it now, ask which subscriptions they have on which machine and how they want them spent, and write that in their language to `~/.config/seol/team.md`; the skill explains the rest when a lead first reads it.

## Updating

```sh
git -C ~/.local/share/seol pull --recurse-submodules && sh ~/.local/share/seol/install.sh
```

It relinks and rebuilds; running agents are restarted into the new version by sm once they are idle.

When one machine holds the working checkout, `scripts/install-to HOST` brings another machine to its commit over sm, without a push (`--dry-run` first; its header says what it leaves out).
