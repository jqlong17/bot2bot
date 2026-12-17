mod runner;
mod state;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::Local;
use clap::Parser;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::runner::split_simple_args;
use crate::state::{ServerConfig, TaskRecord, TaskStatus, VERSION};

#[derive(Parser)]
#[command(
    name = "cli2a2a",
    version,
    about = "Turn any AI Coding CLI (agy / claude / codex / gemini / custom) into a standard A2A worker"
)]
struct Args {
    /// Bind IP (strongly recommended: 127.0.0.1 or WireGuard/LAN private IP)
    #[arg(long, env = "A2A_HOST", default_value = "127.0.0.1")]
    host: String,

    /// Listen TCP port
    #[arg(long, env = "A2A_PORT", default_value_t = 8090)]
    port: u16,

    /// Agent display name shown in agent-card.json and dashboard
    #[arg(long, env = "A2A_NAME", default_value = "Home-A2A-Worker")]
    name: String,

    /// CLI runner backend: auto | agy | claude | codex | gemini | custom
    #[arg(long, env = "A2A_RUNNER", default_value = "auto")]
    runner: String,

    /// Custom command template containing {prompt}, e.g. 'my-cli -p "{prompt}"'
    #[arg(long, env = "A2A_CUSTOM_CMD")]
    custom_cmd: Option<String>,

    /// Extra flags appended to the CLI invocation
    #[arg(long, env = "A2A_EXTRA_ARGS", default_value = "")]
    extra_args: String,

    /// Default working directory for executed tasks
    #[arg(long, env = "A2A_CWD", default_value = "~")]
    cwd: String,

    /// Directory to persist task JSON state files
    #[arg(long, env = "A2A_TASKS_DIR", default_value = "~/.cli2a2a/tasks")]
    tasks_dir: String,

    /// Optional HTTP/HTTPS proxy URL passed to child CLI and board reporter
    #[arg(long, env = "A2A_PROXY")]
    proxy: Option<String>,

    /// Optional read-only dashboard report endpoint (e.g. https://a2a.example.com/api/report)
    #[arg(long, env = "A2A_BOARD_URL")]
    board_url: Option<String>,

    /// Optional Bearer token for dashboard reporting
    #[arg(long, env = "A2A_BOARD_TOKEN")]
    board_token: Option<String>,
}

fn respond_json(req: Request, status: u16, body: &Value) {
    let text = serde_json::to_string_pretty(body).unwrap_or_else(|_| "{}".into());
    let header = Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..])
        .expect("valid header");
    let resp = Response::from_string(text)
        .with_status_code(status)
        .with_header(header);
    let _ = req.respond(resp);
}

fn handle_request(mut req: Request, cfg: Arc<ServerConfig>) {
    let method = req.method().clone();
    let url = req.url().to_string();

    if method == Method::Get {
        match url.as_str() {
            "/.well-known/agent-card.json" | "/.well-known/agent.json" => {
                respond_json(req, 200, &cfg.agent_card());
            }
            "/health" => {
                let runners: Vec<&String> = cfg.available_runners.keys().collect();
                respond_json(
                    req,
                    200,
                    &json!({
                        "status": "ok",
                        "version": VERSION,
                        "defaultRunner": cfg.default_runner,
                        "availableRunners": runners
                    }),
                );
            }
            "/tasks" => {
                respond_json(req, 200, &json!({ "tasks": cfg.list_tasks(20) }));
            }
            _ => {
                respond_json(req, 404, &json!({ "error": "not found" }));
            }
        }
        return;
    }

    if method == Method::Post {
        let mut raw = String::new();
        if req.as_reader().read_to_string(&mut raw).is_err() {
            respond_json(
                req,
                400,
                &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Read error"}}),
            );
            return;
        }
        let Ok(payload) = serde_json::from_str::<Value>(&raw) else {
            respond_json(
                req,
                400,
                &json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}),
            );
            return;
        };

        let rpc_id = payload.get("id").cloned().unwrap_or(Value::Null);
        let rpc_method = payload
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = payload.get("params").cloned().unwrap_or_else(|| json!({}));

        match rpc_method {
            "tasks/send" | "message/send" => {
                let task_id = params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        let ts = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_millis())
                            .unwrap_or(0);
                        format!("task-{}", ts % 10_000_000)
                    });

                let mut prompt = params
                    .get("message")
                    .and_then(|m| m.get("parts"))
                    .and_then(|p| p.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();

                if prompt.is_empty() {
                    prompt = params
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                }

                if prompt.trim().is_empty() {
                    respond_json(
                        req,
                        400,
                        &json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32602, "message": "Empty prompt"}}),
                    );
                    return;
                }

                let meta = params.get("metadata");
                let runner = meta
                    .and_then(|m| m.get("runner"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| cfg.default_runner.clone());

                let cwd = meta
                    .and_then(|m| m.get("cwd"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| cfg.default_cwd.to_string_lossy().to_string());

                let now = Local::now().format("%Y-%m-%dT%H:%M:%S%z").to_string();
                let record = TaskRecord {
                    id: task_id.clone(),
                    runner: runner.clone(),
                    created_at: now.clone(),
                    updated_at: now,
                    cwd: cwd.clone(),
                    prompt: prompt.clone(),
                    status: TaskStatus {
                        state: "working".into(),
                        message: None,
                    },
                };

                if let Err(e) = cfg.save_task(&record) {
                    respond_json(
                        req,
                        500,
                        &json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32000, "message": e.to_string()}}),
                    );
                    return;
                }

                let board_cfg = Arc::clone(&cfg);
                std::thread::spawn(move || board_cfg.report_to_board());
                cfg.spawn_task(task_id, prompt, runner, cwd);

                respond_json(
                    req,
                    200,
                    &json!({"jsonrpc": "2.0", "id": rpc_id, "result": record}),
                );
            }
            "tasks/get" => {
                let tid = params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                match cfg.load_task(tid) {
                    Some(t) => respond_json(
                        req,
                        200,
                        &json!({"jsonrpc": "2.0", "id": rpc_id, "result": t}),
                    ),
                    None => respond_json(
                        req,
                        404,
                        &json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32001, "message": "Task not found"}}),
                    ),
                }
            }
            "tasks/list" => {
                respond_json(
                    req,
                    200,
                    &json!({"jsonrpc": "2.0", "id": rpc_id, "result": {"tasks": cfg.list_tasks(20)}}),
                );
            }
            _ => {
                respond_json(
                    req,
                    400,
                    &json!({"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32601, "message": format!("Method not found: {}", rpc_method)}}),
                );
            }
        }
        return;
    }

    respond_json(req, 405, &json!({ "error": "method not allowed" }));
}

fn main() -> Result<()> {
    let args = Args::parse();
    let extra = split_simple_args(&args.extra_args);
    let cfg = Arc::new(ServerConfig::new(
        args.host,
        args.port,
        args.name,
        args.runner,
        args.custom_cmd,
        extra,
        args.cwd,
        args.tasks_dir,
        args.proxy,
        args.board_url,
        args.board_token,
    )?);

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let server = Server::http(&addr).map_err(|e| anyhow::anyhow!("Failed to bind {}: {}", addr, e))?;

    let detected: Vec<&String> = cfg.available_runners.keys().collect();
    println!(
        "cli2a2a v{} (Rust) listening on http://{} (default runner: {}, detected: {:?})",
        VERSION, addr, cfg.default_runner, detected
    );

    if cfg.board_url.is_some() && cfg.board_token.is_some() {
        let hb_cfg = Arc::clone(&cfg);
        std::thread::spawn(move || loop {
            hb_cfg.report_to_board();
            std::thread::sleep(Duration::from_secs(60));
        });
    }

    for req in server.incoming_requests() {
        let req_cfg = Arc::clone(&cfg);
        std::thread::spawn(move || handle_request(req, req_cfg));
    }

    Ok(())
}
