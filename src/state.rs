use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::runner::{build_command, discover_available_runners, expand_tilde, runner_label};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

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
}

pub struct ServerConfig {
    pub host: String,
    pub port: u16,
    pub name: String,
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

        let tasks_path = expand_tilde(&tasks_dir);
        fs::create_dir_all(&tasks_path)?;

        Ok(Self {
            host,
            port,
            name,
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
            "description": format!(
                "Universal Rust CLI-to-A2A worker (default runner: {}; detected: {}).",
                self.default_runner,
                if detected.is_empty() { "none".to_string() } else { detected.join(", ") }
            ),
            "url": format!("http://{}:{}/", self.host, self.port),
            "version": VERSION,
            "protocolVersion": "2026-12",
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

    pub fn task_path(&self, task_id: &str) -> PathBuf {
        let safe: String = task_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(64)
            .collect();
        let name = if safe.is_empty() { "task" } else { &safe };
        self.tasks_dir.join(format!("{}.json", name))
    }

    pub fn save_task(&self, task: &TaskRecord) -> Result<()> {
        let path = self.task_path(&task.id);
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, serde_json::to_string_pretty(task)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub fn load_task(&self, task_id: &str) -> Option<TaskRecord> {
        let raw = fs::read_to_string(self.task_path(task_id)).ok()?;
        serde_json::from_str(&raw).ok()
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

    pub fn report_to_board(&self) {
        let (Some(url), Some(token)) = (&self.board_url, &self.board_token) else {
            return;
        };

        let Ok(entries) = fs::read_dir(&self.tasks_dir) else {
            return;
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

        let mut tasks = Vec::new();
        let mut working_now: Option<String> = None;

        for (_, p) in files.into_iter().take(20) {
            let Ok(raw) = fs::read_to_string(&p) else { continue };
            let Ok(t) = serde_json::from_str::<TaskRecord>(&raw) else { continue };
            let title: String = t.prompt.lines().next().unwrap_or("").chars().take(100).collect();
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
            format!("cli2a2a ({})", self.default_runner)
        } else {
            format!("cli2a2a ({})", detected.join(", "))
        };

        let payload = json!({
            "agent": {
                "id": self.name.to_ascii_lowercase().replace(' ', "-"),
                "name": self.name,
                "role": role,
                "status": if working_now.is_some() { "working" } else { "online" },
                "summary": working_now.unwrap_or_else(|| "Idle · waiting for A2A tasks".into())
            },
            "tasks": tasks
        });

        let mut builder = ureq::AgentBuilder::new().timeout(Duration::from_secs(12));
        if let Some(proxy_str) = &self.proxy {
            if let Ok(proxy) = ureq::Proxy::new(proxy_str) {
                builder = builder.proxy(proxy);
            }
        }
        let agent = builder.build();
        let _ = agent
            .post(url)
            .set("Authorization", &format!("Bearer {}", token))
            .set("User-Agent", &format!("cli2a2a/{}", VERSION))
            .send_json(payload);
    }

    pub fn spawn_task(self: &Arc<Self>, task_id: String, prompt: String, runner: String, cwd: String) {
        let cfg = Arc::clone(self);
        std::thread::spawn(move || {
            let Some(mut task) = cfg.load_task(&task_id) else {
                return;
            };

            let work_dir = {
                let p = expand_tilde(&cwd);
                if p.is_dir() {
                    p
                } else {
                    cfg.default_cwd.clone()
                }
            };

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
        });
    }
}
