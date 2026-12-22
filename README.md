<div align="center">

<img src="assets/logo.png" alt="Luvus logo" width="200" />

# Luvus

**Mission control for your AI coding agents.**

Run every agent and shell side by side in one terminal, see at a glance which
one needs you, and close the window without stopping any of them.

[![crates.io](https://img.shields.io/crates/v/luvus.svg)](https://crates.io/crates/luvus)
[![ci](https://github.com/RizRiyz/luvus/actions/workflows/ci.yml/badge.svg)](https://github.com/RizRiyz/luvus/actions/workflows/ci.yml)
[![docs](https://img.shields.io/badge/docs-luvus.dev-c6ff1a.svg)](https://luvus.dev/docs/)
![license](https://img.shields.io/badge/license-Apache--2.0-blue.svg)
![platforms](https://img.shields.io/badge/platforms-macOS%20·%20Linux%20·%20FreeBSD%20·%20Windows-lightgrey.svg)

**[Website](https://luvus.dev)** · **[Documentation](https://luvus.dev/docs/)** · **[Your first session](https://luvus.dev/docs/getting-started/first-session/)** · **[Releases](https://github.com/RizRiyz/luvus/releases)**

<br />

<sub>Sponsored by</sub>

<a href="https://layerbeat.com">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/sponsors/layerbeat-white.svg" />
    <img src="assets/sponsors/layerbeat-black.svg" alt="Layerbeat" width="160" />
  </picture>
</a>

</div>

## Why Luvus

- **Know which agent needs you.** Supported agents are detected automatically,
  with no plugin or hook required. The AGENTS sidebar shows each one as
  working, blocked, done, or idle, with its session title, tokens, cost, and
  context use. Optional sounds tell you when one blocks or finishes.
- **Nothing stops when you leave.** A background server keeps your workspaces,
  tabs, panes, shells, and agents running after you detach or close the
  terminal. After a reboot, Luvus restores your layouts and resumes each
  supported agent's own conversation.
- **Review without leaving the terminal.** Browse a Git-aware file tree, review
  staged and unstaged changes in the native DIFF view, leave review notes, and
  send focused feedback straight to a live agent.
- **One keyboard and mouse model.** Click, drag, and scroll everything, or use
  the `Ctrl+Space` prefix. Panes, tabs, and agents are also scriptable from
  the CLI.

## Install

```sh
# macOS, Linux, and FreeBSD
curl -fsSL https://luvus.dev/install.sh | sh

# Homebrew
brew install RizRiyz/luvus/luvus

# Nix
nix profile install github:RizRiyz/luvus
```

```powershell
# Windows PowerShell
irm https://luvus.dev/install.ps1 | iex
```

Every release also ships `.deb` and `.rpm` packages. See
[Installation](https://luvus.dev/docs/getting-started/installation/) for all
options.

## Quick start

```sh
cd ~/code/my-project
luvus          # start, or reattach to your session
```

Split a pane and start an agent in it (`claude`, `codex`, `copilot`,
`opencode`, …). It appears in the AGENTS sidebar with its live state.

| Keys | Action |
|---|---|
| `Ctrl+Space` `v` / `s` | Split side by side / stacked |
| `Ctrl+Space` arrows or `hjkl` | Move focus between panes |
| `Ctrl+Space` `c` | New tab |
| `Ctrl+Space` `z` | Zoom the focused pane |
| `Ctrl+Space` `m` | Mission Control |
| `Ctrl+Space` `t` | Switch named sessions |
| `Ctrl+Space` `q` | Detach (everything keeps running) |
| `Ctrl+Space` `?` | All shortcuts |

```sh
luvus doctor   # check your setup: git, gh, ssh
luvus update   # install the newest release
```

**macOS:** turn off *Select the previous input source* in **System Settings →
Keyboard → Keyboard Shortcuts → Input Sources** so `Ctrl+Space` reaches Luvus.

## Features

### Agents

- **Live status** for every supported agent, plus Mission Control for usage
  across all of them. Jump straight to the next blocked or working agent.
- **Agent workflows:** start, name, message, inspect, wait for, resume, and
  send keys to agents. Fork Claude, Grok, Codex, Pi, and OMP sessions with
  their context intact.
- **Commander:** send prompts to exact agent panes, or commands to exact shell
  panes, from one composer, to several targets at once, without leaving your
  current pane.

### Workspace

- **Persistent workspaces and named sessions:** open, rename, pin, and switch
  projects. Optionally keep pane screens out of the saved snapshot.
- **Panes and tabs:** split, resize, zoom, move, rename, swap, and transpose
  with the mouse, the keyboard, or the CLI. Optionally focus the pane under
  the mouse.
- **Terminal tools:** per-pane scrollback memory, search across pane history,
  copy mode, terminal hyperlinks, clipboard image paste, and full-screen
  terminal apps.

### Code and Git

- **Files:** a Git-aware tree with fuzzy find, search and filter, create and
  rename, and open in a pane, tab, preview, or your editor.
- **DIFF review:** staged, worktree, untracked, and conflicted changes kept
  separate, with review notes you can send to an agent.
- **Git and GitHub:** status, branches, commits, contributors, pull requests,
  issues, and repository activity.

### Automation

- **Worktrees and orchestration:** create worktrees, coordinate dependent
  tasks with project-scoped queues and path leases, assign agents, schedule
  timezone-aware recurring work, run quality gates, and merge finished work.
- **Universal Harness Protocol:** build harnesses and orchestrators on the
  versioned UHP 1.0 method registry, with owner-only local IPC, snapshots,
  event streams, exact input, and semantic waits.

### Anywhere

- **Remote machines:** save SSH machine profiles and switch between local and
  remote workspaces in one window, or attach directly with `--remote`. Remote
  sessions keep running when you switch away.
- **Luvus Web:** an optional browser client for your live workspaces and
  terminals. It is read-only by default; control is opt-in. Pair devices by
  link or QR code. Phone access needs a trusted TLS tunnel.

### Make it yours

- **Themes:** composable local and community themes, or follow your terminal's
  own colors and its light or dark appearance.
- **Layout and keys:** two movable sidebars, Top and Bottom Luvus Bar widgets,
  remappable keys and prefix, and presets.
- **Modules:** add actions, events, settings, startup hooks, panes, sidebar
  docks, and bar widgets.
- **9 languages:** English, Español, Português, Français, Deutsch, Bahasa
  Indonesia, 中文, 日本語, and 한국어.

## Supported agents

| Agent | Live status | Session resume | Precise events (hook) |
|---|:---:|:---:|:---:|
| Claude Code | ✓ | ✓ | ✓ |
| GitHub Copilot CLI | ✓ | ✓ | ✓ |
| Codex | ✓ | ✓ | ✓ |
| opencode | ✓ | ✓ | ✓ |
| Kimi | ✓ | ✓ | ✓ |
| Grok | ✓ | ✓ | ✓ |
| Oh My Pi (omp) | ✓ | ✓ | ✓ |
| Antigravity CLI | ✓ | ✓ | session only |
| Letta Code | ✓ | ✓ with integration | session only |
| Hermes CLI | ✓ | ✓ with integration | session only |
| Devin | ✓ | ✓ with integration | session only |
| Pi | ✓ | ✓ | No |
| Muse Code | ✓ | ✓ | No |
| Fx | ✓ | ✓ | No |
| Cursor | ✓ | resume command | No |
| Kilo Code | ✓ | exact-ID resume | No |
| Arc Studio CLI | ✓ | No | No |
| Gemini · Aider · Amp · Droid · Qwen · Kiro · Command Code | ✓ | No | No |

Live status works without any agent integration. Hooks make state changes
exact instead of inferred. See [Agents](https://luvus.dev/docs/guides/agents/)
for setup.

## Documentation

| Start here | Go further |
|---|---|
| [Installation](https://luvus.dev/docs/getting-started/installation/) | [Orchestration](https://luvus.dev/docs/guides/orchestration/) |
| [Your first session](https://luvus.dev/docs/getting-started/first-session/) | [Remote machines](https://luvus.dev/docs/guides/machines/) |
| [Concepts](https://luvus.dev/docs/getting-started/concepts/) | [Luvus Web](https://luvus.dev/docs/guides/web/) |
| [Agents](https://luvus.dev/docs/guides/agents/) | [Writing modules](https://luvus.dev/docs/extend/writing-modules/) |
| [DIFF review](https://luvus.dev/docs/guides/diff/) | [Security model](https://luvus.dev/docs/explanation/security/) |

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) for setup, tests, and pull request
requirements. To add a native agent, start with
[Adding Agent Support](https://luvus.dev/docs/extend/adding-agent-support/).
Report vulnerabilities privately through [SECURITY.md](SECURITY.md).

## License

[Apache License 2.0](LICENSE)
