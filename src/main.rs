mod hub;
mod runner;
mod service;
mod state;

use std::collections::HashSet;
use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Local;
use clap::{Args as ClapArgs, Parser, Subcommand};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::hub::{HubConfig, run_hub_server, run_submit_cli};
use crate::runner::{expand_tilde, split_simple_args, validate_runner};
use crate::service::{ServiceArgs, run_service_cli};
use crate::state::{
    ServerConfig, TaskRecord, TaskStatus, VERSION, extract_env_file_arg, format_bind_addr,
    generate_task_id, is_valid_task_id, parse_csv_list, parse_env_file_content,
};

const MAX_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
const DEFAULT_TASK_LIMIT: usize = 20;
const MAX_TASK_LIMIT: usize = 100;

#[derive(Parser, Debug)]
#[command(
    name = "bot2bot",
    version,
    about = "bot2bot (formerly cli2a2a) — Turn any AI Coding CLI (agy / claude / codex / gemini / custom) into a standard A2A worker or Scope-routed Hub"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    #[command(flatten)]
    worker: WorkerArgs,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run an A2A worker node (standalone Mode 1, or attach to a Hub with --hub)
    Worker(WorkerArgs),
    /// Run the optional Hub coordinator (Scope Registry, Task Pool, L1/L2 Router & Callbacks)
    Hub(HubArgs),
    /// Submit a cross-project task to a running Hub (AI-Native, supports --json)
    Submit(SubmitArgs),
    /// Install, uninstall, or inspect user-level background services (launchd / systemd --user)
    Service(ServiceArgs),
}

#[derive(ClapArgs, Debug, Clone)]
struct WorkerArgs {
    /// Optional path to KEY=VALUE env file loaded on startup (existing env vars take precedence)
    #[arg(long, env = "A2A_ENV_FILE")]
    env_file: Option<String>,

    /// Bind IP(s), comma-separated (e.g. "127.0.0.1,10.0.0.2"; additional hosts bind resiliently)
    #[arg(long, env = "A2A_HOST", default_value = "127.0.0.1")]
    host: String,

    /// Listen TCP port
    #[arg(long, env = "A2A_PORT", default_value_t = 8090)]
    port: u16,

    /// Agent canonical name shown in agent-card.json, Hub registry and dashboard
    #[arg(long, env = "A2A_NAME", default_value = "bot2bot-Worker")]
    name: String,

    /// Optional human-friendly display name shown in agent-card.json and dashboard
    #[arg(long, env = "A2A_DISPLAY_NAME")]
    display_name: Option<String>,

    /// Comma-separated scope tags advertised to Hub & agent-card.json (e.g. "ios-eye,visual-diff")
    #[arg(long, env = "A2A_SCOPE", default_value = "")]
    scope: String,

    /// Optional Hub URL to attach this worker to (enables Mode 2 Hub-Worker collaboration)
    #[arg(long, env = "A2A_HUB")]
    hub: Option<String>,

    /// Optional reachable base URL advertised to Hub & agent-card.json (defaults to http://<host>:<port>/)
    #[arg(long, env = "A2A_ADVERTISE_URL")]
    advertise_url: Option<String>,

    /// Heartbeat interval in seconds when attached to a Hub
    #[arg(long, env = "A2A_HEARTBEAT_SECS", default_value_t = 30)]
    heartbeat_secs: u64,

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
    #[arg(long, env = "A2A_TASKS_DIR", default_value = "~/.bot2bot/tasks")]
    tasks_dir: String,

    /// Optional HTTP/HTTPS proxy URL passed to child CLI and HTTP clients
    #[arg(long, env = "A2A_PROXY")]
    proxy: Option<String>,

    /// Optional read-only dashboard report endpoint (e.g. https://a2a.example.com/api/report)
    #[arg(long, env = "A2A_BOARD_URL")]
    board_url: Option<String>,

    /// Optional Bearer token for dashboard reporting
    #[arg(long, env = "A2A_BOARD_TOKEN")]
    board_token: Option<String>,
}

#[derive(ClapArgs, Debug, Clone)]
struct HubArgs {
    /// Optional path to KEY=VALUE env file loaded on startup (existing env vars take precedence)
    #[arg(long, env = "A2A_ENV_FILE")]
    env_file: Option<String>,

    /// Bind IP(s) for Hub HTTP API, comma-separated (e.g. "127.0.0.1,10.0.0.2")
    #[arg(long, env = "A2A_HUB_HOST", default_value = "127.0.0.1")]
    host: String,

    /// Listen TCP port for Hub
    #[arg(long, env = "A2A_HUB_PORT", default_value_t = 8090)]
    port: u16,

    /// Hub canonical name shown in agent-card.json and dashboard
    #[arg(long, env = "A2A_HUB_NAME", default_value = "bot2bot-Hub")]
    name: String,

    /// Optional human-friendly display name for Hub shown in agent-card.json and dashboard
    #[arg(long, env = "A2A_HUB_DISPLAY_NAME")]
    display_name: Option<String>,

    /// Optional reachable Hub base URL used for worker callbacks (defaults to http://<host>:<port>/)
    #[arg(long, env = "A2A_HUB_ADVERTISE_URL")]
    advertise_url: Option<String>,

    /// Directory to persist Hub worker registry and task pool JSON files
    #[arg(long, env = "A2A_HUB_STATE_DIR", default_value = "~/.bot2bot/hub")]
    state_dir: String,

    /// Enable optional L2 AI router fallback when L1 scope rules cannot uniquely match (default: false, 0 Token)
    #[arg(
        long,
        env = "A2A_AI_ROUTER",
        default_value_t = false,
        num_args = 0..=1,
        default_missing_value = "true",
        action = clap::ArgAction::Set
    )]
    ai_router: bool,

    /// CLI runner used by L2 AI router when --ai-router is enabled (auto | agy | claude | codex | gemini | custom)
    #[arg(long, env = "A2A_ROUTER_RUNNER", default_value = "auto")]
    router_runner: String,

    /// Custom command template for L2 AI router when --router-runner custom
    #[arg(long, env = "A2A_ROUTER_CUSTOM_CMD")]
    router_custom_cmd: Option<String>,

    /// Worker heartbeat TTL in seconds before marking offline
    #[arg(long, env = "A2A_WORKER_TTL_SECS", default_value_t = 90)]
    worker_ttl_secs: u64,

    /// Optional HTTP/HTTPS proxy URL for outbound HTTP requests and L2 router CLI
    #[arg(long, env = "A2A_PROXY")]
    proxy: Option<String>,

    /// Optional read-only dashboard report endpoint
    #[arg(long, env = "A2A_BOARD_URL")]
    board_url: Option<String>,

    /// Optional Bearer token for dashboard reporting
    #[arg(long, env = "A2A_BOARD_TOKEN")]
    board_token: Option<String>,
}

#[derive(ClapArgs, Debug, Clone)]
struct SubmitArgs {
    /// Target Hub base URL (e.g. http://192.168.10.2:8090)
    #[arg(long, env = "A2A_HUB", default_value = "http://127.0.0.1:8090")]
    hub: String,

    /// Explicit target worker name (L1 fast-path direct match)
    #[arg(long)]
    to: Option<String>,

    /// Comma-separated routing tags to boost L1 scope matching
    #[arg(long, default_value = "")]
    tags: String,

    /// Optional worker name to notify automatically after task completion
    #[arg(long = "callback-to")]
    callback_to: Option<String>,

    /// Optional custom task ID (1-64 ASCII letters, digits, '-', '_' or '.')
    #[arg(long)]
    id: Option<String>,

    /// Optional runner override forwarded to target worker
    #[arg(long)]
    runner: Option<String>,

    /// Optional working directory override forwarded to target worker
    #[arg(long)]
    cwd: Option<String>,

    /// Optional HTTP/HTTPS proxy URL
    #[arg(long, env = "A2A_PROXY")]
    proxy: Option<String>,

    /// Emit machine-readable JSON output (AI-Native)
    #[arg(long, default_value_t = false)]
    json: bool,

    /// Task prompt text (pass '-' or omit to read from stdin)
    #[arg(trailing_var_arg = true)]
    prompt: Vec<String>,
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
                "name": cfg.name,
                "displayName": cfg.effective_display_name(),
                "platform": {
                    "os": cfg.os,
                    "arch": cfg.arch
                },
                "scopes": cfg.scopes,
                "hubUrl": cfg.hub_url,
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

            let hub_task_id = meta
                .and_then(|m| m.get("hubTaskId").or_else(|| m.get("hub_task_id")))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            let hub_callback_url = meta
                .and_then(|m| {
                    m.get("hubCallbackUrl")
                        .or_else(|| m.get("hub_callback_url"))
                })
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(|s| s.to_string());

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
                hub_task_id,
                hub_callback_url,
            };

            if let Err(e) = cfg.save_task(&record) {
                return rpc_error(500, rpc_id, -32000, e.to_string());
            }

            if cfg.board_url.is_some() && cfg.board_token.is_some() {
                let board_cfg = Arc::clone(cfg);
                std::thread::spawn(move || board_cfg.report_to_board());
            }
            if cfg.hub_url.is_some() {
                let reg_cfg = Arc::clone(cfg);
                std::thread::spawn(move || {
                    let _ = reg_cfg.register_with_hub();
                });
            }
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

fn run_worker(args: WorkerArgs) -> Result<()> {
    let _ = &args.env_file;
    let extra = split_simple_args(&args.extra_args);
    let scopes = parse_csv_list(&args.scope);
    let heartbeat_secs = args.heartbeat_secs.max(5);

    let cfg = Arc::new(ServerConfig::new(
        args.host,
        args.port,
        args.name,
        args.display_name,
        scopes,
        args.hub,
        args.advertise_url,
        args.runner,
        args.custom_cmd,
        extra,
        args.cwd,
        args.tasks_dir,
        args.proxy,
        args.board_url,
        args.board_token,
    )?);

    let primary_addr = format_bind_addr(&cfg.hosts[0], cfg.port);
    let server = Server::http(&primary_addr)
        .map_err(|e| anyhow::anyhow!("Failed to bind {}: {}", primary_addr, e))?;

    let detected = cfg.available_runner_names();
    if let Some(hub_url) = &cfg.hub_url {
        println!(
            "bot2bot v{} (Rust) worker '{}' listening on http://{} (hosts: {:?}, advertise: {}, runner: {}, detected: {:?}, scopes: {:?}, hub: {})",
            VERSION,
            cfg.effective_display_name(),
            primary_addr,
            cfg.hosts,
            cfg.advertise_url,
            cfg.default_runner,
            detected,
            cfg.scopes,
            hub_url
        );
    } else {
        println!(
            "bot2bot v{} (Rust) listening on http://{} (hosts: {:?}, default runner: {}, detected: {:?})",
            VERSION, primary_addr, cfg.hosts, cfg.default_runner, detected
        );
    }

    // Spawn resilient background listeners for each additional host in `--host`
    for extra_host in cfg.hosts.iter().skip(1).cloned() {
        let extra_cfg = Arc::clone(&cfg);
        let port = cfg.port;
        std::thread::spawn(move || {
            let extra_addr = format_bind_addr(&extra_host, port);
            let mut warned = false;
            loop {
                match Server::http(&extra_addr) {
                    Ok(extra_server) => {
                        warned = false;
                        println!("[bot2bot] Bound additional listener on http://{}", extra_addr);
                        for req in extra_server.incoming_requests() {
                            let req_cfg = Arc::clone(&extra_cfg);
                            std::thread::spawn(move || handle_request(req, req_cfg));
                        }
                        eprintln!(
                            "[bot2bot] Additional listener {} stopped; retrying every 5s...",
                            extra_addr
                        );
                    }
                    Err(e) => {
                        if !warned {
                            eprintln!(
                                "[bot2bot] Additional listener {} not ready ({}); retrying every 5s...",
                                extra_addr, e
                            );
                            warned = true;
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }

    if cfg.hub_url.is_some() {
        let reg_cfg = Arc::clone(&cfg);
        std::thread::spawn(move || loop {
            if let Err(e) = reg_cfg.register_with_hub() {
                eprintln!(
                    "[bot2bot] Hub registration/heartbeat warning ({}): {}",
                    reg_cfg.hub_url.as_deref().unwrap_or(""),
                    e
                );
            }
            std::thread::sleep(Duration::from_secs(heartbeat_secs));
        });
    }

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

fn run_hub(args: HubArgs) -> Result<()> {
    let _ = &args.env_file;
    let hub = Arc::new(HubConfig::new(
        args.host,
        args.port,
        args.name,
        args.display_name,
        args.advertise_url,
        args.state_dir,
        args.ai_router,
        args.router_runner,
        args.router_custom_cmd,
        args.worker_ttl_secs,
        args.proxy,
        args.board_url,
        args.board_token,
    )?);
    run_hub_server(hub)
}

fn run_submit(args: SubmitArgs) -> Result<()> {
    let prompt = if args.prompt.is_empty()
        || (args.prompt.len() == 1 && args.prompt[0].trim() == "-")
    {
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        buf
    } else {
        args.prompt.join(" ")
    };

    run_submit_cli(
        &args.hub,
        args.to,
        &args.tags,
        args.callback_to,
        args.id,
        args.runner,
        args.cwd,
        args.proxy.as_deref(),
        args.json,
        prompt,
    )
}

fn should_preload_env_file(args: &[String]) -> bool {
    if args.iter().skip(1).any(|a| {
        matches!(a.as_str(), "-h" | "--help" | "-V" | "--version")
    }) {
        return false;
    }
    if let Some(first_pos) = args.iter().skip(1).find(|a| !a.starts_with('-'))
        && matches!(first_pos.as_str(), "service" | "submit")
    {
        return false;
    }
    true
}

fn preload_env_file() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();
    if !should_preload_env_file(&raw_args) {
        return Ok(());
    }
    let env_file_raw = extract_env_file_arg(&raw_args).or_else(|| {
        std::env::var("A2A_ENV_FILE")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    });
    let Some(raw_path) = env_file_raw else {
        return Ok(());
    };

    let path = expand_tilde(&raw_path);
    let content = std::fs::read_to_string(&path)
        .with_context(|| format!("Failed to read --env-file {}", path.display()))?;

    let mut set_by_file = HashSet::new();
    for (k, v) in parse_env_file_content(&content) {
        if std::env::var_os(&k).is_none() || set_by_file.contains(&k) {
            // SAFETY: Called once at the very start of main() before any threads are spawned.
            unsafe {
                std::env::set_var(&k, &v);
            }
            set_by_file.insert(k);
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    preload_env_file()?;
    let cli = Cli::parse();
    match cli.command {
        None => run_worker(cli.worker),
        Some(Commands::Worker(w)) => run_worker(w),
        Some(Commands::Hub(h)) => run_hub(h),
        Some(Commands::Submit(s)) => run_submit(s),
        Some(Commands::Service(svc)) => run_service_cli(svc),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn test_server_cfg(suffix: &str) -> (Arc<ServerConfig>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "bot2bot_http_test_{}_{}",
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
                None,
                vec!["ios-eye".into(), "visual-diff".into()],
                None,
                None,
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
    fn test_cli_backward_compatible_standalone_parsing() {
        // Legacy Mode 1 without subcommand
        let cli = Cli::try_parse_from([
            "bot2bot",
            "--host",
            "192.168.10.2",
            "--port",
            "8091",
            "--name",
            "Home-Worker",
            "--runner",
            "claude",
        ])
        .unwrap();
        assert!(cli.command.is_none());
        assert_eq!(cli.worker.host, "192.168.10.2");
        assert_eq!(cli.worker.port, 8091);
        assert_eq!(cli.worker.name, "Home-Worker");
        assert_eq!(cli.worker.runner, "claude");
        assert!(cli.worker.hub.is_none());
    }

    #[test]
    fn test_cli_worker_hub_and_submit_subcommands() {
        // Mode 2: worker attached to hub with scopes
        let cli = Cli::try_parse_from([
            "bot2bot",
            "worker",
            "--host",
            "192.168.10.2",
            "--port",
            "8091",
            "--name",
            "ios-eye",
            "--scope",
            "ios-eye,ios-testing,visual-diff",
            "--hub",
            "http://192.168.10.2:8090",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Worker(w)) => {
                assert_eq!(w.name, "ios-eye");
                assert_eq!(w.port, 8091);
                assert_eq!(
                    parse_csv_list(&w.scope),
                    vec!["ios-eye", "ios-testing", "visual-diff"]
                );
                assert_eq!(w.hub.as_deref(), Some("http://192.168.10.2:8090"));
            }
            other => panic!("expected Worker subcommand, got {:?}", other),
        }

        // Hub subcommand with explicit --ai-router false and --ai-router true
        let cli_false = Cli::try_parse_from([
            "bot2bot",
            "hub",
            "--host",
            "192.168.10.2",
            "--port",
            "8090",
            "--state-dir",
            "/tmp/bot2bot-hub",
            "--ai-router",
            "false",
        ])
        .unwrap();
        match cli_false.command {
            Some(Commands::Hub(h)) => {
                assert_eq!(h.host, "192.168.10.2");
                assert_eq!(h.port, 8090);
                assert!(!h.ai_router);
            }
            other => panic!("expected Hub subcommand, got {:?}", other),
        }

        let cli_true = Cli::try_parse_from([
            "bot2bot",
            "hub",
            "--ai-router",
            "true",
            "--router-runner",
            "auto",
        ])
        .unwrap();
        match cli_true.command {
            Some(Commands::Hub(h)) => {
                assert!(h.ai_router);
                assert_eq!(h.router_runner, "auto");
            }
            other => panic!("expected Hub subcommand, got {:?}", other),
        }

        // Submit subcommand
        let cli_sub = Cli::try_parse_from([
            "bot2bot",
            "submit",
            "--hub",
            "http://192.168.10.2:8090",
            "--to",
            "ios-eye",
            "--callback-to",
            "notes-bot",
            "--json",
            "optimize visual-diff threshold",
        ])
        .unwrap();
        match cli_sub.command {
            Some(Commands::Submit(s)) => {
                assert_eq!(s.hub, "http://192.168.10.2:8090");
                assert_eq!(s.to.as_deref(), Some("ios-eye"));
                assert_eq!(s.callback_to.as_deref(), Some("notes-bot"));
                assert!(s.json);
                assert_eq!(s.prompt, vec!["optimize visual-diff threshold"]);
            }
            other => panic!("expected Submit subcommand, got {:?}", other),
        }

        // Service subcommands (install / uninstall / status)
        let cli_svc_inst = Cli::try_parse_from([
            "bot2bot",
            "service",
            "install",
            "worker",
            "--name",
            "ios-eye",
            "--env-file",
            "~/.config/bot2bot/ios-eye.env",
            "--dry-run",
            "--json",
        ])
        .unwrap();
        match cli_svc_inst.command {
            Some(Commands::Service(svc)) => match svc.action {
                crate::service::ServiceAction::Install(a) => {
                    assert_eq!(a.mode, crate::service::ServiceMode::Worker);
                    assert_eq!(a.name.as_deref(), Some("ios-eye"));
                    assert_eq!(a.env_file.as_deref(), Some("~/.config/bot2bot/ios-eye.env"));
                    assert!(a.dry_run);
                    assert!(a.json);
                }
                other => panic!("expected Service Install, got {:?}", other),
            },
            other => panic!("expected Service subcommand, got {:?}", other),
        }

        let cli_svc_status = Cli::try_parse_from([
            "bot2bot",
            "service",
            "status",
            "--name",
            "hub",
            "--json",
        ])
        .unwrap();
        match cli_svc_status.command {
            Some(Commands::Service(svc)) => match svc.action {
                crate::service::ServiceAction::Status(a) => {
                    assert_eq!(a.name.as_deref(), Some("hub"));
                    assert!(a.json);
                }
                other => panic!("expected Service Status, got {:?}", other),
            },
            other => panic!("expected Service subcommand, got {:?}", other),
        }

        // Multi-host + display-name + env-file flags
        let cli_multi = Cli::try_parse_from([
            "bot2bot",
            "hub",
            "--host",
            "127.0.0.1,10.0.0.2",
            "--display-name",
            "HomeLab Hub",
            "--env-file",
            "/tmp/hub.env",
        ])
        .unwrap();
        match cli_multi.command {
            Some(Commands::Hub(h)) => {
                assert_eq!(h.host, "127.0.0.1,10.0.0.2");
                assert_eq!(h.display_name.as_deref(), Some("HomeLab Hub"));
                assert_eq!(h.env_file.as_deref(), Some("/tmp/hub.env"));
            }
            other => panic!("expected Hub subcommand, got {:?}", other),
        }
    }

    #[test]
    fn test_get_routes_and_query_strings() {
        let (cfg, dir) = test_server_cfg("get_routes");

        let (st, card) = handle_get("/.well-known/agent-card.json?v=1", &cfg);
        assert_eq!(st, 200);
        assert_eq!(card["name"], "Test-Worker");
        assert_eq!(card["version"], VERSION);
        assert_eq!(card["scopes"], json!(["ios-eye", "visual-diff"]));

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
        let (st, _) = handle_post(
            "/wrong",
            r#"{"jsonrpc":"2.0","id":"1","method":"tasks/list"}"#,
            &cfg,
        );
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
