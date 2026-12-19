<p align="center"><img src="assets/duck.png" width="96" alt="Duck"></p>

<h1 align="center">Duck</h1>

<p align="center"><b>The terminal for working with AI coding agents.</b><br>
See every agent, approve from anywhere, and undo any step it took.</p>

<p align="center">
<a href="https://github.com/herlondf/duck/releases/latest"><img src="https://img.shields.io/github/v/release/herlondf/duck?label=release" alt="release"></a>
<img src="https://img.shields.io/badge/Windows%20·%20Linux%20·%20macOS-informational" alt="platforms">
<img src="https://img.shields.io/badge/license-MIT-green" alt="MIT">
· <a href="README.pt-BR.md">Leia em português</a>
</p>

<p align="center"><img src="docs/img/agents.png" alt="Four agents in Duck: one asking for approval, two working, one done, with the agents panel open"></p>

Duck is a GPU terminal with a built-in multiplexer. It works with the agents
you already use in the CLI (**Claude Code, Codex, Gemini CLI, Kiro**) and
makes them visible and controllable. Your shells keep running when the window
closes.

## Why Duck

### Ctrl+Z for agents

Every step an agent takes is saved: the request, each tool call, the end of
the turn. **`Ctrl+Shift+Y`** lists the steps. Pick one to see its diff, put the
folder back the way it was after that step, undo just that step and keep what
came later, or **fork from there** into a new worktree with a fresh agent.

It sees everything that changed on disk, not only the agent's own edits:
`sed -i`, `npm install`, a script that deletes files. It works with any agent,
and your branch, `HEAD` and staging are never touched.

<p align="center"><img src="docs/img/timeline.png" alt="Timeline: the agent's steps with the size of each change"></p>

### Every agent at a glance

- **State on every tab:** ▲ asking for approval, ◉ working, ✓ done.
- **Approve or deny without switching tabs**, from the notice in the corner
  or from the agents panel (`Ctrl+Shift+I`).
- **Message queue:** messages wait and are delivered when the agent stops.
- **Per-project policy** (`agent_policy`): allow or deny an agent's requests
  based on the folder and the command.

### Run agents side by side

- **Agent in a worktree:** its own branch, folder and dev-server port.
- **Best of N:** the same task goes to several agents at once. A
  **scoreboard** ranks them by your check (tests), the size of the change,
  the time spent and the tokens used. Pick the winner and it is merged in.
- **Loop until it passes:** when the agent stops, Duck runs your tests and
  sends the failure back until they pass.
- **Report:** time and tokens per project, week over week (`duck report`).

### Nothing gets lost

- **Shells survive:** each one runs in its own process. Closing the window, or
  even a server crash, keeps them running.
- **After a reboot:** workspaces, tabs and splits come back, and so do the
  agent conversations (`claude --resume`, `codex resume`…).

### A fast, good-looking terminal

- **GPU-rendered:** about 12k lines/s of output; window up in under 100 ms.
- **Images inside the terminal:** kitty graphics, sixel and iTerm2.
- **Command blocks:** each command shows its exit code and duration.
- **Looks:** 22 themes, pill tabs, panes as cards, a palette that also
  searches tabs, history and files.
- **A settings screen** that shows the current value of every option and
  applies changes live (`Ctrl+,`).
- **Config in Lua**, plus WASM plugins, a CLI and an MCP server, so agents
  can drive the terminal.

<p align="center"><img src="docs/img/settings.png" alt="Settings screen with toggles and values grouped by section"></p>

### Safe by default

- Tokens that show up on screen are masked, including in recordings and in
  what agents read.
- `duck guard install` blocks secrets in commits.
- Updates are signed (Ed25519) and only install after the signature is
  verified.

## Install

```sh
# Linux (x86_64, ARM64) and macOS (Apple Silicon)
curl -fsSL https://raw.githubusercontent.com/herlondf/duck/main/get.sh | sh
```

```powershell
# Windows 10/11 (PowerShell 7)
irm https://raw.githubusercontent.com/herlondf/duck/main/get.ps1 | iex
```

The first install shows a short checklist (agent hooks, shell integration,
start on login…). Add `--yes` (`-Yes` on Windows) to accept the defaults.
After that, Duck updates itself at a quiet moment, when no agent is working.
To build from source, see the [playbook](docs/PLAYBOOK.md).

Then run `duck` to open the window, or `duck doctor` to check the setup; each
problem it finds comes with the command that fixes it.

## First keys

| Key | Action |
|---|---|
| `Ctrl+Shift+P` | Command palette: commands, tabs, sessions, history, files |
| `Ctrl+Shift+I` | Agents panel: every agent, approve, queue |
| `Ctrl+Shift+Y` | Timeline: diff, rewind, undo or fork any agent step |
| `Ctrl+Shift+N` | New agent (optionally in its own worktree) |
| `Alt+\` / `Alt+-` | Split right / down |
| `Ctrl+,` | Settings |
| `Ctrl+Shift+/` | Every shortcut |

The interface is in Portuguese for now; English is planned.

## Documentation

- [Full guide](docs/GUIDE.md): every install option, updates, platform
  status, the agent features in detail, phone, extensions, how Duck compares.
- [Playbook](docs/PLAYBOOK.md): install, every extension, troubleshooting.
- [Full manual (Portuguese)](docs/MANUAL.pt-BR.md): every key, the CLI, the
  agent features, security and the architecture.
- [Writing extensions](docs/EXTENSIONS.md) · [Security](SECURITY.md) ·
  [Example config](duck.example.lua)

## Credits and license

Terminal emulation by [alacritty_terminal](https://github.com/alacritty/alacritty);
rendering by [wgpu](https://wgpu.rs) and [glyphon](https://github.com/grovesNL/glyphon).
Bundled font: JetBrains Mono (OFL 1.1) patched by [Nerd Fonts](https://www.nerdfonts.com).
Inspired by WezTerm, Warp, Ghostty, kitty, Zellij and Wave.

MIT, see [LICENSE](LICENSE). The bundled font keeps its own license
([fonts/OFL.txt](fonts/OFL.txt)).
