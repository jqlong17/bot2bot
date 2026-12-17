<p align="center">
  <img src="./assets/bot2bot-banner.jpg" alt="bot2bot — Multi-Bot A2A Collaboration & Scope-Routed Hub" width="100%" />
</p>

# bot2bot

<p align="center">
  <a href="./README.md">简体中文</a> | <strong>English</strong>
</p>

> **`bot2bot` (formerly `cli2a2a`)** — built on the standard **A2A (Agent-to-Agent)** protocol, turning any AI Coding CLI (Antigravity / Claude Code / Codex / Gemini CLI / Custom) into an autonomous collaborative Bot. Supports **Standalone Direct mode (Mode 1)** and **Hub Coordinator + Scope Auto-Routing + GitHub/Local Task Pool + Git Worktree Isolation (Mode 2)**.  
> **Single Rust binary, zero runtime dependencies** (Linux / macOS / Windows), designed for private WireGuard HomeLabs with an optional free Cloudflare Workers read-only progress dashboard.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Made%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS%20%7C%20Windows-brightgreen.svg)](https://github.com/jqlong17/bot2bot/releases)

---

## Two Operating Modes (v0.3.1)

`bot2bot` (formerly `cli2a2a`) stays **100% backward compatible** with single-node standalone usage while adding an optional Hub + Scope Router mode for multi-Bot, multi-project collaboration:

| Aspect | Mode 1: Standalone Direct (Default) | Mode 2: Hub + Scope Auto-Routing + Task Pool + Git Worktree Isolation (v0.3.0) |
| --- | --- | --- |
| **Best for** | Single HomeLab host or direct A2A worker | Multiple project-specific Bots with automated cross-project dispatch, isolated worktrees & callbacks |
| **Command** | `bot2bot --host ... --port ...` (alias for `bot2bot worker`) | 1 `bot2bot hub` + N `bot2bot worker --scope ... --hub ...` |
| **Routing** | Caller sends A2A JSON-RPC directly to worker | **L1 Rule/Scope fast path (default, 0 Token)** + optional **L2 `--ai-router`** fallback |
| **Task Pool & Isolation** | Per-worker JSON task directory | Hub local JSON task pool (`open -> routed -> working -> completed \| failed`) + GitHub Issues workflow + isolated **Git Worktree** per worker/task via `--cwd` |
| **Cross-project dispatch** | Manual prompt copy-paste | `bot2bot submit --json` (AI-Native CLI) with `--callback-to` closed-loop notifications |

---

## Supported Runners

| Runner | CLI | Default Invocation |
| --- | --- | --- |
| `agy` | Antigravity CLI | `agy -p "<prompt>" --dangerously-skip-permissions --output-format text` |
| `claude` | Claude Code | `claude -p "<prompt>" --dangerously-skip-permissions` |
| `codex` | OpenAI Codex CLI | `codex exec "<prompt>"` |
| `gemini` | Gemini CLI | `gemini -p "<prompt>"` |
| `custom` | Any custom CLI | `--custom-cmd 'my-cli -p "{prompt}"'` |
| `auto` | Auto-discover (default) | Detects installed CLIs in `PATH` and advertises them in `agent-card.json` |

---

## Installation

Download a prebuilt single binary for **Linux x86_64**, **macOS ARM64**, or **Windows x86_64 (`.exe`)** from [Releases](https://github.com/jqlong17/bot2bot/releases), or build from source:

```bash
git clone https://github.com/jqlong17/bot2bot.git
cd bot2bot
cargo build --release
```

> Note: `jqlong17/cli2a2a` has been renamed in place to `jqlong17/bot2bot`; legacy URLs and `git clone` links redirect here automatically.

---

## Mode 1: Standalone Direct Worker (Default)

Running `bot2bot` without a subcommand is identical to `bot2bot worker` and preserves full backward compatibility:

```bash
# Recommended: bind strictly to localhost or a WireGuard/Tailscale private IP
./target/release/bot2bot --host 127.0.0.1 --port 8090 --name "bot2bot-Worker" --runner auto
```

Inspect the standard A2A Agent Card:
```bash
curl http://127.0.0.1:8090/.well-known/agent-card.json
```

Dispatch an async task (optionally choosing `metadata.runner` and `metadata.cwd` per task):
```bash
curl -X POST http://127.0.0.1:8090/ \
  -H "Content-Type: application/json" \
  -d '{
    "jsonrpc": "2.0",
    "id": "1",
    "method": "tasks/send",
    "params": {
      "id": "demo-01",
      "metadata": { "cwd": "~/projects/demo", "runner": "claude" },
      "message": {
        "role": "user",
        "parts": [{ "type": "text", "text": "Summarize this repository in 5 bullet points." }]
      }
    }
  }'
```

---

## Mode 2: Hub + Scope Routing + Task Pool + Git Worktree Isolation (v0.3.0)

### 1. Start the Hub Coordinator
```bash
# Default --ai-router false uses deterministic L1 Scope/Rule routing (0 Token)
./target/release/bot2bot hub \
  --host 127.0.0.1 \
  --port 8090 \
  --state-dir ~/.bot2bot/hub \
  --ai-router false
```
> Pass `--ai-router true --router-runner auto` to enable optional L2 AI routing fallback when L1 rules cannot uniquely match a worker.

### 2. Attach Scoped Workers with Isolated Git Worktrees
```bash
# Create an isolated git worktree so parallel Bots never step on each other's branch
git -C ~/projects/ios-eye worktree add ../ios-eye-wt-bot -b bot/visual-diff

./target/release/bot2bot worker \
  --host 127.0.0.1 --port 8091 \
  --name ios-eye \
  --scope "ios-eye,ios-testing,visual-diff" \
  --cwd ~/projects/ios-eye-wt-bot \
  --hub http://127.0.0.1:8090

./target/release/bot2bot worker \
  --host 127.0.0.1,10.0.0.2 --port 8092 \
  --name notes-bot \
  --display-name "Notes Sync Bot" \
  --scope "notes-bot,wechat,obsidian" \
  --cwd ~/projects/notes-bot \
  --hub http://127.0.0.1:8090
```
Each worker automatically registers its `scopes`, platform metadata (`os`/`arch`), active task status, and `agent-card.json` on startup and heartbeats every 30 seconds. You can also pass `--cwd <worktree-path>` per task in `bot2bot submit`.

### 3. Submit Cross-Project Tasks (`bot2bot submit`)
```bash
# Auto-route via L1 Scope scoring (0 Token) + automatic callback notification on completion
./target/release/bot2bot submit \
  --hub http://127.0.0.1:8090 \
  --callback-to notes-bot \
  --json \
  "visual-diff threshold is too strict on large notes, please tune it and add unit tests"

# Or target a specific worker explicitly with --to and an isolated worktree --cwd
./target/release/bot2bot submit \
  --hub http://127.0.0.1:8090 \
  --to ios-eye \
  --cwd ~/projects/ios-eye-wt-bot \
  --callback-to notes-bot \
  --json \
  "Fix false positive in visual-diff, update the linked GitHub Issue, and open a PR"
```

### Hub HTTP API

| Endpoint | Description |
| --- | --- |
| `GET /.well-known/agent-card.json` | Hub A2A Agent Card aggregating online workers' `skills` and `scopes` |
| `GET /hub/workers` | List registered workers, scopes, last heartbeat, and live status |
| `POST /hub/register` | Worker registration & heartbeat keepalive |
| `POST /hub/submit` | Submit a task (runs L1/L2 routing and dispatches standard A2A `tasks/send`) |
| `GET /hub/tasks` / `GET /hub/tasks/<id>` | Query task pool progress (`?limit=N&state=...`) or a specific task |
| `POST /hub/callback` | Receive worker completion updates, refresh dashboard, and trigger `callback_to` |
| `POST /` | Standard A2A JSON-RPC endpoint (`tasks/send`, `tasks/get`, `tasks/list`) |

---

## Operations & Daemon Management (v0.3.1)

- **Multi-Host Resilient Bind**: Pass comma-separated IPs to `--host` on both `worker` and `hub` (e.g. `--host 127.0.0.1,10.0.0.2`). The first host binds synchronously (fail-fast); additional hosts (such as WireGuard/Tailscale interfaces) bind in background threads with automatic 5-second retry on boot or interface drop, and non-loopback hosts are preferred automatically for `advertise_url`.
- **Native `--env-file <PATH>`**: Load `KEY=VALUE` configuration files directly (ignoring comments/blank lines, supporting `export ` and quoted values; existing environment variables always take precedence).
- **Rich Metadata & Unified Hub Dashboard Reporting**: Configure `--display-name` and let workers auto-report `os`/`arch` and active tasks. In Mode 2, configuring `--board-url` and `--board-token` on the Hub alone pushes unified telemetry for both the Hub and all registered workers (including automatic `offline` status on TTL expiry) on a 60s timer plus immediate pushes on worker registration and task state changes.
- **Built-in `bot2bot service` Subcommand** (`launchd` on macOS, `systemd --user` on Linux):
```bash
# Preview generated unit/plist without modifying system files
bot2bot service install worker --name ios-eye --env-file ~/.config/bot2bot/ios-eye.env --dry-run

# Install, inspect, and uninstall user services (all support --json)
bot2bot service install hub --env-file ~/.config/bot2bot/hub.env
bot2bot service status --json
bot2bot service uninstall hub
```

---

## Optional Read-Only Dashboard

See `dashboard-worker/` for a ready-to-deploy Cloudflare Workers read-only status board. Pass `--board-url` and `--board-token` to either `bot2bot` (Mode 1) or `bot2bot hub` (Mode 2 unified cluster reporting) to push heartbeats and task telemetry while keeping control endpoints strictly inside your private network.

## Security Notes

Never expose worker or hub ports directly to the public internet. Bind exclusively to `127.0.0.1` or a private **WireGuard / Tailscale** interface.

## License

MIT © 2026 [jqlong17](https://github.com/jqlong17)
