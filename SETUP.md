# Setting up seol

Use these steps when someone asks you to install seol. The session host keeps a running process independent of its views. After a reboot, the restore service can reopen saved conversations, not the original processes.

## 1. Check what the machine has

- Apple Silicon: macOS 14+ for SpaceManager, macOS 26+ for Fine. Linux: session tools and peer without the apps.
- `git` and `python3` 3.9+ (on a Mac both come with the Command Line Tools: `xcode-select --install`).
- On an Apple Silicon Mac with a matching release, the apps, `peer-hold` and `agy-tui` come prebuilt from the release.
- On Linux, or with `--from-source`, Rust (`cargo`) builds `peer-hold` and `agy-tui`, and on a Mac building the apps needs **Xcode with the macOS 26 SDK** (the Command Line Tools lack the SwiftUI macros the apps use).
- Claude Code and/or Codex installed and logged in. seol starts them as they are.

Confirm missing dependencies and the target machine before installing.

## 2. Ask the choices that are theirs

Explain that setup adds hooks, peer command permissions and user services. Offer the two options below. Omit both unless the person opts in.

- **Idle Claude sessions take messages at once** (`--accept-inbound`): sets `"crossSessionInbound": "accept"` in `~/.claude/settings.json`. This accepts messages from any local process running as this user.
- **Plain `codex` starts reachable** (`--codex-alias`): adds `alias codex='peer run codex'` to their shell rc.

## 3. Install

```sh
git clone --recursive https://github.com/oesoll/seol ~/.local/share/seol
sh ~/.local/share/seol/install.sh   # append only the options they chose
```

On a supported Mac this normally installs both apps from the release. A source fallback needs the build dependencies above. Ensure `~/.local/bin` is on `PATH`. `--no-apps` skips them. Read every `✗` line in the output and fix it yourself; `·` lines are optional.

If Codex is installed, tell them to open `/hooks` once in a Codex session and trust the new hooks. Only the person can do that.

## 4. Show it working

In a trusted project, pick a new name. Use `--kind claude` instead if that is the installed CLI. `--ask` keeps normal permission prompts for this new session. **Without it, seol skips Claude Code and Codex approvals and bypasses the Codex sandbox.** A resumed session can use those defaults even if its initial launch used `--ask`.

```sh
peer doctor
sm spawn hello --kind codex --ask --create-only -- "Say hello in one line."
sm tail hello
```

If the name already exists, stop this example and choose another name. Use `sm attach hello` to see the session or answer first-run prompts. On a compatible Mac, `sm show hello` opens its pane in SpaceManager.

Once the new session appears in `peer`, have a **different registered agent** run `peer say hello "Say hi back to me with peer say"`. A plain shell cannot receive the reply. If you only have one agent, report that messaging has not been demonstrated. A delivery receipt alone isn't a reply.

Show the result, address any `peer doctor` errors, then offer to stop just the session created for this test (`sm stop hello`).

## Orchestration (only if they ask)

The `team-lead` skill lets one agent lead a team: your harness's subagents and seol sessions on any harness, chosen by what each model is good at and which subscription has room. It stays out of the way until someone asks for it. If the person wants it now, ask which subscriptions they have on which machine and how they want them spent, and write that in their language to `~/.config/seol/team.md`; the skill explains the rest when a lead first reads it.

## Updating

```sh
git -C ~/.local/share/seol pull --recurse-submodules && sh ~/.local/share/seol/install.sh
```

It relinks and rebuilds; running agents are restarted into the new version by sm once they are idle.

When one machine holds the working checkout, `scripts/install-to HOST` brings another machine to its commit over sm, without a push (`--dry-run` first; its header says what it leaves out).
