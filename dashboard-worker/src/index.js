const HTML_PAGE = `<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>A2A Monitor · cli2a2a</title>
  <style>
    :root {
      --bg: #fafaf9;
      --surface: #ffffff;
      --border: #e7e5e4;
      --text: #1c1917;
      --muted: #78716c;
      --ok: #3f7d58;
      --work: #b7791f;
      --fail: #b94a48;
      --idle: #a8a29e;
      --chip: #f5f5f4;
    }
    * { box-sizing: border-box; }
    body {
      margin: 0;
      background: var(--bg);
      color: var(--text);
      font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "PingFang SC", "Hiragino Sans GB", sans-serif;
      line-height: 1.55;
      -webkit-font-smoothing: antialiased;
    }
    .wrap {
      max-width: 960px;
      margin: 0 auto;
      padding: 28px 20px 64px;
    }
    header {
      display: flex;
      justify-content: space-between;
      align-items: baseline;
      flex-wrap: wrap;
      gap: 12px;
      padding-bottom: 18px;
      border-bottom: 1px solid var(--border);
      margin-bottom: 24px;
    }
    h1 {
      margin: 0;
      font-size: 20px;
      font-weight: 600;
      letter-spacing: -0.02em;
    }
    .sub {
      color: var(--muted);
      font-size: 13px;
    }
    .section-title {
      font-size: 12px;
      font-weight: 600;
      text-transform: uppercase;
      letter-spacing: 0.06em;
      color: var(--muted);
      margin: 26px 0 12px;
    }
    .grid {
      display: grid;
      grid-template-columns: repeat(auto-fill, minmax(280px, 1fr));
      gap: 14px;
    }
    .card {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      padding: 16px 18px;
    }
    .row {
      display: flex;
      justify-content: space-between;
      align-items: center;
      gap: 8px;
    }
    .agent-name {
      font-size: 15px;
      font-weight: 600;
    }
    .dot {
      display: inline-block;
      width: 8px;
      height: 8px;
      border-radius: 50%;
      margin-right: 6px;
      vertical-align: middle;
    }
    .dot.online, .dot.completed { background: var(--ok); }
    .dot.working { background: var(--work); }
    .dot.failed { background: var(--fail); }
    .dot.offline { background: var(--idle); }
    .badge {
      font-size: 12px;
      color: var(--muted);
      background: var(--chip);
      padding: 2px 8px;
      border-radius: 999px;
      white-space: nowrap;
    }
    .meta {
      margin-top: 8px;
      font-size: 13px;
      color: var(--muted);
    }
    .current-note {
      margin-top: 10px;
      font-size: 13px;
      color: var(--text);
      background: var(--chip);
      padding: 8px 10px;
      border-radius: 6px;
      word-break: break-word;
    }
    .task-list {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 10px;
      overflow: hidden;
    }
    .task-item {
      padding: 14px 18px;
      border-bottom: 1px solid var(--border);
    }
    .task-item:last-child { border-bottom: none; }
    .task-head {
      display: flex;
      justify-content: space-between;
      align-items: center;
      flex-wrap: wrap;
      gap: 8px;
    }
    .task-id {
      font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
      font-size: 13px;
      font-weight: 600;
    }
    .task-summary {
      margin-top: 6px;
      font-size: 13px;
      color: var(--text);
      word-break: break-word;
    }
    .task-time {
      margin-top: 4px;
      font-size: 12px;
      color: var(--muted);
    }
    .empty {
      padding: 28px;
      text-align: center;
      color: var(--muted);
      font-size: 13px;
    }
    footer {
      margin-top: 32px;
      font-size: 12px;
      color: var(--muted);
      display: flex;
      justify-content: space-between;
      flex-wrap: wrap;
      gap: 8px;
    }
  </style>
</head>
<body>
  <div class="wrap">
    <header>
      <div>
        <h1>A2A Monitor</h1>
        <div class="sub">只读多机智能体进度看板 · a2a.example.com</div>
      </div>
      <div class="sub" id="updated">加载中...</div>
    </header>

    <div class="section-title">在线节点（Agents）</div>
    <div class="grid" id="agents"></div>

    <div class="section-title">任务进度（A2A Tasks）</div>
    <div class="task-list" id="tasks"></div>

    <footer>
      <span>Read-Only Telemetry · 15s 自动刷新</span>
      <span id="summary"></span>
    </footer>
  </div>

  <script>
    function esc(s) {
      return String(s ?? "").replace(/[&<>"']/g, c => ({
        "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;"
      }[c]));
    }
    function relTime(ts) {
      if (!ts) return "—";
      const diff = Math.max(0, Math.floor((Date.now() - new Date(ts).getTime()) / 1000));
      if (diff < 60) return diff + " 秒前";
      if (diff < 3600) return Math.floor(diff / 60) + " 分钟前";
      return Math.floor(diff / 3600) + " 小时前";
    }
    function stateLabel(st) {
      if (st === "working") return "进行中";
      if (st === "completed") return "已完成";
      if (st === "failed") return "失败";
      return st || "未知";
    }

    async function refresh() {
      try {
        const res = await fetch("/api/state", { cache: "no-store" });
        const data = await res.json();
        const agents = data.agents || [];
        const tasks = data.tasks || [];

        document.getElementById("updated").textContent =
          "上次刷新：" + new Date().toLocaleTimeString("zh-CN", { hour12: false });

        const agentsEl = document.getElementById("agents");
        if (!agents.length) {
          agentsEl.innerHTML = '<div class="card empty">暂无节点上报心跳</div>';
        } else {
          agentsEl.innerHTML = agents.map(a => {
            const ageSec = a.lastSeen ? (Date.now() - new Date(a.lastSeen).getTime()) / 1000 : 9999;
            const online = ageSec < 300;
            const statusText = online ? (a.status || "在线") : "离线";
            const dotCls = online ? (a.status === "working" ? "working" : "online") : "offline";
            return \`
              <div class="card">
                <div class="row">
                  <div class="agent-name"><span class="dot \${dotCls}"></span>\${esc(a.name || a.id)}</div>
                  <span class="badge">\${esc(statusText)}</span>
                </div>
                <div class="meta">\${esc(a.role || "")} · 心跳 \${relTime(a.lastSeen)}</div>
                \${a.summary ? \`<div class="current-note">\${esc(a.summary)}</div>\` : ""}
              </div>
            \`;
          }).join("");
        }

        const tasksEl = document.getElementById("tasks");
        if (!tasks.length) {
          tasksEl.innerHTML = '<div class="empty">暂无 A2A 任务记录</div>';
        } else {
          tasksEl.innerHTML = tasks.map(t => \`
            <div class="task-item">
              <div class="task-head">
                <div>
                  <span class="dot \${esc(t.state)}"></span>
                  <span class="task-id">\${esc(t.id)}</span>
                  <span class="badge" style="margin-left:6px">\${esc(t.agent || "worker")}</span>
                </div>
                <span class="badge">\${stateLabel(t.state)}</span>
              </div>
              \${t.title ? \`<div class="task-summary">\${esc(t.title)}</div>\` : ""}
              \${t.detail ? \`<div class="task-time">\${esc(t.detail)}</div>\` : ""}
              <div class="task-time">更新于：\${esc(t.updatedAt || t.createdAt || "—")}</div>
            </div>
          \`).join("");
        }

        const doneCount = tasks.filter(t => t.state === "completed").length;
        const workCount = tasks.filter(t => t.state === "working").length;
        document.getElementById("summary").textContent =
          \`节点 \${agents.length} · 进行中 \${workCount} · 已完成 \${doneCount}\`;
      } catch (e) {
        document.getElementById("updated").textContent = "刷新失败，稍后重试";
      }
    }
    refresh();
    setInterval(refresh, 15000);
  </script>
</body>
</html>`;

function jsonResp(data, status = 200) {
  return new Response(JSON.stringify(data), {
    status,
    headers: {
      "content-type": "application/json; charset=utf-8",
      "cache-control": "no-store"
    }
  });
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);

    if (request.method === "GET" && url.pathname === "/") {
      return new Response(HTML_PAGE, {
        headers: {
          "content-type": "text/html; charset=utf-8",
          "cache-control": "no-store"
        }
      });
    }

    if (request.method === "GET" && url.pathname === "/api/state") {
      const raw = await env.A2A_STATE.get("board:state", "json");
      return jsonResp(raw || { agents: [], tasks: [] });
    }

    if (request.method === "POST" && url.pathname === "/api/report") {
      const auth = request.headers.get("authorization") || "";
      const expected = env.REPORT_TOKEN ? `Bearer ${env.REPORT_TOKEN}` : "";
      if (!expected || auth !== expected) {
        return jsonResp({ error: "unauthorized" }, 401);
      }

      let body;
      try {
        body = await request.json();
      } catch {
        return jsonResp({ error: "invalid json" }, 400);
      }

      const current = (await env.A2A_STATE.get("board:state", "json")) || {
        agents: [],
        tasks: []
      };

      const nowIso = new Date().toISOString();

      if (body.agent && body.agent.id) {
        const agent = { ...body.agent, lastSeen: nowIso };
        const idx = current.agents.findIndex(a => a.id === agent.id);
        if (idx >= 0) current.agents[idx] = agent;
        else current.agents.push(agent);
      }

      if (Array.isArray(body.tasks)) {
        const incomingById = new Map();
        for (const t of body.tasks) {
          if (t && t.id) incomingById.set(t.id, t);
        }
        const merged = [];
        const seen = new Set();
        for (const t of body.tasks) {
          if (t && t.id && !seen.has(t.id)) {
            seen.add(t.id);
            merged.push(t);
          }
        }
        for (const old of current.tasks) {
          if (old && old.id && !seen.has(old.id)) {
            seen.add(old.id);
            merged.push(old);
          }
        }
        current.tasks = merged.slice(0, 40);
      }

      await env.A2A_STATE.put("board:state", JSON.stringify(current));
      return jsonResp({ ok: true, agents: current.agents.length, tasks: current.tasks.length });
    }

    return jsonResp({ error: "not found" }, 404);
  }
};
