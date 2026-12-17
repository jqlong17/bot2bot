<p align="center">
  <img src="./assets/banner.jpg" alt="cli2a2a — Turn Any AI CLI into a Standard A2A Worker" width="100%" />
</p>

# cli2a2a

<p align="center">
  <a href="./README.md">简体中文</a> | <strong>English</strong>
</p>

> **Turn any AI Coding CLI (Antigravity / Claude Code / Codex / Gemini CLI / Custom) into a standard A2A (Agent-to-Agent) worker in 1 minute.**  
> **Single Rust binary, zero runtime dependencies** (Linux / macOS / Windows), built for private WireGuard HomeLabs with an optional free Cloudflare Workers read-only progress dashboard.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Made%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS%20%7C%20Windows-brightgreen.svg)](https://github.com/jqlong17/cli2a2a/releases)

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

## Quick Start

Download a prebuilt single binary for **Linux x86_64**, **macOS ARM64**, or **Windows x86_64 (`.exe`)** from [Releases](https://github.com/jqlong17/cli2a2a/releases), or build from source:

```bash
git clone https://github.com/jqlong17/cli2a2a.git
cd cli2a2a
cargo build --release

# Recommended: bind strictly to localhost or a WireGuard/Tailscale private IP
./target/release/cli2a2a --host 127.0.0.1 --port 8090 --name "Home-Worker" --runner auto
```

Inspect the standard A2A Agent Card:
```bash
curl http://127.0.0.1:8090/.well-known/agent-card.json
```

Dispatch an async task (optionally choosing `metadata.runner` per task):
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

## Optional Read-Only Dashboard

See `dashboard-worker/` for a ready-to-deploy Cloudflare Workers read-only status board. Pass `--board-url` and `--board-token` to `cli2a2a.py` to push heartbeats and task telemetry automatically while keeping your worker strictly inside your private network.

## License

MIT © 2026 [jqlong17](https://github.com/jqlong17)
