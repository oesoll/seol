# seol

seol keeps coding agents running independently of the terminal you use to see them. Start Codex as `review`, close its pane in SpaceManager and reconnect from a different terminal:

```sh
sm attach review
```

If you only need Claude Code and Codex to exchange messages, install [peer](https://github.com/oesoll/peer) on its own.

## What you get

The session tools run on macOS and Linux. The two apps are for Mac.

| Tool | What it does | Can I use it on its own? |
| --- | --- | --- |
| [peer](https://github.com/oesoll/peer) | Sends messages between running agents by name, without typing into their terminals. | Yes, on macOS and Linux. |
| [SpaceManager](https://github.com/oesoll/SpaceManager) (`sm`) | Shows sessions side by side in Mac workspaces, tabs and panes. | Requires seol. |
| [Fine](https://github.com/oesoll/Fine) | Keeps a list of conversations across the agent CLIs you use on your Mac. | Yes. With seol, you can also reconnect to running sessions. |

## Install

Start with Git, Python 3.9+ and a signed-in copy of Claude Code or Codex.

- **Apple Silicon Mac:** SpaceManager requires macOS 14 or later. **Fine requires macOS 26 or later.** The installer includes both apps, even on Macs that can only run SpaceManager.
- **Linux:** Install Rust (`cargo`) to build `peer-hold` and `agy-tui`. You get sessions, `peer` and the `sm` CLI without the Mac apps.

Paste this into Claude Code or Codex, or [read the setup steps](SETUP.md):

```text
Set up seol for me: read https://raw.githubusercontent.com/oesoll/seol/main/SETUP.md and follow it.
```

<details>
<summary>Install by hand, choose permissions or skip the apps</summary>

```sh
git clone --recursive https://github.com/oesoll/seol ~/.local/share/seol
sh ~/.local/share/seol/install.sh
```

The installer adds the CLIs to `~/.local/bin`, installs hooks and agent skills, and sets up user services for sleep and restore. Make sure `~/.local/bin` is on your `PATH`. As part of setup, [peer](https://github.com/oesoll/peer) adds permission rules so agents can send and read messages without a prompt each time.

Append any of these flags to the second command:

- `--accept-inbound` lets idle Claude Code sessions accept messages immediately from any process running as your user. Otherwise delivery can wait until the next turn.
- `--codex-alias` makes interactive `codex` run through `peer run codex` in new shells. It isn't needed for Codex sessions launched by `sm`.
- `--no-apps` skips the Mac apps. `--no-services` skips the user services.
- `--from-source` builds locally instead of using the prebuilt Mac release. You need Rust and, for the apps, full Xcode with the macOS 26 SDK. The installer also builds locally if it can't use the release.

In Codex, open `/hooks` once to review and trust the new hooks. Run `peer doctor` to check the installation.

</details>

## Start a session

From a trusted project directory, start Codex with a new name and a first question. Use `--kind claude` for Claude Code.

`--create-only` refuses an existing name. **`--ask` keeps permission prompts for this launch.** By default, `sm spawn` skips approvals for Claude Code and Codex and disables the Codex sandbox. Resuming a saved conversation can also use those defaults, even if you started it with `--ask`.

```sh
sm spawn review --kind codex --create-only --ask -- "How do I run this project's tests?"
sm tail review
```

To see the terminal, run `sm attach review`, or `sm show review` on a Mac with SpaceManager. Answer any first-run prompts there. Once `review` appears in `peer`, ask another registered agent to run:

```sh
peer say review "Which test covers token expiry? Reply with peer say."
```

The reply goes back to the sending agent's conversation. `delivered` means the message arrived, not that the review is finished.

## Leave and come back

A small process called `peer-hold` keeps the terminal open independently of the app. **Closing an sm agent pane removes the view. Closing a Fine tab stops its session.** Quitting either app detaches its views from managed sessions.

```sh
sm ls                 # list sessions and their states
sm stop review        # stop it deliberately
sm resume review      # reopen its saved conversation, if available
```

Idle sessions can sleep and wake on a message or when you open them. After a reboot, the restore service tries to restart interrupted sessions from saved history. It skips stopped and sleeping sessions. A running shell command does not survive a reboot.

<details>
<summary>Use the Mac apps: SpaceManager and Fine</summary>

[SpaceManager](https://github.com/oesoll/SpaceManager) lets you or an agent split a tab and arrange panes. To put a running `review` session beside a shell in a new workspace:

```sh
sm ws new demo --cwd .
sm split main.0 --ws demo --right --attach review
sm show review
```

[Fine](https://github.com/oesoll/Fine) lets you pick up a conversation from the sidebar or start one from the home screen.

Both Mac apps use [GhosttyTerminal](https://github.com/oesoll/GhosttyTerminal), a Swift view built on libghostty.

</details>

<details>
<summary>More agents, commands and updates</summary>

`sm spawn --kind` accepts `claude`, `codex`, `omo`, `agy` and `shell`. OmO uses its peer extension. Antigravity CLI uses a single ACP conversation with [agy-tui](agy-tui/README.md) when available. Both support idle delivery and resume by name. Pi, OMP and OpenCode can [exchange messages independently](https://github.com/oesoll/peer/blob/main/STANDALONE.md).

See `sm --help` and `peer -h` for commands, or the [seol](skills/seol/SKILL.md) and [peer](https://github.com/oesoll/peer/blob/main/skills/peer/SKILL.md) skills for agents.

To update a manual install:

```sh
git -C ~/.local/share/seol pull --recurse-submodules && sh ~/.local/share/seol/install.sh
```

When an engine changes, seol can restart idle sessions on the new version. [SETUP.md](SETUP.md) also covers optional team setup and updating a second machine.

</details>

[MIT License](LICENSE)

[More tools by SEOL](https://github.com/oesoll)
