use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::runner::{
    build_command, discover_available_runners, expand_tilde, runner_label, validate_runner,
};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

static TASK_SEQ: AtomicU64 = AtomicU64::new(0);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Generate a collision-resistant task ID using epoch millis + atomic counter.
pub fn generate_task_id() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = TASK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("task-{}-{}", ts, seq)
}

/// Parse a comma-separated list into trimmed, non-empty, case-insensitively deduplicated items.
pub fn parse_csv_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(trimmed))
        {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// Parse a comma-separated host list into trimmed, deduplicated hosts, falling back to `["127.0.0.1"]`.
pub fn parse_hosts(raw: &str) -> Vec<String> {
    let hosts = parse_csv_list(raw);
    if hosts.is_empty() {
        vec!["127.0.0.1".to_string()]
    } else {
        hosts
    }
}

fn is_loopback_or_wildcard(host: &str) -> bool {
    let h = host.trim();
    h.eq_ignore_ascii_case("127.0.0.1")
        || h.eq_ignore_ascii_case("::1")
        || h.eq_ignore_ascii_case("[::1]")
        || h.eq_ignore_ascii_case("localhost")
        || h == "0.0.0.0"
        || h == "::"
        || h == "[::]"
}

/// Format a host and port into a socket bind address, wrapping bare IPv6 literals in brackets.
pub fn format_bind_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{}]:{}", host, port)
    } else {
        format!("{}:{}", host, port)
    }
}

/// Choose the default advertise URL from parsed hosts: prefer the first non-loopback/non-wildcard host,
/// otherwise fall back to `hosts[0]` (or `127.0.0.1` if empty).
pub fn default_advertise_url(hosts: &[String], port: u16) -> String {
    let chosen = hosts
        .iter()
        .find(|h| !is_loopback_or_wildcard(h))
        .or_else(|| hosts.first())
        .map(|s| s.as_str())
        .unwrap_or("127.0.0.1");
    format!("http://{}/", format_bind_addr(chosen, port))
}

/// Parse KEY=VALUE lines from an env file (ignores blank lines and `#` comments,
/// strips optional `export ` prefix, strips matching single or double quotes).
pub fn parse_env_file_content(content: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = if let Some(rest) = line.strip_prefix("export")
            && rest.starts_with(char::is_whitespace)
        {
            rest.trim_start()
        } else {
            line
        };
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            continue;
        }
        let val_trimmed = raw_val.trim();
        let value = if val_trimmed.len() >= 2
            && ((val_trimmed.starts_with('"') && val_trimmed.ends_with('"'))
                || (val_trimmed.starts_with('\'') && val_trimmed.ends_with('\'')))
        {
            &val_trimmed[1..val_trimmed.len() - 1]
        } else {
            val_trimmed
        };
        pairs.push((key.to_string(), value.to_string()));
    }
    pairs
}

/// Extract `--env-file <path>` or `--env-file=<path>` from raw argv slice (ignoring `service` / `submit` / help flags).
pub fn extract_env_file_arg(args: &[String]) -> Option<String> {
    // Skip preloading for help/version or subcommands that don't consume runtime worker/hub env files.
    if args.iter().skip(1).any(|a| {
        matches!(a.as_str(), "-h" | "--help" | "-V" | "--version")
    }) {
        return None;
    }
    if let Some(first_pos) = args.iter().skip(1).find(|a| !a.starts_with('-'))
        && matches!(first_pos.as_str(), "service" | "submit")
    {
        return None;
    }

    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--env-file" {
            if let Some(val) = iter.next() {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        } else if let Some(val) = arg.strip_prefix("--env-file=") {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Build a `ureq::Agent` with optional HTTP/HTTPS proxy and timeout.
pub fn build_http_agent(proxy: Option<&str>, timeout_secs: u64) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new().timeout(Duration::from_secs(timeout_secs));
    if let Some(proxy_str) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(p) = ureq::Proxy::new(proxy_str) {
            builder = builder.proxy(p);
        }
    }
    builder.build()
}

/// Cross-platform atomic file write (temp file in same directory + rename).
pub fn atomic_write_file(dir: &Path, target: &Path, label: &str, data: &str) -> Result<()> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_label: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let tmp = dir.join(format!(".{}.{}.{}.tmp", safe_label, std::process::id(), seq));
    if let Err(e) = fs::write(&tmp, data) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    #[cfg(windows)]
    {
        if target.exists() {
            let _ = fs::remove_file(target);
        }
    }
    if let Err(e) = fs::rename(&tmp, target) {
        let _ = fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Strictly validate task IDs so filename mapping is 1-to-1 and immune to path traversal or collision.
pub fn is_valid_task_id(task_id: &str) -> bool {
    if task_id.is_empty() || task_id.len() > 64 {
        return false;
    }
    if task_id.starts_with('.') || task_id.contains("..") {
        return false;
    }
    task_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskPart {
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskMessage {
    pub role: String,
    pub parts: Vec<TaskPart>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskStatus {
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<TaskMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: String,
    pub runner: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    pub cwd: String,
    pub prompt: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "hubTaskId")]
    pub hub_task_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "hubCallbackUrl"
    )]
    pub hub_callback_url: Option<String>,
}

pub struct ServerConfig {
    pub host: String,
    pub hosts: Vec<String>,
    pub port: u16,
    pub name: String,
    pub display_name: Option<String>,
    pub os: String,
    pub arch: String,
    pub scopes: Vec<String>,
    pub hub_url: Option<String>,
    pub advertise_url: String,
    pub default_runner: String,
    pub available_runners: BTreeMap<String, String>,
    pub custom_cmd: Option<String>,
    pub extra_args: Vec<String>,
    pub default_cwd: PathBuf,
    pub tasks_dir: PathBuf,
    pub proxy: Option<String>,
    pub board_url: Option<String>,
    pub board_token: Option<String>,
}

impl ServerConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: String,
        port: u16,
        name: String,
        display_name: Option<String>,
        scopes: Vec<String>,
        hub_url: Option<String>,
        advertise_url: Option<String>,
        runner_arg: String,
        custom_cmd: Option<String>,
        extra_args: Vec<String>,
        cwd: String,
        tasks_dir: String,
        proxy: Option<String>,
        board_url: Option<String>,
        board_token: Option<String>,
    ) -> Result<Self> {
        let available_runners = discover_available_runners();
        let default_runner = if runner_arg == "auto" {
            if custom_cmd.as_deref().is_some_and(|s| !s.trim().is_empty()) {
                "custom".to_string()
            } else if let Some(first) = available_runners.keys().next() {
                first.clone()
            } else {
                "agy".to_string()
            }
        } else {
            runner_arg
        };

        validate_runner(&default_runner, custom_cmd.as_deref())?;

        let tasks_path = expand_tilde(&tasks_dir);
        fs::create_dir_all(&tasks_path)?;

        let hosts = parse_hosts(&host);
        let primary_host = hosts[0].clone();

        let normalized_display_name = display_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let normalized_hub = hub_url
            .map(|u| u.trim().trim_end_matches('/').to_string())
            .filter(|u| !u.is_empty());

        let resolved_advertise = advertise_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .map(|u| if u.ends_with('/') { u } else { format!("{}/", u) })
            .unwrap_or_else(|| default_advertise_url(&hosts, port));

        Ok(Self {
            host: primary_host,
            hosts,
            port,
            name,
            display_name: normalized_display_name,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            scopes,
            hub_url: normalized_hub,
            advertise_url: resolved_advertise,
            default_runner,
            available_runners,
            custom_cmd,
            extra_args,
            default_cwd: expand_tilde(&cwd),
            tasks_dir: tasks_path,
            proxy,
            board_url,
            board_token,
        })
    }

    pub fn effective_display_name(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.name)
    }

    pub fn agent_card(&self) -> Value {
        let mut skills = Vec::new();
        for r in self.available_runners.keys() {
            skills.push(json!({
                "id": format!("cli-{}", r),
                "name": runner_label(r),
                "description": format!("Execute autonomous tasks via `{}` CLI on {}.", r, self.name)
            }));
        }
        if self.custom_cmd.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            skills.push(json!({
                "id": "cli-custom",
                "name": "Custom CLI Runner",
                "description": format!("Execute autonomous tasks via custom CLI template on {}.", self.name)
            }));
        }
        if skills.is_empty() {
            skills.push(json!({
                "id": format!("cli-{}", self.default_runner),
                "name": runner_label(&self.default_runner),
                "description": format!("Configured default runner `{}`.", self.default_runner)
            }));
        }

        let detected: Vec<&str> = self.available_runners.keys().map(|s| s.as_str()).collect();
        json!({
            "name": self.name,
            "displayName": self.effective_display_name(),
            "platform": {
                "os": self.os,
                "arch": self.arch
            },
            "description": format!(
                "Universal Rust bot2bot A2A worker (default runner: {}; detected: {}).",
                self.default_runner,
                if detected.is_empty() { "none".to_string() } else { detected.join(", ") }
            ),
            "url": self.advertise_url,
            "version": VERSION,
            "protocolVersion": "2026-12",
            "scopes": self.scopes,
            "capabilities": {
                "streaming": false,
                "pushNotifications": false,
                "stateTransitionHistory": true
            },
            "defaultInputModes": ["text/plain"],
            "defaultOutputModes": ["text/plain"],
            "skills": skills
        })
    }

    pub fn available_runner_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.available_runners.keys().cloned().collect();
        if self.custom_cmd.as_deref().is_some_and(|s| !s.trim().is_empty())
            && !names.iter().any(|r| r == "custom")
        {
            names.push("custom".to_string());
        }
        names
    }

    pub fn resolve_work_dir(&self, requested_cwd: Option<&str>) -> PathBuf {
        if let Some(raw) = requested_cwd.map(str::trim).filter(|s| !s.is_empty()) {
            let p = expand_tilde(raw);
            if p.is_dir() {
                return p;
            }
        }
        if self.default_cwd.is_dir() {
            return self.default_cwd.clone();
        }
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }

    pub fn task_path(&self, task_id: &str) -> Option<PathBuf> {
        if !is_valid_task_id(task_id) {
            return None;
        }
        Some(self.tasks_dir.join(format!("{}.json", task_id)))
    }

    pub fn save_task(&self, task: &TaskRecord) -> Result<()> {
        let path = self
            .task_path(&task.id)
            .ok_or_else(|| anyhow::anyhow!("Invalid task id: {}", task.id))?;
        let data = serde_json::to_string_pretty(task)?;
        atomic_write_file(&self.tasks_dir, &path, &task.id, &data)
    }

    pub fn load_task(&self, task_id: &str) -> Option<TaskRecord> {
        let path = self.task_path(task_id)?;
        let raw = fs::read_to_string(path).ok()?;
        let record: TaskRecord = serde_json::from_str(&raw).ok()?;
        if record.id == task_id {
            Some(record)
        } else {
            None
        }
    }

    pub fn list_tasks(&self, limit: usize) -> Vec<Value> {
        let Ok(entries) = fs::read_dir(&self.tasks_dir) else {
            return Vec::new();
        };
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    let mtime = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    Some((mtime, p))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));

        let mut out = Vec::new();
        for (_, p) in files.into_iter().take(limit) {
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(t) = serde_json::from_str::<TaskRecord>(&raw) {
                    let preview: String = t.prompt.chars().take(100).collect();
                    out.push(json!({
                        "id": t.id,
                        "runner": t.runner,
                        "state": t.status.state,
                        "createdAt": t.created_at,
                        "updatedAt": t.updated_at,
                        "promptPreview": preview
                    }));
                }
            }
        }
        out
    }

    pub fn active_working_task_summary(&self) -> Option<String> {
        let Ok(entries) = fs::read_dir(&self.tasks_dir) else {
            return None;
        };
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    let mtime = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    Some((mtime, p))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));

        for (_, p) in files {
            if let Ok(raw) = fs::read_to_string(&p)
                && let Ok(t) = serde_json::from_str::<TaskRecord>(&raw)
                && t.status.state == "working"
            {
                let title: String = t
                    .prompt
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(100)
                    .collect();
                return Some(if title.is_empty() {
                    t.id
                } else {
                    format!("{}: {}", t.id, title)
                });
            }
        }
        None
    }

    pub fn register_with_hub(&self) -> Result<()> {
        let Some(hub_url) = &self.hub_url else {
            return Ok(());
        };
        let endpoint = format!("{}/hub/register", hub_url);
        let current_task = self.active_working_task_summary();
        let status = if current_task.is_some() {
            "working"
        } else {
            "online"
        };
        let payload = json!({
            "name": self.name,
            "displayName": self.display_name,
            "url": self.advertise_url,
            "scopes": self.scopes,
            "os": self.os,
            "arch": self.arch,
            "defaultRunner": self.default_runner,
            "availableRunners": self.available_runner_names(),
            "status": status,
            "currentTask": current_task,
            "agentCard": self.agent_card()
        });
        let agent = build_http_agent(self.proxy.as_deref(), 10);
        agent
            .post(&endpoint)
            .set("User-Agent", &format!("bot2bot/{}", VERSION))
            .send_json(payload)?;
        Ok(())
    }

    pub fn notify_hub_callback(&self, task: &TaskRecord) {
        let callback_url = match (&task.hub_callback_url, &self.hub_url, &task.hub_task_id) {
            (Some(url), _, _) if !url.trim().is_empty() => url.clone(),
            (_, Some(hub), Some(_)) => format!("{}/hub/callback", hub),
            _ => return,
        };

        let hub_task_id = task
            .hub_task_id
            .clone()
            .unwrap_or_else(|| task.id.clone());

        let output_text = task
            .status
            .message
            .as_ref()
            .and_then(|m| m.parts.first())
            .map(|p| p.text.clone())
            .unwrap_or_default();

        let summary: String = output_text.trim().chars().take(300).collect();

        let payload = json!({
            "taskId": hub_task_id,
            "workerName": self.name,
            "workerTaskId": task.id,
            "state": task.status.state,
            "summary": summary,
            "output": output_text,
            "updatedAt": task.updated_at
        });

        let agent = build_http_agent(self.proxy.as_deref(), 12);
        let _ = agent
            .post(&callback_url)
            .set("User-Agent", &format!("bot2bot/{}", VERSION))
            .send_json(payload);
    }

    pub fn build_board_payload(&self) -> Value {
        let mut files: Vec<(SystemTime, PathBuf)> = fs::read_dir(&self.tasks_dir)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("json") {
                    let mtime = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    Some((mtime, p))
                } else {
                    None
                }
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0));

        let mut tasks = Vec::new();
        let mut working_now: Option<String> = None;

        for (_, p) in files.into_iter().take(20) {
            let Ok(raw) = fs::read_to_string(&p) else {
                continue;
            };
            let Ok(t) = serde_json::from_str::<TaskRecord>(&raw) else {
                continue;
            };
            let title: String = t
                .prompt
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(100)
                .collect();
            let detail: String = t
                .status
                .message
                .as_ref()
                .and_then(|m| m.parts.first())
                .map(|part| part.text.trim().chars().take(240).collect())
                .unwrap_or_default();

            if t.status.state == "working" && working_now.is_none() {
                working_now = Some(format!("{}: {}", t.id, title));
            }

            tasks.push(json!({
                "id": t.id,
                "agent": self.name,
                "runner": t.runner,
                "state": t.status.state,
                "title": title,
                "detail": detail,
                "createdAt": t.created_at,
                "updatedAt": t.updated_at
            }));
        }

        let detected: Vec<&str> = self.available_runners.keys().map(|s| s.as_str()).collect();
        let role = if detected.is_empty() {
            format!("bot2bot ({})", self.default_runner)
        } else {
            format!("bot2bot ({})", detected.join(", "))
        };

        json!({
            "agent": {
                "id": self.name.to_ascii_lowercase().replace(' ', "-"),
                "name": self.effective_display_name(),
                "role": role,
                "scopes": self.scopes,
                "platform": {
                    "os": self.os,
                    "arch": self.arch
                },
                "status": if working_now.is_some() { "working" } else { "online" },
                "summary": working_now.unwrap_or_else(|| "Idle · waiting for A2A tasks".into())
            },
            "tasks": tasks
        })
    }

    pub fn report_to_board(&self) {
        let (Some(url), Some(token)) = (&self.board_url, &self.board_token) else {
            return;
        };

        let payload = self.build_board_payload();

        let agent = build_http_agent(self.proxy.as_deref(), 12);
        let _ = agent
            .post(url)
            .set("Authorization", &format!("Bearer {}", token))
            .set("User-Agent", &format!("bot2bot/{}", VERSION))
            .send_json(payload);
    }

    pub fn spawn_task(self: &Arc<Self>, task_id: String, prompt: String, runner: String, cwd: String) {
        let cfg = Arc::clone(self);
        std::thread::spawn(move || {
            let Some(mut task) = cfg.load_task(&task_id) else {
                return;
            };

            let work_dir = cfg.resolve_work_dir(Some(&cwd));

            let result = (|| -> Result<(bool, String)> {
                let (bin, args) = build_command(
                    &runner,
                    &prompt,
                    &cfg.available_runners,
                    cfg.custom_cmd.as_deref(),
                    &cfg.extra_args,
                )?;

                let mut cmd = Command::new(&bin);
                cmd.args(&args)
                    .current_dir(&work_dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .env_remove("DBUS_SESSION_BUS_ADDRESS")
                    .env_remove("GNOME_KEYRING_CONTROL");

                if runner == "agy" && std::env::var_os("SSH_CONNECTION").is_none() {
                    cmd.env(
                        "SSH_CONNECTION",
                        format!("127.0.0.1 0 {} {}", cfg.host, cfg.port),
                    );
                }
                if let Some(proxy) = &cfg.proxy {
                    cmd.env("http_proxy", proxy)
                        .env("https_proxy", proxy)
                        .env("HTTP_PROXY", proxy)
                        .env("HTTPS_PROXY", proxy);
                }

                let out = cmd.output()?;
                if out.status.success() {
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    Ok((true, stdout))
                } else {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let msg = if !stderr.is_empty() {
                        stderr
                    } else if !stdout.is_empty() {
                        stdout
                    } else {
                        format!("exit status: {}", out.status)
                    };
                    let tail: String = msg
                        .chars()
                        .rev()
                        .take(4000)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    Ok((false, tail))
                }
            })();

            task.updated_at = Local::now().format("%Y-%m-%dT%H:%M:%S%z").to_string();
            match result {
                Ok((true, text)) => {
                    task.status = TaskStatus {
                        state: "completed".into(),
                        message: Some(TaskMessage {
                            role: "agent".into(),
                            parts: vec![TaskPart {
                                kind: "text".into(),
                                text,
                            }],
                        }),
                    };
                }
                Ok((false, err)) => {
                    task.status = TaskStatus {
                        state: "failed".into(),
                        message: Some(TaskMessage {
                            role: "agent".into(),
                            parts: vec![TaskPart {
                                kind: "text".into(),
                                text: err,
                            }],
                        }),
                    };
                }
                Err(e) => {
                    task.status = TaskStatus {
                        state: "failed".into(),
                        message: Some(TaskMessage {
                            role: "agent".into(),
                            parts: vec![TaskPart {
                                kind: "text".into(),
                                text: e.to_string(),
                            }],
                        }),
                    };
                }
            }

            let _ = cfg.save_task(&task);
            cfg.report_to_board();
            cfg.notify_hub_callback(&task);
            if cfg.hub_url.is_some() {
                let _ = cfg.register_with_hub();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn make_test_cfg(suffix: &str, custom_cmd: Option<&str>) -> (ServerConfig, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "bot2bot_state_test_{}_{}",
            std::process::id(),
            suffix
        ));
        let _ = fs::remove_dir_all(&dir);
        let tasks_dir = dir.join("tasks");
        let cfg = ServerConfig::new(
            "127.0.0.1".into(),
            18090,
            "UnitTest-Worker".into(),
            Some("Friendly Test Worker".into()),
            vec!["ios-eye".into(), "visual-diff".into()],
            None,
            None,
            if custom_cmd.is_some() {
                "custom".into()
            } else {
                "auto".into()
            },
            custom_cmd.map(|s| s.to_string()),
            vec![],
            dir.to_string_lossy().into_owned(),
            tasks_dir.to_string_lossy().into_owned(),
            None,
            None,
            None,
        )
        .unwrap();
        (cfg, dir)
    }

    #[test]
    fn test_is_valid_task_id() {
        assert!(is_valid_task_id("demo-01"));
        assert!(is_valid_task_id("task_123.v1"));
        assert!(is_valid_task_id("A"));
        assert!(is_valid_task_id(&"a".repeat(64)));

        assert!(!is_valid_task_id(""));
        assert!(!is_valid_task_id(&"a".repeat(65)));
        assert!(!is_valid_task_id("!!!"));
        assert!(!is_valid_task_id("???"));
        assert!(!is_valid_task_id("../evil"));
        assert!(!is_valid_task_id("foo/bar"));
        assert!(!is_valid_task_id("foo..bar"));
        assert!(!is_valid_task_id(".hidden"));
        assert!(!is_valid_task_id("with space"));
    }

    #[test]
    fn test_generate_task_id_unique() {
        let mut seen = HashSet::new();
        for _ in 0..200 {
            let id = generate_task_id();
            assert!(is_valid_task_id(&id));
            assert!(seen.insert(id), "duplicate generated task id");
        }
    }

    #[test]
    fn test_save_load_and_reject_invalid_ids() {
        let (cfg, dir) = make_test_cfg("save_load", Some("echo {prompt}"));
        let rec = TaskRecord {
            id: "qa-01".into(),
            runner: "custom".into(),
            created_at: "2026-12-17T12:00:00+0800".into(),
            updated_at: "2026-12-17T12:00:00+0800".into(),
            cwd: dir.to_string_lossy().into_owned(),
            prompt: "hello".into(),
            status: TaskStatus {
                state: "working".into(),
                message: None,
            },
            hub_task_id: None,
            hub_callback_url: None,
        };
        cfg.save_task(&rec).unwrap();

        let loaded = cfg.load_task("qa-01").expect("should load saved task");
        assert_eq!(loaded.id, "qa-01");
        assert_eq!(loaded.prompt, "hello");

        assert!(cfg.load_task("").is_none());
        assert!(cfg.load_task("!!!").is_none());
        assert!(cfg.load_task("../qa-01").is_none());

        let mut bad = rec.clone();
        bad.id = "!!!".into();
        assert!(cfg.save_task(&bad).is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_available_runner_names_includes_custom() {
        let (cfg, dir) = make_test_cfg("custom_runners", Some("echo {prompt}"));
        assert!(cfg.available_runner_names().contains(&"custom".to_string()));
        let card = cfg.agent_card();
        let skills = card["skills"].as_array().unwrap();
        assert!(skills.iter().any(|s| s["id"] == "cli-custom"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_resolve_work_dir_fallback() {
        let (cfg, dir) = make_test_cfg("cwd_fallback", Some("echo {prompt}"));
        let resolved = cfg.resolve_work_dir(Some("/definitely/does/not/exist/bot2bot"));
        assert_eq!(resolved, dir);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_parse_csv_list_dedup_and_trim() {
        assert_eq!(
            parse_csv_list(" ios-eye, visual-diff , IOS-EYE , , ios-testing "),
            vec!["ios-eye", "visual-diff", "ios-testing"]
        );
        assert!(parse_csv_list(" , , ").is_empty());
    }

    #[test]
    fn test_v020_task_record_backward_compat_deserialization() {
        let legacy_json = r#"{
            "id": "legacy-01",
            "runner": "claude",
            "createdAt": "2026-12-17T10:00:00+0800",
            "updatedAt": "2026-12-17T10:01:00+0800",
            "cwd": "/tmp",
            "prompt": "legacy prompt",
            "status": { "state": "completed" }
        }"#;
        let rec: TaskRecord = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(rec.id, "legacy-01");
        assert!(rec.hub_task_id.is_none());
        assert!(rec.hub_callback_url.is_none());
    }

    #[test]
    fn test_parse_hosts_and_default_advertise_url() {
        assert_eq!(parse_hosts(""), vec!["127.0.0.1"]);
        assert_eq!(parse_hosts(" , , "), vec!["127.0.0.1"]);
        assert_eq!(
            parse_hosts(" 127.0.0.1, 10.0.0.2 , 127.0.0.1 , 192.168.1.5 "),
            vec!["127.0.0.1", "10.0.0.2", "192.168.1.5"]
        );

        assert_eq!(
            default_advertise_url(&["127.0.0.1".into(), "10.0.0.2".into()], 8090),
            "http://10.0.0.2:8090/"
        );
        assert_eq!(
            default_advertise_url(&["0.0.0.0".into(), "localhost".into(), "192.168.1.10".into()], 8091),
            "http://192.168.1.10:8091/"
        );
        assert_eq!(
            default_advertise_url(&["127.0.0.1".into(), "::1".into()], 8090),
            "http://127.0.0.1:8090/"
        );
        assert_eq!(
            default_advertise_url(&["::1".into()], 8090),
            "http://[::1]:8090/"
        );
    }

    #[test]
    fn test_parse_env_file_content() {
        let raw = r#"
# Comment line
   # Indented comment

A2A_HOST=127.0.0.1,10.0.0.2
export A2A_PORT=8091
export   A2A_DISPLAY_NAME="MacBook Pro iOS"
A2A_SCOPE='ios-eye,visual-diff'
A2A_BOARD_URL=https://board.example.com/api/report
A2A_EMPTY=""
INVALID LINE WITHOUT EQUALS
BAD KEY=ignored
"#;
        let parsed = parse_env_file_content(raw);
        assert_eq!(
            parsed,
            vec![
                ("A2A_HOST".into(), "127.0.0.1,10.0.0.2".into()),
                ("A2A_PORT".into(), "8091".into()),
                ("A2A_DISPLAY_NAME".into(), "MacBook Pro iOS".into()),
                ("A2A_SCOPE".into(), "ios-eye,visual-diff".into()),
                (
                    "A2A_BOARD_URL".into(),
                    "https://board.example.com/api/report".into()
                ),
                ("A2A_EMPTY".into(), "".into()),
            ]
        );
    }

    #[test]
    fn test_extract_env_file_arg() {
        let args1: Vec<String> = ["bot2bot", "worker", "--env-file", "~/.config/bot2bot/w.env"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            extract_env_file_arg(&args1).as_deref(),
            Some("~/.config/bot2bot/w.env")
        );

        let args2: Vec<String> = ["bot2bot", "hub", "--env-file=/etc/bot2bot/hub.env"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(
            extract_env_file_arg(&args2).as_deref(),
            Some("/etc/bot2bot/hub.env")
        );

        // Should skip preloading for `service` subcommand
        let args3: Vec<String> = [
            "bot2bot",
            "service",
            "install",
            "worker",
            "--env-file",
            "~/.config/bot2bot/worker.env",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(extract_env_file_arg(&args3), None);
    }

    #[test]
    fn test_agent_card_and_standalone_board_payload_rich_metadata() {
        let (cfg, dir) = make_test_cfg("rich_meta", Some("echo {prompt}"));
        let card = cfg.agent_card();
        assert_eq!(card["name"], "UnitTest-Worker");
        assert_eq!(card["displayName"], "Friendly Test Worker");
        assert_eq!(card["platform"]["os"], std::env::consts::OS);
        assert_eq!(card["platform"]["arch"], std::env::consts::ARCH);

        let board = cfg.build_board_payload();
        assert_eq!(board["agent"]["name"], "Friendly Test Worker");
        assert_eq!(board["agent"]["scopes"], json!(["ios-eye", "visual-diff"]));
        assert_eq!(board["agent"]["platform"]["os"], std::env::consts::OS);
        assert_eq!(board["agent"]["platform"]["arch"], std::env::consts::ARCH);
        assert_eq!(board["agent"]["status"], "online");

        // Save a working task and confirm active_working_task_summary picks it up
        let rec = TaskRecord {
            id: "work-01".into(),
            runner: "custom".into(),
            created_at: "2026-12-17T12:00:00+0800".into(),
            updated_at: "2026-12-17T12:00:00+0800".into(),
            cwd: dir.to_string_lossy().into_owned(),
            prompt: "Run visual diff check\nsecond line".into(),
            status: TaskStatus {
                state: "working".into(),
                message: None,
            },
            hub_task_id: None,
            hub_callback_url: None,
        };
        cfg.save_task(&rec).unwrap();
        assert_eq!(
            cfg.active_working_task_summary().as_deref(),
            Some("work-01: Run visual diff check")
        );
        let board_working = cfg.build_board_payload();
        assert_eq!(board_working["agent"]["status"], "working");
        assert_eq!(
            board_working["agent"]["summary"],
            "work-01: Run visual diff check"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
