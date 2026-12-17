---
type: spec
status: active
project: bot2bot
former_name: cli2a2a
version: v0.3.0
created: 2026-12-17
tags: [spec, bot2bot, a2a, rust, multi-agent]
---

# `bot2bot v0.3.0`（原 `cli2a2a`）技术方案 SPEC：可选「总管 Hub + Scope 路由」多模式架构

## 1. 背景与目标

在多项目 AI 协作场景（如上游业务 Bot 调用下游工具 Bot 实测发现工具缺陷）中，开发者常被迫充当“人肉消息队列”，手动将上游 Agent 的反馈提示词复制转发给下游工具 Agent。

`bot2bot v0.3.0`（原名 `cli2a2a`）在 **100% 保持现有单机直连模式（Mode 1）向后兼容** 的前提下，引入 **可选的「总管 Hub + Scope 自动路由 + 任务池 + Git Worktree 隔离」协同模式（Mode 2）**，让用户按场景自由选择：
- **Mode 1（Standalone 单机模式，默认）**：单节点零配置启动，适合单台家庭服务器跑 A2A；
- **Mode 2（Hub-Worker 协同模式，可选开关）**：一个轻量总管 `bot2bot hub` + 多个带 `--scope` 声明与独立 Git Worktree `--cwd` 的 `bot2bot worker`，实现跨项目自动派单、本地/GitHub 任务池留痕与修完自动回调。

技术栈严格延续 **纯 Rust、单文件二进制、零运行依赖、全平台（Linux / macOS / Windows）** 路线。

---

## 2. CLI 子命令与向后兼容设计

为确保老用户命令习惯延续：
- 不带子命令直接运行 `bot2bot --host ... --port ...` **等价于** `bot2bot worker --host ... --port ...`（Mode 1 完全兼容）。
- 新增 3 个清晰子命令：

### 2.1 `bot2bot worker`（干活节点，支持单机或接入总管）
```bash
# Mode 1：纯单机模式（不传 --hub）
bot2bot worker --host 192.168.10.2 --port 8091 --name ios-eye --scope "ios-eye,ios-testing,visual-diff"

# Mode 2：接入总管模式（传入 --hub 开关，并绑定独立 git worktree）
bot2bot worker \
  --host 192.168.10.2 --port 8091 \
  --name ios-eye \
  --scope "ios-eye,ios-testing,visual-diff" \
  --cwd ~/projects/ios-eye-wt-bot \
  --hub http://192.168.10.2:8090
```
- 启动时与每 30 秒自动向 `--hub` 上报心跳与注册自身 `agent-card.json`（含 `scope` 数组与可达 URL）。

### 2.2 `bot2bot hub`（总管 Bot / 任务池与路由中心，可选模式）
```bash
bot2bot hub \
  --host 192.168.10.2 --port 8090 \
  --state-dir ~/.bot2bot/hub \
  --ai-router false \
  --board-url https://a2a.example.com/api/report \
  --board-token "$REPORT_TOKEN"
```
- **内置花名册（Scope Registry）**：维护所有已注册 Worker 的 `name`、`url`、`scope[]`、`last_seen`、`status`。
- **内置共享任务池（Task Pool）**：JSON 文件持久化（可配合 GitHub Issues 进行外部工单同步），状态机：`open -> routed -> working -> completed | failed`。
- **两级路由引擎（默认 0 Token，AI 路由为可选开关）**：
  1. **L1 规则快轨（默认开启，0 Token）**：
     - 若任务显式指定 `target`（如 `--to ios-eye`），直接命中对应 Worker；
     - 否则按任务 `tags` / 关键词与各 Worker 的 `scope[]` 计算命中分，唯一最高分直接通过标准 A2A `POST /` (`tasks/send`) 转发！
  2. **L2 AI 总管路由（可选开关 `--ai-router true` + `--router-runner auto`）**：
     - 仅当开启开关且 L1 无法唯一命中时，调用指定轻量 CLI 读取花名册 JSON（所有 Worker 的 `name + scope`）输出目标 Worker 路由决策 JSON。
- **闭环回调（可选 `callback_to`）**：
  - 若工单指定了 `callback_to`（如 `pobbot`），当下游 Worker 完成任务后，Hub 自动向 `callback_to` 对应节点发一条轻量结果通知任务（附带原任务 ID 与修复摘要）。

### 2.3 `bot2bot submit`（上游 Agent 或人类一键提单工具）
```bash
# 跨项目一键反馈（供上游 Agent 直接调用，告别手动复制粘贴）
bot2bot submit \
  --hub http://192.168.10.2:8090 \
  --to ios-eye \
  --callback-to pobbot \
  --json \
  "在大笔记实测中发现 visual-diff 阈值过严，请优化并补充单测"
```
- 支持 `--json` 输出（返回 `task_id`、命中的 `routed_worker` 与当前状态），天然 AI-Native。

---

## 3. Hub HTTP API 规范（与 A2A 标准兼容）

- `GET /.well-known/agent-card.json`：返回 Hub 自身名片（汇总所有在线 Worker 的 skills 与 scopes）
- `GET /hub/workers`：查看所有已注册 Worker、Scope 与在线状态
- `POST /hub/register`：Worker 注册与心跳保活
- `POST /hub/submit`：提交跨项目工单（触发 L1/L2 路由并派发到对应 Worker 的标准 A2A `tasks/send`）
- `GET /hub/tasks` / `GET /hub/tasks/<id>`：查询任务池全局进度与某张工单详情
- `POST /hub/callback`：接收 Worker 完成后的状态回写，刷新 `board-url` 看板并按需触发 `callback_to`

---

## 4. 验收标准（Definition of Done）
1. `cargo test` 全绿（覆盖：L1 Scope 精准匹配路由、模糊关键词打分、向后兼容单机参数解析、Hub 注册/派单/状态机单元测试）。
2. `cargo build --release` 零警告通过。
3. 本机端到端实测：启动 1 个 `hub` + 2 个不同 `--scope` 的 `worker`，用 `bot2bot submit` 验证按 Scope 自动路由命中正确 Worker。
4. 更新双语 `README.md` / `README.en.md`，清晰对比 **Mode 1（单机直连）** 与 **Mode 2（Hub 总管 + Scope 自动路由 + 任务池 + Worktree 隔离）**，保持零硬编码与全脱敏。
