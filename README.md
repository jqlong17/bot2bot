<p align="center">
  <img src="./assets/bot2bot-banner.jpg" alt="bot2bot — Multi-Bot A2A Collaboration & Scope-Routed Hub" width="100%" />
</p>

# bot2bot

<p align="center">
  <strong>简体中文</strong> | <a href="./README.en.md">English</a>
</p>

> **`bot2bot`（原名 `cli2a2a`）**——基于标准 **A2A（Agent-to-Agent）** 协议，把任意 AI Coding CLI（Antigravity / Claude Code / Codex / Gemini CLI / 自定义命令）变成可编排的多 Bot 协作节点，支持**单机直连（Mode 1）**与 **Hub 总管 + Scope 自动路由 + GitHub/本地任务池 + Git Worktree 隔离（Mode 2）**。  
> **纯 Rust 单文件编译，零运行依赖**（Linux / macOS / Windows 全平台下载即跑，连 Python 都不用装），天然支持内网 WireGuard 安全部署 + Cloudflare Workers 免费只读进度大看板。

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Made%20with-Rust-orange.svg)](https://www.rust-lang.org/)
[![Platforms](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS%20%7C%20Windows-brightgreen.svg)](https://github.com/jqlong17/bot2bot/releases)

---

## 为什么做 `bot2bot`？

现在很多开发者家里都有一台闲置笔记本 / Linux 小主机（HomeLab），平时在上面装了 **Antigravity (`agy`)**、**Claude Code (`claude`)**、**Codex CLI (`codex`)** 或 **Gemini CLI (`gemini`)**。

`bot2bot v0.3.1`（原 `cli2a2a`）提供两种可自由切换的运行模式，满足从“单机直连”到“多 Bot 跨项目自动协作”的全场景需求：

| 对比项 | Mode 1：单机直连模式（默认，100% 向后兼容） | Mode 2：Hub 总管 + Scope 自动路由 + 任务池 + Worktree 隔离（v0.3.0 新增） |
| --- | --- | --- |
| **适用场景** | 单台家庭服务器 / 单个项目直连跑 A2A | 多个项目 / 多个专用 Bot 跨项目自动派单、并行隔离开发与闭环回调 |
| **启动方式** | `bot2bot --host ... --port ...`（等价于 `bot2bot worker`） | 1 个 `bot2bot hub` + N 个带 `--scope` 和 `--hub` 的 `bot2bot worker` |
| **路由机制** | 调用方直接向 Worker 发送 A2A 请求 | **L1 规则/Scope 快轨（默认 0 Token）** + 可选 **L2 `--ai-router` 兜底** |
| **任务池与隔离** | 单节点 JSON 任务目录 | Hub 本地共享任务池状态机（`open -> routed -> working -> completed \| failed`）+ GitHub Issues 协同 + 按 `--cwd` 绑定独立 **Git Worktree** 防止分支踩踏 |
| **跨项目反馈** | 手动复制提示词发给另一个 Agent | `bot2bot submit --json` 一键提单，支持 `--callback-to` 修完自动通知上游 |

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

## 安装：下载单文件二进制或源码编译

前往 [Releases](https://github.com/jqlong17/bot2bot/releases) 下载对应平台单文件（**Linux x86_64** / **macOS ARM64** / **Windows x86_64 `.exe`**），解压即可运行；或从源码编译：

```bash
git clone https://github.com/jqlong17/bot2bot.git
cd bot2bot
cargo build --release
```

> 注：原仓库 `jqlong17/cli2a2a` 已原地更名为 `jqlong17/bot2bot`，旧链接与 `git clone` 均自动重定向至此仓库。

---

## Mode 1：单机直连模式（默认，零配置）

不带子命令直接运行 `bot2bot` 与 `bot2bot worker` 完全等价，100% 兼容旧版参数：

### 1. 启动单机 Worker
```bash
# 强烈建议只绑定在内网 / WireGuard IP，不要暴露到公网
./target/release/bot2bot \
  --host 127.0.0.1 \
  --port 8090 \
  --name "bot2bot-Worker" \
  --runner auto
```

### 2. 查看标准 A2A 名片（Agent Card）
```bash
curl http://127.0.0.1:8090/.well-known/agent-card.json
```

### 3. 通过标准 A2A 协议异步派发与查询任务
```bash
# 派发任务（可按任务动态指定 metadata.runner 与 metadata.cwd）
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

# 查询任务进度与最终结果
curl -X POST http://127.0.0.1:8090/ \
  -H "Content-Type: application/json" \
  -d '{"jsonrpc":"2.0","id":"2","method":"tasks/get","params":{"id":"demo-01"}}'
```

---

## Mode 2：Hub 总管 + Scope 自动路由 + 任务池 + Git Worktree 隔离（v0.3.0）

当你同时维护多个项目（例如上游业务 Bot 与下游工具 Bot），希望告别“人肉复制粘贴反馈提示词”、并让多个 Bot 在各自工作树安全并行开发时，可以启用 Mode 2：

### 1. 启动总管 `bot2bot hub`
```bash
# 默认 --ai-router false（纯 L1 规则/Scope 路由，0 Token 消耗）
./target/release/bot2bot hub \
  --host 127.0.0.1 \
  --port 8090 \
  --state-dir ~/.bot2bot/hub \
  --ai-router false
```
> 如需在 L1 Scope 无法唯一命中时启用 **L2 AI 路由兜底**，可传入 `--ai-router true --router-runner auto`。

### 2. 为不同 Bot 挂载独立 `--scope` 与 Git Worktree 隔离目录
```bash
# 可先为并行开发创建独立 git worktree，避免多个 Bot 争抢同一分支工作区
git -C ~/projects/ios-eye worktree add ../ios-eye-wt-bot -b bot/visual-diff

# Worker A：负责视觉回归与移动端测试（运行在独立 worktree 中）
./target/release/bot2bot worker \
  --host 127.0.0.1 --port 8091 \
  --name ios-eye \
  --scope "ios-eye,ios-testing,visual-diff" \
  --cwd ~/projects/ios-eye-wt-bot \
  --hub http://127.0.0.1:8090

# Worker B：负责上游工作流与笔记同步
./target/release/bot2bot worker \
  --host 127.0.0.1,10.0.0.2 --port 8092 \
  --name notes-bot \
  --display-name "Notes Sync Bot" \
  --scope "notes-bot,wechat,obsidian" \
  --cwd ~/projects/notes-bot \
  --hub http://127.0.0.1:8090
```
Worker 启动时及每 30 秒会自动向 Hub 上报心跳、自身 `scope[]`、平台信息（`os`/`arch`）、当前任务状态与 `agent-card.json`。也可在单次提单时通过 `--cwd <worktree-path>` 为每个任务临时指定独立 Git Worktree 目录。

### 3. 一键跨项目提单（`bot2bot submit`）与任务池协作
```bash
# 方式 A：省略 --to，由 Hub L1 引擎按 Scope 自动命中 ios-eye（0 Token）
./target/release/bot2bot submit \
  --hub http://127.0.0.1:8090 \
  --callback-to notes-bot \
  --json \
  "在大笔记实测中发现 visual-diff 阈值过严，请优化并补充单测"

# 方式 B：显式指定目标 Worker（--to）、路由标签（--tags）与自定义工作目录（--cwd）
./target/release/bot2bot submit \
  --hub http://127.0.0.1:8090 \
  --to ios-eye \
  --tags "visual-diff,ios-testing" \
  --cwd ~/projects/ios-eye-wt-bot \
  --callback-to notes-bot \
  --json \
  "修复 visual-diff 对比误报，完成后更新关联 GitHub Issue 并提 PR"
```
- **本地共享任务池 + GitHub 协同**：所有工单实时落盘于 Hub 本地 JSON 任务池（`~/.bot2bot/hub/tasks/`），并可通过 `GET /hub/tasks` / `--json` 无缝对接 GitHub Issues / PR 工作流。
- **无人工干预闭环**：当 `ios-eye` 完成任务后，自动回调 Hub 的 `POST /hub/callback` 更新任务池状态；若工单带有 `--callback-to notes-bot`，Hub 会自动向 `notes-bot` 派发一条结果通知任务（附带原任务 ID 与修复摘要）。

### Hub HTTP API 一览

| 端点 | 说明 |
| --- | --- |
| `GET /.well-known/agent-card.json` | Hub 自身标准 A2A 名片（自动汇总所有在线 Worker 的 `skills` 与 `scopes`） |
| `GET /hub/workers` | 查看所有已注册 Worker、Scope、最近心跳与在线状态 |
| `POST /hub/register` | Worker 注册与心跳保活 |
| `POST /hub/submit` | 提交跨项目工单（触发 L1/L2 路由并派发标准 A2A `tasks/send`） |
| `GET /hub/tasks` / `GET /hub/tasks/<id>` | 查询全局任务池进度（支持 `?limit=N&state=completed`）或单张工单详情 |
| `POST /hub/callback` | 接收 Worker 完成回写，刷新看板并按需触发 `callback_to` 通知 |
| `POST /` | 标准 A2A JSON-RPC 入口（`tasks/send` / `tasks/get` / `tasks/list`） |

---

## v0.3.1 运维增强：多 IP 弹性监听、`--env-file` 与一键后台服务

- **多 IP 逗号绑定与 VPN 弹性重连**：`bot2bot worker` 与 `bot2bot hub` 均支持 `--host 127.0.0.1,10.0.0.2`。首个 IP 同步快速绑定，其余私网/WireGuard IP 在后台弹性监听（网卡尚未就绪或断线时每 5 秒静默重试），且默认自动优先广播非回环地址。
- **原生 `--env-file <PATH>` 配置加载**：支持直接从 `.env` 文件加载 `KEY=VALUE`（支持 `#` 注释、`export ` 前缀与引号剥离，已有环境变量优先），无需额外 wrapper 脚本。
- **Hub 统一看板汇报与富节点元数据**：支持 `--display-name` 并自动采集 `os`/`arch` 与当前执行任务；Mode 2 下只需给 Hub 配置 `--board-url` 与 `--board-token`，Hub 会自动统一向看板汇报自身与全部已注册 Worker（含实时 `online`/`working`/`offline` 状态），并在注册与任务状态变更时即时刷新。
- **内置 `bot2bot service` 后台服务管理**（自动适配 macOS `launchd` 与 Linux `systemd --user`）：
```bash
# 预览生成的 systemd / launchd 配置文件（不落盘）
bot2bot service install worker --name ios-eye --env-file ~/.config/bot2bot/ios-eye.env --dry-run

# 一键安装并启动后台服务（支持 worker / hub 与 --json）
bot2bot service install hub --env-file ~/.config/bot2bot/hub.env
bot2bot service status --json
bot2bot service uninstall hub
```

---

## 可选：部署免费只读进度大看板（Cloudflare Workers）

仓库内置了 `dashboard-worker/` 模板：
1. 在 Cloudflare 创建 KV 命名空间并填入 `dashboard-worker/wrangler.example.jsonc`；
2. 执行 `wrangler deploy` 并设置汇报密钥 `wrangler secret put REPORT_TOKEN`；
3. 启动 `bot2bot`（Mode 1 单机 Worker 或 Mode 2 Hub 统一汇报均支持）时加上 `--board-url https://a2a.example.com/api/report --board-token <TOKEN>`，即可自动定时及事件触发向看板汇报集群节点在线状态与任务进度。

---

## 安全建议
- **永远不要**把 `bot2bot` 的 Worker 或 Hub 派单端口直接暴露到公网，推荐仅监听在 **WireGuard / Tailscale 私网 IP** 或 `127.0.0.1`。
- 只读看板与派单接口严格分离，看板端仅开放 `GET` 展示，写入接口使用独立 Bearer Token 鉴权。

## 开源协议

MIT © 2026 [jqlong17](https://github.com/jqlong17)
