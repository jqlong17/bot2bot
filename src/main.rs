mod runner;
mod state;

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use chrono::Local;
use clap::Parser;
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::runner::{split_simple_args, validate_runner};
use crate::state::{
    ServerConfig, TaskRecord, TaskStatus, VERSION, generate_task_id, is_valid_task_id,
};

const MAX_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
const DEFAULT_TASK_LIMIT: usize = 20;
const MAX_TASK_LIMIT: usize = 100;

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

fn rpc_error(status: u16, rpc_id: Value, code: i64, message: impl Into<String>) -> (u16, Value) {
    (
        status,
        json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "error": {
                "code": code,
                "message": message.into()
            }
        }),
    )
}

fn parse_query_limit(query: &str) -> usize {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "limit" {
                if let Ok(n) = v.parse::<usize>() {
                    return n.clamp(1, MAX_TASK_LIMIT);
                }
            }
        }
    }
    DEFAULT_TASK_LIMIT
}

fn handle_get(url: &str, cfg: &ServerConfig) -> (u16, Value) {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    match path {
        "/.well-known/agent-card.json" | "/.well-known/agent.json" => (200, cfg.agent_card()),
        "/health" => (
            200,
            json!({
                "status": "ok",
                "version": VERSION,
                "defaultRunner": cfg.default_runner,
                "availableRunners": cfg.available_runner_names()
            }),
        ),
        "/tasks" => {
            let limit = parse_query_limit(query);
            (200, json!({ "tasks": cfg.list_tasks(limit) }))
        }
        _ => (404, json!({ "error": "not found" })),
    }
}

fn handle_post(url: &str, raw: &str, cfg: &Arc<ServerConfig>) -> (u16, Value) {
    let (path, _) = url.split_once('?').unwrap_or((url, ""));
    if path != "/" {
        return (404, json!({ "error": "not found" }));
    }

    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        return rpc_error(400, Value::Null, -32700, "Parse error");
    };

    let Some(obj) = payload.as_object() else {
        return rpc_error(400, Value::Null, -32600, "Invalid Request");
    };

    let rpc_id = obj.get("id").cloned().unwrap_or(Value::Null);

    if let Some(ver) = obj.get("jsonrpc") {
        if ver.as_str() != Some("2.0") {
            return rpc_error(
                400,
                rpc_id,
                -32600,
                "Invalid Request: jsonrpc must be \"2.0\"",
            );
        }
    }

    let Some(rpc_method) = obj.get("method").and_then(|v| v.as_str()) else {
        return rpc_error(400, rpc_id, -32600, "Invalid Request: missing method");
    };
    if rpc_method.is_empty() {
        return rpc_error(400, rpc_id, -32600, "Invalid Request: empty method");
    }

    let params_val = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    let params = if params_val.is_null() {
        json!({})
    } else if params_val.is_object() {
        params_val
    } else {
        return rpc_error(
            400,
            rpc_id,
            -32602,
            "Invalid params: params must be an object",
        );
    };

    match rpc_method {
        "tasks/send" | "message/send" => {
            let task_id = match params.get("id") {
                None | Some(Value::Null) => generate_task_id(),
                Some(Value::String(s)) if s.is_empty() => generate_task_id(),
                Some(Value::String(s)) => {
                    if !is_valid_task_id(s) {
                        return rpc_error(
                            400,
                            rpc_id,
                            -32602,
                            "Invalid params: task id must be 1-64 ASCII letters, digits, '-', '_' or '.' (no leading '.' or '..')",
                        );
                    }
                    s.clone()
                }
                Some(_) => {
                    return rpc_error(
                        400,
                        rpc_id,
                        -32602,
                        "Invalid params: task id must be a string",
                    );
                }
            };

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
                return rpc_error(400, rpc_id, -32602, "Empty prompt");
            }

            let meta = match params.get("metadata") {
                None | Some(Value::Null) => None,
                Some(m) if m.is_object() => Some(m),
                Some(_) => {
                    return rpc_error(
                        400,
                        rpc_id,
                        -32602,
                        "Invalid params: metadata must be an object",
                    );
                }
            };

            let runner = meta
                .and_then(|m| m.get("runner"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| cfg.default_runner.clone());

            if let Err(e) = validate_runner(&runner, cfg.custom_cmd.as_deref()) {
                return rpc_error(400, rpc_id, -32602, e.to_string());
            }

            let requested_cwd = meta
                .and_then(|m| m.get("cwd"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty());
            let cwd = cfg
                .resolve_work_dir(requested_cwd)
                .to_string_lossy()
                .to_string();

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
                return rpc_error(500, rpc_id, -32000, e.to_string());
            }

            let board_cfg = Arc::clone(cfg);
            std::thread::spawn(move || board_cfg.report_to_board());
            cfg.spawn_task(task_id, prompt, runner, cwd);

            (
                200,
                json!({"jsonrpc": "2.0", "id": rpc_id, "result": record}),
            )
        }
        "tasks/get" => {
            let Some(tid) = params
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return rpc_error(400, rpc_id, -32602, "Invalid params: missing task id");
            };
            match cfg.load_task(tid) {
                Some(t) => (200, json!({"jsonrpc": "2.0", "id": rpc_id, "result": t})),
                None => rpc_error(404, rpc_id, -32001, "Task not found"),
            }
        }
        "tasks/list" => {
            let limit = params
                .get("limit")
                .and_then(|v| v.as_u64())
                .map(|n| (n as usize).clamp(1, MAX_TASK_LIMIT))
                .unwrap_or(DEFAULT_TASK_LIMIT);
            (
                200,
                json!({"jsonrpc": "2.0", "id": rpc_id, "result": {"tasks": cfg.list_tasks(limit)}}),
            )
        }
        _ => rpc_error(
            400,
            rpc_id,
            -32601,
            format!("Method not found: {}", rpc_method),
        ),
    }
}

fn handle_request(mut req: Request, cfg: Arc<ServerConfig>) {
    let method = req.method().clone();
    let url = req.url().to_string();

    if method == Method::Get {
        let (status, body) = handle_get(&url, &cfg);
        respond_json(req, status, &body);
        return;
    }

    if method == Method::Post {
        let mut buf = Vec::new();
        let read_res = req
            .as_reader()
            .take((MAX_BODY_BYTES + 1) as u64)
            .read_to_end(&mut buf);
        if read_res.is_err() {
            let (status, body) = rpc_error(400, Value::Null, -32700, "Read error");
            respond_json(req, status, &body);
            return;
        }
        if buf.len() > MAX_BODY_BYTES {
            let (status, body) = rpc_error(413, Value::Null, -32600, "Payload too large");
            respond_json(req, status, &body);
            return;
        }
        let Ok(raw) = String::from_utf8(buf) else {
            let (status, body) = rpc_error(400, Value::Null, -32700, "Invalid UTF-8 body");
            respond_json(req, status, &body);
            return;
        };

        let (status, body) = handle_post(&url, &raw, &cfg);
        respond_json(req, status, &body);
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
    let server =
        Server::http(&addr).map_err(|e| anyhow::anyhow!("Failed to bind {}: {}", addr, e))?;

    let detected = cfg.available_runner_names();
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn test_server_cfg(suffix: &str) -> (Arc<ServerConfig>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "cli2a2a_http_test_{}_{}",
            std::process::id(),
            suffix
        ));
        let _ = fs::remove_dir_all(&dir);
        let tasks_dir = dir.join("tasks");
        let cfg = Arc::new(
            ServerConfig::new(
                "127.0.0.1".into(),
                18090,
                "Test-Worker".into(),
                "custom".into(),
                Some("echo {prompt}".into()),
                vec![],
                dir.to_string_lossy().into_owned(),
                tasks_dir.to_string_lossy().into_owned(),
                None,
                None,
                None,
            )
            .unwrap(),
        );
        (cfg, dir)
    }

    #[test]
    fn test_get_routes_and_query_strings() {
        let (cfg, dir) = test_server_cfg("get_routes");

        let (st, card) = handle_get("/.well-known/agent-card.json?v=1", &cfg);
        assert_eq!(st, 200);
        assert_eq!(card["name"], "Test-Worker");
        assert_eq!(card["version"], VERSION);

        let (st, card2) = handle_get("/.well-known/agent.json", &cfg);
        assert_eq!(st, 200);
        assert_eq!(card2["name"], "Test-Worker");

        let (st, health) = handle_get("/health?ping=1", &cfg);
        assert_eq!(st, 200);
        assert_eq!(health["status"], "ok");
        assert_eq!(health["defaultRunner"], "custom");
        assert!(
            health["availableRunners"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "custom")
        );

        let (st, tasks) = handle_get("/tasks?limit=5", &cfg);
        assert_eq!(st, 200);
        assert_eq!(tasks["tasks"].as_array().unwrap().len(), 0);

        let (st, _) = handle_get("/does-not-exist", &cfg);
        assert_eq!(st, 404);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_post_path_and_jsonrpc_validation() {
        let (cfg, dir) = test_server_cfg("post_validation");

        // Wrong path -> 404
        let (st, _) = handle_post("/wrong", r#"{"jsonrpc":"2.0","id":"1","method":"tasks/list"}"#, &cfg);
        assert_eq!(st, 404);

        // Malformed JSON -> -32700
        let (st, body) = handle_post("/", "{bad", &cfg);
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32700);

        // Non-object JSON -> -32600
        for raw in ["[]", "null", "123", "\"hello\""] {
            let (st, body) = handle_post("/", raw, &cfg);
            assert_eq!(st, 400);
            assert_eq!(body["error"]["code"], -32600);
        }

        // Wrong jsonrpc version -> -32600
        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"1.0","id":"1","method":"tasks/list"}"#,
            &cfg,
        );
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32600);

        // Missing method -> -32600
        let (st, body) = handle_post("/", r#"{"jsonrpc":"2.0","id":"1"}"#, &cfg);
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32600);

        // Non-object params -> -32602
        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"2.0","id":"1","method":"tasks/send","params":"oops"}"#,
            &cfg,
        );
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32602);

        // Unknown method -> -32601
        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"2.0","id":7,"method":"tasks/nope","params":{}}"#,
            &cfg,
        );
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32601);
        assert_eq!(body["id"], 7);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_tasks_send_validation_and_get_list() {
        let (cfg, dir) = test_server_cfg("tasks_flow");

        // Invalid task id rejected
        for bad_id in ["!!!", "../evil", "a/b", ".hidden", "foo..bar"] {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": "b1",
                "method": "tasks/send",
                "params": {"id": bad_id, "prompt": "hi"}
            });
            let (st, body) = handle_post("/", &payload.to_string(), &cfg);
            assert_eq!(st, 400, "expected 400 for id {}", bad_id);
            assert_eq!(body["error"]["code"], -32602);
        }

        // Unsupported runner rejected upfront
        let payload = json!({
            "jsonrpc": "2.0",
            "id": "r1",
            "method": "tasks/send",
            "params": {"id": "bad-runner", "metadata": {"runner": "invalid_xyz"}, "prompt": "hi"}
        });
        let (st, body) = handle_post("/", &payload.to_string(), &cfg);
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32602);
        assert!(cfg.load_task("bad-runner").is_none());

        // tasks/get missing id -> 400 -32602
        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"2.0","id":"g0","method":"tasks/get","params":{"id":""}}"#,
            &cfg,
        );
        assert_eq!(st, 400);
        assert_eq!(body["error"]["code"], -32602);

        // tasks/get non-existent -> 404 -32001
        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"2.0","id":"g1","method":"tasks/get","params":{"id":"no-such-task"}}"#,
            &cfg,
        );
        assert_eq!(st, 404);
        assert_eq!(body["error"]["code"], -32001);

        // Happy path tasks/send with non-existent cwd falls back to default_cwd in TaskRecord
        let payload = json!({
            "jsonrpc": "2.0",
            "id": "ok1",
            "method": "tasks/send",
            "params": {
                "id": "unit-task-1",
                "metadata": {"runner": "custom", "cwd": "/nonexistent/dir/xyz"},
                "message": {"role": "user", "parts": [{"type": "text", "text": "hello rust"}]}
            }
        });
        let (st, body) = handle_post("/", &payload.to_string(), &cfg);
        assert_eq!(st, 200);
        assert_eq!(body["result"]["id"], "unit-task-1");
        assert_eq!(body["result"]["cwd"], dir.to_string_lossy().as_ref());

        // Wait briefly for echo thread to complete
        std::thread::sleep(Duration::from_millis(200));

        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"2.0","id":"ok2","method":"tasks/get","params":{"id":"unit-task-1"}}"#,
            &cfg,
        );
        assert_eq!(st, 200);
        assert_eq!(body["result"]["status"]["state"], "completed");
        assert_eq!(
            body["result"]["status"]["message"]["parts"][0]["text"],
            "hello rust"
        );

        // tasks/list with limit
        let (st, body) = handle_post(
            "/",
            r#"{"jsonrpc":"2.0","id":"ok3","method":"tasks/list","params":{"limit":1}}"#,
            &cfg,
        );
        assert_eq!(st, 200);
        assert_eq!(body["result"]["tasks"].as_array().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
