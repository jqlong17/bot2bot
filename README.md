<p align="center">
  <img src="./assets/banner.jpg" alt="cli2a2a — Turn Any AI CLI into a Standard A2A Worker" width="100%" />
</p>

# cli2a2a

<p align="center">
  <strong>简体中文</strong> | <a href="./README.en.md">English</a>
</p>

> **一行命令，把任意 AI Coding CLI（Antigravity / Claude Code / Codex / Gemini CLI / 自定义命令）变成标准 A2A（Agent-to-Agent）协作节点。**  
> **纯 Rust 单文件编译，零运行依赖**（Linux / macOS / Windows 全平台下载即跑，连 Python 都不用装），天然支持内网 WireGuard 安全部署 + Cloudflare Workers 免费只读进度大看板。

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Made%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS%20%7C%20Windows-brightgreen.svg)](https://github.com/jqlong17/cli2a2a/releases)

---

## 为什么做 `cli2a2a`？

现在很多开发者家里都有一台闲置笔记本 / Linux 小主机（HomeLab），平时在上面装了 **Antigravity (`agy`)**、**Claude Code (`claude`)**、**Codex CLI (`codex`)** 或 **Gemini CLI (`gemini`)**。

如果你希望：
- **跨机派单**：在公司电脑或另一台 AI 上，通过标准 **A2A 协议（`/.well-known/agent-card.json` + JSON-RPC `tasks/send`）** 把写文档、写代码、调研等长任务异步丢给家里的机器后台跑；
- **零绑定单一厂商**：不管宿主机装的是哪家 AI CLI，全部统一接入，甚至可以按任务动态切换 `runner`；
- **控制面与展示面分离**：把能改文件的 A2A 派单接口锁在 WireGuard / 局域网内网，同时把进度心跳单向汇报到免费只读大看板（手机随时刷进度，绝不暴露内网控制口）。

`cli2a2a` 就是为此而生的极简单文件桥接器。

---

## 支持的 AI CLI 适配器

| Runner | 对应 CLI | 默认执行命令 |
| --- | --- | --- |
| `agy` | Antigravity CLI | `agy -p "<prompt>" --dangerously-skip-permissions --output-format text` |
| `claude` | Claude Code | `claude -p "<prompt>" --dangerously-skip-permissions` |
| `codex` | OpenAI Codex CLI | `codex exec "<prompt>"` |
| `gemini` | Gemini CLI | `gemini -p "<prompt>"` |
| `custom` | 任意自定义 CLI | 通过 `--custom-cmd 'my-cli -p "{prompt}"'` 自定义模板 |
| `auto` | 自动嗅探（默认） | 自动扫描本机 `PATH` 中已安装的 AI CLI，并全部写入 `agent-card.json` |

---

## 快速开始（1 分钟跑通）

### 1. 下载单文件二进制（推荐）或源码编译
前往 [Releases](https://github.com/jqlong17/cli2a2a/releases) 下载对应平台单文件（**Linux x86_64** / **macOS ARM64** / **Windows x86_64 `.exe`**），解压即可运行；或从源码编译：
```bash
git clone https://github.com/jqlong17/cli2a2a.git
cd cli2a2a
cargo build --release

# 强烈建议只绑定在内网 / WireGuard IP（例如 10.77.0.1），不要暴露到公网
./target/release/cli2a2a \
  --host 127.0.0.1 \
  --port 8090 \
  --name "Home-Worker" \
  --runner auto
```

### 2. 查看标准 A2A 名片（Agent Card）
```bash
curl http://127.0.0.1:8090/.well-known/agent-card.json
```

### 3. 通过标准 A2A 协议异步派发任务
```bash
# 使用默认自动嗅探的 CLI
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
        "parts": [{ "type": "text", "text": "Summarize the project architecture in 5 bullet points." }]
      }
    }
  }'
```

### 4. 查询任务进度与最终结果
```bash
curl -X POST http://127.0.0.1:8090/ \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":"2","method":"tasks/get","params":{"id":"demo-01"}}'
```

---

## 可选：部署免费只读进度大看板（Cloudflare Workers）

仓库内置了 `dashboard-worker/` 模板：
1. 在 Cloudflare 创建 KV 命名空间并填入 `dashboard-worker/wrangler.example.jsonc`；
2. 执行 `wrangler deploy` 并设置汇报密钥 `wrangler secret put REPORT_TOKEN`；
3. 启动 `cli2a2a.py` 时加上 `--board-url https://a2a.example.com/api/report --board-token <TOKEN>`，即可自动定时向看板汇报在线心跳与所有任务进度。

---

## 安全建议
- **永远不要**把 `cli2a2a.py` 的派单端口直接暴露到公网，推荐仅监听在 **WireGuard / Tailscale 私网 IP** 或 `127.0.0.1`。
- 只读看板与派单接口严格分离，看板端仅开放 `GET` 展示，写入接口使用独立 Bearer Token 鉴权。

## 开源协议

MIT © 2026 [jqlong17](https://github.com/jqlong17)
