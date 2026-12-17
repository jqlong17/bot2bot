use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use chrono::Local;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tiny_http::{Header, Method, Request, Response, Server};

use crate::runner::{build_command, discover_available_runners, expand_tilde, validate_runner};
use crate::state::{
    VERSION, atomic_write_file, build_http_agent, default_advertise_url, format_bind_addr,
    generate_task_id, is_valid_task_id, parse_csv_list, parse_hosts,
};

const MAX_BODY_BYTES: usize = 10 * 1024 * 1024; // 10 MiB
const DEFAULT_TASK_LIMIT: usize = 20;
const MAX_TASK_LIMIT: usize = 100;

fn now_iso() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%z").to_string()
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubTaskState {
    Open,
    Routed,
    Working,
    Completed,
    Failed,
}

impl HubTaskState {
    pub fn as_str(&self) -> &'static str {
        match self {
            HubTaskState::Open => "open",
            HubTaskState::Routed => "routed",
            HubTaskState::Working => "working",
            HubTaskState::Completed => "completed",
            HubTaskState::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerEntry {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "displayName")]
    pub display_name: Option<String>,
    pub url: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, rename = "defaultRunner")]
    pub default_runner: Option<String>,
    #[serde(default, rename = "availableRunners")]
    pub available_runners: Vec<String>,
    #[serde(rename = "lastSeenEpoch")]
    pub last_seen_epoch: u64,
    #[serde(rename = "lastSeen")]
    pub last_seen: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "currentTask")]
    pub current_task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "agentCard")]
    pub agent_card: Option<Value>,
}

impl WorkerEntry {
    pub fn effective_status(&self, now_secs: u64, ttl_secs: u64) -> String {
        if ttl_secs > 0 && now_secs.saturating_sub(self.last_seen_epoch) > ttl_secs {
            "offline".to_string()
        } else if self.status.is_empty() {
            "online".to_string()
        } else {
            self.status.clone()
        }
    }

    pub fn is_online(&self, now_secs: u64, ttl_secs: u64) -> bool {
        self.effective_status(now_secs, ttl_secs) != "offline"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubTaskRecord {
    pub id: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "callbackTo")]
    pub callback_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "routedWorker"
    )]
    pub routed_worker: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "routingReason"
    )]
    pub routing_reason: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "routingLevel"
    )]
    pub routing_level: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "workerTaskId"
    )]
    pub worker_task_id: Option<String>,
    pub state: HubTaskState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "callbackDispatched"
    )]
    pub callback_dispatched: Option<bool>,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegisterRequest {
    pub name: String,
    #[serde(default, rename = "displayName", alias = "display_name")]
    pub display_name: Option<String>,
    pub url: String,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub os: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default, rename = "defaultRunner", alias = "default_runner")]
    pub default_runner: Option<String>,
    #[serde(default, rename = "availableRunners", alias = "available_runners")]
    pub available_runners: Vec<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default, rename = "currentTask", alias = "current_task")]
    pub current_task: Option<String>,
    #[serde(default, rename = "agentCard", alias = "agent_card")]
    pub agent_card: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub prompt: String,
    #[serde(default, alias = "to")]
    pub target: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, rename = "callbackTo", alias = "callback_to")]
    pub callback_to: Option<String>,
    #[serde(default)]
    pub runner: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CallbackRequest {
    #[serde(rename = "taskId", alias = "task_id")]
    pub task_id: String,
    #[serde(default, rename = "workerName", alias = "worker_name")]
    pub worker_name: Option<String>,
    #[serde(default, rename = "workerTaskId", alias = "worker_task_id")]
    pub worker_task_id: Option<String>,
    pub state: String,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Matched {
        worker_name: String,
        worker_url: String,
        level: String,
        score: u32,
        reason: String,
    },
    Ambiguous {
        candidates: Vec<String>,
        top_score: u32,
        reason: String,
    },
    NoMatch {
        reason: String,
        explicit_target_failed: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TermMatchKind {
    None,
    SubToken,
    FullBoundary,
}

fn is_ascii_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn is_compound_sep(b: u8) -> bool {
    matches!(b, b'-' | b'_')
}

/// Match `needle` (lowercased) inside `haystack` (lowercased), respecting ASCII word boundaries
/// while supporting CJK / Unicode prompts seamlessly.
fn match_term_in_text(haystack: &str, needle: &str) -> TermMatchKind {
    if needle.is_empty() {
        return TermMatchKind::None;
    }

    let is_ascii_term = needle.is_ascii();
    if !is_ascii_term {
        return if haystack.contains(needle) {
            TermMatchKind::FullBoundary
        } else {
            TermMatchKind::None
        };
    }

    let h_bytes = haystack.as_bytes();
    let n_len = needle.len();
    let mut best = TermMatchKind::None;
    let mut start = 0;

    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let end = idx + n_len;

        let left_byte = if idx > 0 { Some(h_bytes[idx - 1]) } else { None };
        let right_byte = if end < h_bytes.len() {
            Some(h_bytes[end])
        } else {
            None
        };

        let left_word = left_byte.is_some_and(is_ascii_word_char);
        let right_word = right_byte.is_some_and(is_ascii_word_char);

        if !left_word && !right_word {
            let left_sep = left_byte.is_some_and(is_compound_sep);
            let right_sep = right_byte.is_some_and(is_compound_sep);
            if !left_sep && !right_sep {
                return TermMatchKind::FullBoundary;
            }
            best = TermMatchKind::SubToken;
        }

        start = idx + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }

    best
}

/// Score a single online worker against tags and prompt using L1 deterministic rules (0 Token).
pub fn score_worker_l1(worker: &WorkerEntry, tags: &[String], prompt: &str) -> (u32, Vec<String>) {
    let prompt_lower = prompt.to_lowercase();
    let name_lower = worker.name.to_lowercase();
    let mut score: u32 = 0;
    let mut reasons = Vec::new();

    // 1. Explicit tags matching (highest signal)
    for raw_tag in tags {
        let tag = raw_tag.trim().to_lowercase();
        if tag.is_empty() {
            continue;
        }
        if tag == name_lower {
            score += 100;
            reasons.push(format!("tag==name({})", worker.name));
            continue;
        }
        let mut exact_scope_hit = false;
        for scope in &worker.scopes {
            let sl = scope.trim().to_lowercase();
            if sl.is_empty() {
                continue;
            }
            if tag == sl {
                score += 50;
                reasons.push(format!("tag==scope({})", scope));
                exact_scope_hit = true;
                break;
            }
        }
        if !exact_scope_hit && tag.len() >= 2 {
            for scope in &worker.scopes {
                let sl = scope.trim().to_lowercase();
                if sl.len() >= 2 && (sl.contains(&tag) || tag.contains(&sl)) {
                    score += 15;
                    reasons.push(format!("tag~scope({}~{})", raw_tag, scope));
                    break;
                }
            }
        }
    }

    // 2. Worker name mentioned in prompt
    if name_lower.len() >= 2 {
        match match_term_in_text(&prompt_lower, &name_lower) {
            TermMatchKind::FullBoundary => {
                score += 40;
                reasons.push(format!("prompt:name({})", worker.name));
            }
            TermMatchKind::SubToken => {
                score += 18;
                reasons.push(format!("prompt:name-sub({})", worker.name));
            }
            TermMatchKind::None => {}
        }
    }

    // 3. Worker scopes mentioned in prompt
    let mut seen_scopes: Vec<String> = Vec::new();
    for scope in &worker.scopes {
        let sl = scope.trim().to_lowercase();
        if sl.is_empty() || seen_scopes.contains(&sl) {
            continue;
        }
        seen_scopes.push(sl.clone());

        match match_term_in_text(&prompt_lower, &sl) {
            TermMatchKind::FullBoundary => {
                score += 35;
                reasons.push(format!("prompt:scope({})", scope));
            }
            TermMatchKind::SubToken => {
                score += 15;
                reasons.push(format!("prompt:scope-sub({})", scope));
            }
            TermMatchKind::None => {
                // If scope is a compound identifier like `visual-diff`, allow sub-token hits
                // when user wrote `visual diff` with spaces instead of hyphens.
                if sl.contains('-') || sl.contains('_') {
                    let mut sub_hits = 0u32;
                    for sub in sl.split(|c| c == '-' || c == '_') {
                        if sub.len() >= 3
                            && match_term_in_text(&prompt_lower, sub) == TermMatchKind::FullBoundary
                        {
                            sub_hits += 1;
                        }
                    }
                    if sub_hits > 0 {
                        score += sub_hits * 8;
                        reasons.push(format!("prompt:scope-parts({}x{})", scope, sub_hits));
                    }
                }
            }
        }
    }

    (score, reasons)
}

/// Level-1 deterministic rule/scope router (0 Token).
pub fn route_l1(
    target: Option<&str>,
    tags: &[String],
    prompt: &str,
    workers: &[WorkerEntry],
    now_secs: u64,
    ttl_secs: u64,
) -> RouteDecision {
    // 1. Explicit target (--to <worker>)
    if let Some(t) = target.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(w) = workers.iter().find(|w| w.name.eq_ignore_ascii_case(t)) {
            if w.is_online(now_secs, ttl_secs) {
                return RouteDecision::Matched {
                    worker_name: w.name.clone(),
                    worker_url: w.url.clone(),
                    level: "L1-explicit".to_string(),
                    score: u32::MAX,
                    reason: format!("Explicit target match: {}", w.name),
                };
            }
            return RouteDecision::NoMatch {
                reason: format!("Target worker '{}' is currently offline", w.name),
                explicit_target_failed: true,
            };
        }
        return RouteDecision::NoMatch {
            reason: format!("Target worker '{}' is not registered", t),
            explicit_target_failed: true,
        };
    }

    // 2. Scope & keyword scoring across all online workers
    let online: Vec<&WorkerEntry> = workers
        .iter()
        .filter(|w| w.is_online(now_secs, ttl_secs))
        .collect();

    if online.is_empty() {
        return RouteDecision::NoMatch {
            reason: "No online workers registered in Hub".to_string(),
            explicit_target_failed: false,
        };
    }

    let mut scored: Vec<(&WorkerEntry, u32, Vec<String>)> = online
        .into_iter()
        .map(|w| {
            let (s, r) = score_worker_l1(w, tags, prompt);
            (w, s, r)
        })
        .collect();

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.name.cmp(&b.0.name)));

    let top_score = scored[0].1;
    if top_score == 0 {
        return RouteDecision::NoMatch {
            reason: "No worker scope matched prompt or tags (score=0)".to_string(),
            explicit_target_failed: false,
        };
    }

    let tied: Vec<&(&WorkerEntry, u32, Vec<String>)> =
        scored.iter().filter(|entry| entry.1 == top_score).collect();

    if tied.len() == 1 {
        let (winner, score, reasons) = tied[0];
        return RouteDecision::Matched {
            worker_name: winner.name.clone(),
            worker_url: winner.url.clone(),
            level: "L1-scope".to_string(),
            score: *score,
            reason: format!("Scope score {} ({})", score, reasons.join(", ")),
        };
    }

    let candidates: Vec<String> = tied.iter().map(|(w, _, _)| w.name.clone()).collect();
    RouteDecision::Ambiguous {
        reason: format!(
            "Ambiguous L1 scope tie (score={}) between workers: {}",
            top_score,
            candidates.join(", ")
        ),
        candidates,
        top_score,
    }
}

/// Extract and validate L2 AI router JSON output: `{"worker": "<name|null>", "reason": "..."}`.
pub fn parse_ai_router_response(
    raw: &str,
    valid_workers: &[WorkerEntry],
) -> Result<(Option<String>, String)> {
    let trimmed = raw.trim();
    let json_slice = if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end >= start {
            &trimmed[start..=end]
        } else {
            bail!("AI router output did not contain a valid JSON object");
        }
    } else {
        bail!("AI router output did not contain a JSON object");
    };

    let val: Value = serde_json::from_str(json_slice)?;
    let reason = val
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("AI router decision")
        .to_string();

    let worker_opt = match val.get("worker") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => {
            let candidate = s.trim();
            let matched = valid_workers
                .iter()
                .find(|w| w.name.eq_ignore_ascii_case(candidate))
                .map(|w| w.name.clone());
            if matched.is_none() {
                bail!(
                    "AI router selected unknown or offline worker '{}'",
                    candidate
                );
            }
            matched
        }
        Some(_) => bail!("AI router field 'worker' must be a string or null"),
    };

    Ok((worker_opt, reason))
}

pub struct HubConfig {
    pub hosts: Vec<String>,
    pub port: u16,
    pub name: String,
    pub display_name: Option<String>,
    pub advertise_url: String,
    pub state_dir: PathBuf,
    pub tasks_dir: PathBuf,
    pub workers_file: PathBuf,
    pub ai_router: bool,
    pub router_runner: String,
    pub router_custom_cmd: Option<String>,
    pub available_runners: BTreeMap<String, String>,
    pub worker_ttl_secs: u64,
    pub proxy: Option<String>,
    pub board_url: Option<String>,
    pub board_token: Option<String>,
    pub workers: Mutex<BTreeMap<String, WorkerEntry>>,
}

impl HubConfig {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        host: String,
        port: u16,
        name: String,
        display_name: Option<String>,
        advertise_url: Option<String>,
        state_dir: String,
        ai_router: bool,
        router_runner_arg: String,
        router_custom_cmd: Option<String>,
        worker_ttl_secs: u64,
        proxy: Option<String>,
        board_url: Option<String>,
        board_token: Option<String>,
    ) -> Result<Self> {
        let available_runners = discover_available_runners();
        let router_runner = if router_runner_arg == "auto" {
            if router_custom_cmd
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                "custom".to_string()
            } else if let Some(first) = available_runners.keys().next() {
                first.clone()
            } else {
                "agy".to_string()
            }
        } else {
            router_runner_arg
        };

        if ai_router {
            validate_runner(&router_runner, router_custom_cmd.as_deref())?;
        }

        let state_path = expand_tilde(&state_dir);
        let tasks_path = state_path.join("tasks");
        fs::create_dir_all(&tasks_path)?;

        let workers_file = state_path.join("workers.json");
        let initial_workers: BTreeMap<String, WorkerEntry> = if workers_file.is_file() {
            fs::read_to_string(&workers_file)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .unwrap_or_default()
        } else {
            BTreeMap::new()
        };

        let hosts = parse_hosts(&host);

        let normalized_display_name = display_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let resolved_advertise = advertise_url
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty())
            .map(|u| if u.ends_with('/') { u } else { format!("{}/", u) })
            .unwrap_or_else(|| default_advertise_url(&hosts, port));

        Ok(Self {
            hosts,
            port,
            name,
            display_name: normalized_display_name,
            advertise_url: resolved_advertise,
            state_dir: state_path,
            tasks_dir: tasks_path,
            workers_file,
            ai_router,
            router_runner,
            router_custom_cmd,
            available_runners,
            worker_ttl_secs,
            proxy,
            board_url,
            board_token,
            workers: Mutex::new(initial_workers),
        })
    }

    pub fn effective_display_name(&self) -> &str {
        self.display_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&self.name)
    }

    pub fn trigger_board_report(self: &Arc<Self>) {
        if self.board_url.is_some() && self.board_token.is_some() {
            let board_hub = Arc::clone(self);
            std::thread::spawn(move || board_hub.report_to_board());
        }
    }

    pub fn register_worker(&self, req: RegisterRequest) -> Result<WorkerEntry> {
        let name = req.name.trim().to_string();
        if name.is_empty() {
            bail!("Worker name must not be empty");
        }
        let url_raw = req.url.trim();
        if !url_raw.starts_with("http://") && !url_raw.starts_with("https://") {
            bail!("Worker url must start with http:// or https://");
        }
        let url = if url_raw.ends_with('/') {
            url_raw.to_string()
        } else {
            format!("{}/", url_raw)
        };

        // Normalize & deduplicate scopes
        let mut scopes = Vec::new();
        for s in req.scopes {
            for item in parse_csv_list(&s) {
                if !scopes
                    .iter()
                    .any(|e: &String| e.eq_ignore_ascii_case(&item))
                {
                    scopes.push(item);
                }
            }
        }

        let status = req
            .status
            .map(|s| s.trim().to_lowercase())
            .filter(|s| matches!(s.as_str(), "online" | "working"))
            .unwrap_or_else(|| "online".to_string());

        let display_name = req
            .display_name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let os = req
            .os
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let arch = req
            .arch
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let current_task = req
            .current_task
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let entry = WorkerEntry {
            name: name.clone(),
            display_name,
            url,
            scopes,
            os,
            arch,
            default_runner: req.default_runner,
            available_runners: req.available_runners,
            last_seen_epoch: now_epoch_secs(),
            last_seen: now_iso(),
            status,
            current_task,
            agent_card: req.agent_card,
        };

        let key = name.to_lowercase();
        let mut guard = self.workers.lock().expect("workers mutex poisoned");
        guard.insert(key, entry.clone());
        let serialized = serde_json::to_string_pretty(&*guard)?;
        drop(guard);

        atomic_write_file(&self.state_dir, &self.workers_file, "workers", &serialized)?;
        Ok(entry)
    }

    pub fn list_workers(&self) -> Vec<WorkerEntry> {
        let now = now_epoch_secs();
        let guard = self.workers.lock().expect("workers mutex poisoned");
        let mut out: Vec<WorkerEntry> = guard
            .values()
            .cloned()
            .map(|mut w| {
                w.status = w.effective_status(now, self.worker_ttl_secs);
                w
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    pub fn find_online_worker(&self, name: &str) -> Option<WorkerEntry> {
        let now = now_epoch_secs();
        let key = name.trim().to_lowercase();
        let guard = self.workers.lock().expect("workers mutex poisoned");
        guard.get(&key).and_then(|w| {
            if w.is_online(now, self.worker_ttl_secs) {
                let mut cloned = w.clone();
                cloned.status = cloned.effective_status(now, self.worker_ttl_secs);
                Some(cloned)
            } else {
                None
            }
        })
    }

    pub fn agent_card(&self) -> Value {
        let workers = self.list_workers();
        let online_workers: Vec<&WorkerEntry> =
            workers.iter().filter(|w| w.status != "offline").collect();

        let mut aggregated_scopes: Vec<String> = Vec::new();
        let mut skills: Vec<Value> = Vec::new();

        for w in &online_workers {
            for s in &w.scopes {
                if !aggregated_scopes
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(s))
                {
                    aggregated_scopes.push(s.clone());
                }
            }
            skills.push(json!({
                "id": format!("worker-{}", w.name.to_lowercase().replace(' ', "-")),
                "name": w.name,
                "description": format!(
                    "Routed worker {} (scopes: {})",
                    w.name,
                    if w.scopes.is_empty() { "none".to_string() } else { w.scopes.join(", ") }
                ),
                "tags": w.scopes
            }));
        }

        json!({
            "name": self.name,
            "displayName": self.effective_display_name(),
            "platform": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH
            },
            "description": format!(
                "bot2bot Hub Coordinator & Scope Router ({} online worker(s), aiRouter={}).",
                online_workers.len(),
                self.ai_router
            ),
            "url": self.advertise_url,
            "version": VERSION,
            "protocolVersion": "2026-12",
            "mode": "hub",
            "aiRouter": self.ai_router,
            "scopes": aggregated_scopes,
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

    pub fn task_path(&self, task_id: &str) -> Option<PathBuf> {
        if !is_valid_task_id(task_id) {
            return None;
        }
        Some(self.tasks_dir.join(format!("{}.json", task_id)))
    }

    pub fn save_task(&self, task: &HubTaskRecord) -> Result<()> {
        let path = self
            .task_path(&task.id)
            .ok_or_else(|| anyhow::anyhow!("Invalid task id: {}", task.id))?;
        let data = serde_json::to_string_pretty(task)?;
        atomic_write_file(&self.tasks_dir, &path, &task.id, &data)
    }

    pub fn load_task(&self, task_id: &str) -> Option<HubTaskRecord> {
        let path = self.task_path(task_id)?;
        let raw = fs::read_to_string(path).ok()?;
        let rec: HubTaskRecord = serde_json::from_str(&raw).ok()?;
        if rec.id == task_id { Some(rec) } else { None }
    }

    pub fn list_tasks(&self, limit: usize, state_filter: Option<&str>) -> Vec<HubTaskRecord> {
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
        for (_, p) in files {
            if out.len() >= limit {
                break;
            }
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(t) = serde_json::from_str::<HubTaskRecord>(&raw) {
                    if let Some(sf) = state_filter {
                        if !t.state.as_str().eq_ignore_ascii_case(sf) {
                            continue;
                        }
                    }
                    out.push(t);
                }
            }
        }
        out
    }

    /// Run L1 deterministic routing, optionally falling back to L2 AI routing when `--ai-router` is enabled.
    pub fn route_task(&self, target: Option<&str>, tags: &[String], prompt: &str) -> RouteDecision {
        let workers = self.list_workers();
        let now = now_epoch_secs();
        let l1 = route_l1(target, tags, prompt, &workers, now, self.worker_ttl_secs);

        match &l1 {
            RouteDecision::Matched { .. } => l1,
            RouteDecision::NoMatch {
                explicit_target_failed: true,
                ..
            } => l1,
            RouteDecision::Ambiguous { candidates, .. } if self.ai_router => {
                let subset: Vec<WorkerEntry> = workers
                    .into_iter()
                    .filter(|w| {
                        w.status != "offline"
                            && candidates
                                .iter()
                                .any(|c| c.eq_ignore_ascii_case(&w.name))
                    })
                    .collect();
                self.route_l2_ai(prompt, tags, &subset)
            }
            RouteDecision::NoMatch {
                explicit_target_failed: false,
                ..
            } if self.ai_router => {
                let online: Vec<WorkerEntry> = workers
                    .into_iter()
                    .filter(|w| w.status != "offline")
                    .collect();
                if online.is_empty() {
                    l1
                } else {
                    self.route_l2_ai(prompt, tags, &online)
                }
            }
            _ => l1,
        }
    }

    fn route_l2_ai(
        &self,
        prompt: &str,
        tags: &[String],
        candidates: &[WorkerEntry],
    ) -> RouteDecision {
        let roster: Vec<Value> = candidates
            .iter()
            .map(|w| {
                json!({
                    "name": w.name,
                    "scopes": w.scopes,
                    "status": w.status
                })
            })
            .collect();

        let router_prompt = format!(
            "You are a task router. Select the single best worker from the JSON roster below for the task.\n\
             Reply with ONLY valid JSON in the exact format {{\"worker\": \"<worker name or null>\", \"reason\": \"<short reason>\"}}.\n\
             Roster: {}\n\
             Tags: {:?}\n\
             Task: {}",
            serde_json::to_string(&roster).unwrap_or_else(|_| "[]".into()),
            tags,
            prompt
        );

        let cmd_res = build_command(
            &self.router_runner,
            &router_prompt,
            &self.available_runners,
            self.router_custom_cmd.as_deref(),
            &[],
        );

        let (bin, args) = match cmd_res {
            Ok(pair) => pair,
            Err(e) => {
                return RouteDecision::NoMatch {
                    reason: format!("L2 AI router command setup failed: {}", e),
                    explicit_target_failed: false,
                };
            }
        };

        let mut cmd = Command::new(&bin);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("GNOME_KEYRING_CONTROL");

        if let Some(proxy) = &self.proxy {
            cmd.env("http_proxy", proxy)
                .env("https_proxy", proxy)
                .env("HTTP_PROXY", proxy)
                .env("HTTPS_PROXY", proxy);
        }

        let output = match cmd.output() {
            Ok(out) => out,
            Err(e) => {
                return RouteDecision::NoMatch {
                    reason: format!("L2 AI router execution failed: {}", e),
                    explicit_target_failed: false,
                };
            }
        };

        if !output.status.success() {
            let err_txt = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return RouteDecision::NoMatch {
                reason: format!("L2 AI router exited with error: {}", err_txt),
                explicit_target_failed: false,
            };
        }

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        match parse_ai_router_response(&stdout, candidates) {
            Ok((Some(worker_name), reason)) => {
                if let Some(w) = candidates
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(&worker_name))
                {
                    RouteDecision::Matched {
                        worker_name: w.name.clone(),
                        worker_url: w.url.clone(),
                        level: "L2-ai".to_string(),
                        score: 1,
                        reason,
                    }
                } else {
                    RouteDecision::NoMatch {
                        reason: format!("L2 AI router selected unavailable worker '{}'", worker_name),
                        explicit_target_failed: false,
                    }
                }
            }
            Ok((None, reason)) => RouteDecision::NoMatch {
                reason: format!("L2 AI router declined to route: {}", reason),
                explicit_target_failed: false,
            },
            Err(e) => RouteDecision::NoMatch {
                reason: format!("L2 AI router parse error: {}", e),
                explicit_target_failed: false,
            },
        }
    }

    /// Dispatch a routed task to the target worker via standard A2A JSON-RPC `POST /` (`tasks/send`).
    pub fn dispatch_to_worker(&self, worker_url: &str, task: &HubTaskRecord) -> Result<String> {
        let mut meta = serde_json::Map::new();
        meta.insert("hubTaskId".into(), json!(task.id));
        meta.insert(
            "hubCallbackUrl".into(),
            json!(format!("{}hub/callback", self.advertise_url)),
        );
        if let Some(r) = &task.runner {
            meta.insert("runner".into(), json!(r));
        }
        if let Some(c) = &task.cwd {
            meta.insert("cwd".into(), json!(c));
        }

        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": task.id,
            "method": "tasks/send",
            "params": {
                "id": task.id,
                "metadata": Value::Object(meta),
                "message": {
                    "role": "user",
                    "parts": [{ "type": "text", "text": task.prompt }]
                }
            }
        });

        let agent = build_http_agent(self.proxy.as_deref(), 15);
        let resp = agent
            .post(worker_url)
            .set("User-Agent", &format!("bot2bot-hub/{}", VERSION))
            .send_json(rpc_body)
            .map_err(|e| anyhow::anyhow!("Failed to reach worker at {}: {}", worker_url, e))?;

        let val: Value = resp
            .into_json()
            .map_err(|e| anyhow::anyhow!("Invalid JSON response from worker: {}", e))?;

        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("Worker returned JSON-RPC error");
            bail!("Worker rejected task: {}", msg);
        }

        let worker_task_id = val
            .get("result")
            .and_then(|r| r.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or(&task.id)
            .to_string();

        Ok(worker_task_id)
    }

    pub fn submit_task(self: &Arc<Self>, req: SubmitRequest) -> (u16, Value) {
        if req.prompt.trim().is_empty() {
            return (400, json!({ "error": "Empty prompt" }));
        }

        let task_id = match req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                if !is_valid_task_id(id) {
                    return (
                        400,
                        json!({
                            "error": "Invalid task id: must be 1-64 ASCII letters, digits, '-', '_' or '.' (no leading '.' or '..')"
                        }),
                    );
                }
                id.to_string()
            }
            None => generate_task_id(),
        };

        let mut normalized_tags = Vec::new();
        for t in req.tags {
            for item in parse_csv_list(&t) {
                if !normalized_tags
                    .iter()
                    .any(|e: &String| e.eq_ignore_ascii_case(&item))
                {
                    normalized_tags.push(item);
                }
            }
        }

        let now = now_iso();
        let mut record = HubTaskRecord {
            id: task_id.clone(),
            prompt: req.prompt,
            target: req
                .target
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            tags: normalized_tags,
            callback_to: req
                .callback_to
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            runner: req
                .runner
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            cwd: req
                .cwd
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            routed_worker: None,
            routing_reason: None,
            routing_level: None,
            worker_task_id: None,
            state: HubTaskState::Open,
            summary: None,
            output: None,
            error: None,
            callback_dispatched: None,
            created_at: now.clone(),
            updated_at: now,
        };

        // 1. Persist in `open` state
        if let Err(e) = self.save_task(&record) {
            return (500, json!({ "error": e.to_string() }));
        }

        // 2. Route via L1 (and optional L2 AI router)
        let decision = self.route_task(record.target.as_deref(), &record.tags, &record.prompt);
        let (worker_name, worker_url, level, reason) = match decision {
            RouteDecision::Matched {
                worker_name,
                worker_url,
                level,
                reason,
                ..
            } => (worker_name, worker_url, level, reason),
            RouteDecision::Ambiguous {
                candidates,
                top_score,
                reason,
            } => {
                record.state = HubTaskState::Failed;
                record.error = Some(reason.clone());
                record.updated_at = now_iso();
                let _ = self.save_task(&record);
                self.trigger_board_report();
                return (
                    422,
                    json!({
                        "task_id": record.id,
                        "state": record.state.as_str(),
                        "error": reason,
                        "candidates": candidates,
                        "top_score": top_score
                    }),
                );
            }
            RouteDecision::NoMatch { reason, .. } => {
                record.state = HubTaskState::Failed;
                record.error = Some(reason.clone());
                record.updated_at = now_iso();
                let _ = self.save_task(&record);
                self.trigger_board_report();
                return (
                    422,
                    json!({
                        "task_id": record.id,
                        "state": record.state.as_str(),
                        "error": reason
                    }),
                );
            }
        };

        // 3. Transition `open -> routed`
        record.state = HubTaskState::Routed;
        record.routed_worker = Some(worker_name.clone());
        record.routing_level = Some(level.clone());
        record.routing_reason = Some(reason.clone());
        record.updated_at = now_iso();
        if let Err(e) = self.save_task(&record) {
            return (500, json!({ "error": e.to_string() }));
        }

        // 4. Dispatch via standard A2A `tasks/send` -> transition `routed -> working`
        match self.dispatch_to_worker(&worker_url, &record) {
            Ok(worker_task_id) => {
                // Reload in case a very fast worker already posted `/hub/callback`.
                if let Some(latest) = self.load_task(&record.id) {
                    if matches!(latest.state, HubTaskState::Completed | HubTaskState::Failed) {
                        self.trigger_board_report();
                        return (
                            200,
                            json!({
                                "task_id": latest.id,
                                "routed_worker": worker_name,
                                "routing_level": level,
                                "routing_reason": reason,
                                "state": latest.state.as_str(),
                                "task": latest
                            }),
                        );
                    }
                }

                record.state = HubTaskState::Working;
                record.worker_task_id = Some(worker_task_id);
                record.updated_at = now_iso();
                let _ = self.save_task(&record);

                self.trigger_board_report();

                (
                    200,
                    json!({
                        "task_id": record.id,
                        "routed_worker": worker_name,
                        "routing_level": level,
                        "routing_reason": reason,
                        "state": record.state.as_str(),
                        "task": record
                    }),
                )
            }
            Err(e) => {
                record.state = HubTaskState::Failed;
                record.error = Some(e.to_string());
                record.updated_at = now_iso();
                let _ = self.save_task(&record);

                self.trigger_board_report();

                (
                    502,
                    json!({
                        "task_id": record.id,
                        "routed_worker": worker_name,
                        "routing_level": level,
                        "state": record.state.as_str(),
                        "error": e.to_string()
                    }),
                )
            }
        }
    }

    pub fn handle_callback(self: &Arc<Self>, req: CallbackRequest) -> (u16, Value) {
        if !is_valid_task_id(&req.task_id) {
            return (400, json!({ "error": "Invalid taskId" }));
        }
        let Some(mut task) = self.load_task(&req.task_id) else {
            return (404, json!({ "error": "Task not found" }));
        };

        let new_state = match req.state.trim().to_lowercase().as_str() {
            "completed" | "done" | "ok" => HubTaskState::Completed,
            "failed" | "error" => HubTaskState::Failed,
            "working" => HubTaskState::Working,
            other => {
                return (
                    400,
                    json!({ "error": format!("Unsupported callback state: {}", other) }),
                );
            }
        };

        task.state = new_state.clone();
        if let Some(wtid) = req.worker_task_id.filter(|s| !s.trim().is_empty()) {
            task.worker_task_id = Some(wtid);
        }
        if let Some(summary) = req.summary {
            task.summary = Some(summary);
        }
        if let Some(output) = req.output {
            if task.summary.is_none() {
                task.summary = Some(output.trim().chars().take(300).collect());
            }
            if new_state == HubTaskState::Failed {
                task.error = Some(output.clone());
            }
            task.output = Some(output);
        }
        task.updated_at = now_iso();

        let should_dispatch_callback = matches!(
            task.state,
            HubTaskState::Completed | HubTaskState::Failed
        ) && task.callback_to.is_some()
            && task.callback_dispatched != Some(true);

        let callback_target_worker = if should_dispatch_callback {
            task.callback_to
                .as_deref()
                .and_then(|name| self.find_online_worker(name))
        } else {
            None
        };

        if callback_target_worker.is_some() {
            task.callback_dispatched = Some(true);
        }

        if let Err(e) = self.save_task(&task) {
            return (500, json!({ "error": e.to_string() }));
        }

        self.trigger_board_report();

        if let Some(cb_worker) = callback_target_worker {
            let hub = Arc::clone(self);
            let snapshot = task.clone();
            let from_worker = req
                .worker_name
                .or_else(|| snapshot.routed_worker.clone())
                .unwrap_or_else(|| "worker".to_string());
            std::thread::spawn(move || {
                hub.dispatch_callback_notification(&cb_worker, &snapshot, &from_worker);
            });
        }

        (
            200,
            json!({
                "status": "ok",
                "task_id": task.id,
                "state": task.state.as_str(),
                "callback_dispatched": task.callback_dispatched.unwrap_or(false),
                "task": task
            }),
        )
    }

    fn dispatch_callback_notification(
        &self,
        callback_worker: &WorkerEntry,
        completed_task: &HubTaskRecord,
        from_worker: &str,
    ) {
        let summary = completed_task
            .summary
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(completed_task.output.as_deref())
            .unwrap_or("(no summary)");
        let summary_excerpt: String = summary.chars().take(1200).collect();

        let cb_task_id = format!("cb-{}", completed_task.id);
        let safe_cb_id = if is_valid_task_id(&cb_task_id) {
            cb_task_id
        } else {
            generate_task_id()
        };

        let notice = format!(
            "[bot2bot Hub Callback]\nOriginal Task ID: {}\nWorker: {}\nStatus: {}\nSummary:\n{}",
            completed_task.id,
            from_worker,
            completed_task.state.as_str(),
            summary_excerpt
        );

        // Intentionally omit `hubCallbackUrl` so callback notifications never loop.
        let rpc_body = json!({
            "jsonrpc": "2.0",
            "id": safe_cb_id,
            "method": "tasks/send",
            "params": {
                "id": safe_cb_id,
                "metadata": {
                    "originTaskId": completed_task.id,
                    "originWorker": from_worker,
                    "originState": completed_task.state.as_str()
                },
                "message": {
                    "role": "user",
                    "parts": [{ "type": "text", "text": notice }]
                }
            }
        });

        let agent = build_http_agent(self.proxy.as_deref(), 15);
        let _ = agent
            .post(&callback_worker.url)
            .set("User-Agent", &format!("bot2bot-hub/{}", VERSION))
            .send_json(rpc_body);
    }

    pub fn build_board_payloads(&self) -> Vec<Value> {
        self.build_board_payloads_at(now_epoch_secs())
    }

    pub fn build_board_payloads_at(&self, now_secs: u64) -> Vec<Value> {
        let workers: Vec<WorkerEntry> = {
            let guard = self.workers.lock().expect("workers mutex poisoned");
            let mut out: Vec<WorkerEntry> = guard.values().cloned().collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            out
        };

        let total_count = workers.len();
        let online_count = workers
            .iter()
            .filter(|w| w.effective_status(now_secs, self.worker_ttl_secs) != "offline")
            .count();

        let tasks_records = self.list_tasks(20, None);
        let mut working_now: Option<String> = None;
        let mut active_task_by_worker: BTreeMap<String, String> = BTreeMap::new();

        let tasks: Vec<Value> = tasks_records
            .into_iter()
            .map(|t| {
                let title: String = t
                    .prompt
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(100)
                    .collect();
                let detail: String = t
                    .summary
                    .as_deref()
                    .or(t.error.as_deref())
                    .unwrap_or("")
                    .chars()
                    .take(240)
                    .collect();
                if t.state == HubTaskState::Working {
                    if working_now.is_none() {
                        working_now = Some(format!(
                            "{} -> {}: {}",
                            t.id,
                            t.routed_worker.as_deref().unwrap_or("?"),
                            title
                        ));
                    }
                    if let Some(ref rw) = t.routed_worker {
                        active_task_by_worker
                            .entry(rw.to_lowercase())
                            .or_insert_with(|| format!("{}: {}", t.id, title));
                    }
                }
                json!({
                    "id": t.id,
                    "agent": t.routed_worker.unwrap_or_else(|| self.name.clone()),
                    "runner": t.routing_level.unwrap_or_else(|| "hub".into()),
                    "state": t.state.as_str(),
                    "title": title,
                    "detail": detail,
                    "createdAt": t.created_at,
                    "updatedAt": t.updated_at
                })
            })
            .collect();

        let mut payloads = Vec::with_capacity(1 + workers.len());

        // 1. Hub's own board payload (includes recent Hub tasks)
        payloads.push(json!({
            "agent": {
                "id": self.name.to_ascii_lowercase().replace(' ', "-"),
                "name": self.effective_display_name(),
                "role": format!("bot2bot Hub ({}/{} workers online)", online_count, total_count),
                "status": if working_now.is_some() { "working" } else { "online" },
                "summary": working_now.unwrap_or_else(|| format!("Hub online · {}/{} workers online", online_count, total_count))
            },
            "tasks": tasks
        }));

        // 2. One board payload per registered worker (Hub acts as single unified reporter)
        for worker in &workers {
            let eff_status = worker.effective_status(now_secs, self.worker_ttl_secs);
            let display = worker
                .display_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(&worker.name);

            let mut role_parts: Vec<String> = Vec::new();
            match (&worker.os, &worker.arch) {
                (Some(os), Some(arch)) => role_parts.push(format!("{}/{}", os, arch)),
                (Some(os), None) => role_parts.push(os.clone()),
                (None, Some(arch)) => role_parts.push(arch.clone()),
                (None, None) => {}
            }
            if !worker.available_runners.is_empty() {
                role_parts.push(worker.available_runners.join(", "));
            } else if let Some(dr) = worker.default_runner.as_deref().filter(|s| !s.trim().is_empty()) {
                role_parts.push(dr.to_string());
            }
            role_parts.push(worker.name.clone());
            let role = role_parts.join(" · ");

            let summary = if eff_status == "offline" {
                format!("Offline · last seen {}", worker.last_seen)
            } else if eff_status == "working" {
                worker
                    .current_task
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| s.to_string())
                    .or_else(|| active_task_by_worker.get(&worker.name.to_lowercase()).cloned())
                    .unwrap_or_else(|| "Working on Hub task".to_string())
            } else if !worker.scopes.is_empty() {
                format!("Idle · scopes: {}", worker.scopes.join(", "))
            } else {
                "Idle · waiting for Hub tasks".to_string()
            };

            payloads.push(json!({
                "agent": {
                    "id": worker.name.to_ascii_lowercase().replace(' ', "-"),
                    "name": display,
                    "role": role,
                    "scopes": worker.scopes,
                    "status": eff_status,
                    "summary": summary
                },
                "tasks": []
            }));
        }

        payloads
    }

    pub fn report_to_board(&self) {
        let (Some(url), Some(token)) = (&self.board_url, &self.board_token) else {
            return;
        };

        let payloads = self.build_board_payloads();
        let agent = build_http_agent(self.proxy.as_deref(), 12);
        for payload in payloads {
            let _ = agent
                .post(url)
                .set("Authorization", &format!("Bearer {}", token))
                .set("User-Agent", &format!("bot2bot-hub/{}", VERSION))
                .send_json(payload);
        }
    }
}

fn parse_query_params(query: &str) -> (usize, Option<String>) {
    let mut limit = DEFAULT_TASK_LIMIT;
    let mut state = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "limit" {
                if let Ok(n) = v.parse::<usize>() {
                    limit = n.clamp(1, MAX_TASK_LIMIT);
                }
            } else if k == "state" && !v.trim().is_empty() {
                state = Some(v.trim().to_string());
            }
        }
    }
    (limit, state)
}

pub fn handle_hub_get(url: &str, hub: &HubConfig) -> (u16, Value) {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    match path {
        "/.well-known/agent-card.json" | "/.well-known/agent.json" => (200, hub.agent_card()),
        "/health" => {
            let workers = hub.list_workers();
            let online = workers.iter().filter(|w| w.status != "offline").count();
            (
                200,
                json!({
                    "status": "ok",
                    "mode": "hub",
                    "version": VERSION,
                    "name": hub.name,
                    "aiRouter": hub.ai_router,
                    "onlineWorkers": online,
                    "totalWorkers": workers.len()
                }),
            )
        }
        "/hub/workers" => (200, json!({ "workers": hub.list_workers() })),
        "/hub/tasks" => {
            let (limit, state_filter) = parse_query_params(query);
            (
                200,
                json!({ "tasks": hub.list_tasks(limit, state_filter.as_deref()) }),
            )
        }
        _ if path.starts_with("/hub/tasks/") => {
            let task_id = &path["/hub/tasks/".len()..];
            if !is_valid_task_id(task_id) {
                return (400, json!({ "error": "Invalid task id" }));
            }
            match hub.load_task(task_id) {
                Some(t) => (200, json!(t)),
                None => (404, json!({ "error": "Task not found" })),
            }
        }
        _ => (404, json!({ "error": "not found" })),
    }
}

fn hub_rpc_error(status: u16, rpc_id: Value, code: i64, msg: impl Into<String>) -> (u16, Value) {
    (
        status,
        json!({
            "jsonrpc": "2.0",
            "id": rpc_id,
            "error": { "code": code, "message": msg.into() }
        }),
    )
}

fn handle_hub_a2a_rpc(raw: &str, hub: &Arc<HubConfig>) -> (u16, Value) {
    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        return hub_rpc_error(400, Value::Null, -32700, "Parse error");
    };
    let Some(obj) = payload.as_object() else {
        return hub_rpc_error(400, Value::Null, -32600, "Invalid Request");
    };
    let rpc_id = obj.get("id").cloned().unwrap_or(Value::Null);
    if let Some(ver) = obj.get("jsonrpc") {
        if ver.as_str() != Some("2.0") {
            return hub_rpc_error(400, rpc_id, -32600, "Invalid Request: jsonrpc must be \"2.0\"");
        }
    }
    let Some(method) = obj.get("method").and_then(|v| v.as_str()) else {
        return hub_rpc_error(400, rpc_id, -32600, "Invalid Request: missing method");
    };
    let params = obj.get("params").cloned().unwrap_or_else(|| json!({}));
    if !params.is_object() {
        return hub_rpc_error(400, rpc_id, -32602, "Invalid params: params must be an object");
    }

    match method {
        "tasks/send" | "message/send" => {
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

            let meta = params.get("metadata").and_then(|v| v.as_object());
            let target = meta
                .and_then(|m| m.get("target").or_else(|| m.get("to")))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let callback_to = meta
                .and_then(|m| m.get("callbackTo").or_else(|| m.get("callback_to")))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let runner = meta
                .and_then(|m| m.get("runner"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let cwd = meta
                .and_then(|m| m.get("cwd"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let tags: Vec<String> = meta
                .and_then(|m| m.get("tags"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();

            let req = SubmitRequest {
                id: params
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                prompt,
                target,
                tags,
                callback_to,
                runner,
                cwd,
            };

            let (st, res) = hub.submit_task(req);
            if st == 200 {
                (200, json!({ "jsonrpc": "2.0", "id": rpc_id, "result": res }))
            } else {
                let err_msg = res
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Hub submit failed");
                hub_rpc_error(st, rpc_id, -32000, err_msg)
            }
        }
        "tasks/get" => {
            let Some(tid) = params
                .get("id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            else {
                return hub_rpc_error(400, rpc_id, -32602, "Invalid params: missing task id");
            };
            match hub.load_task(tid) {
                Some(t) => (200, json!({ "jsonrpc": "2.0", "id": rpc_id, "result": t })),
                None => hub_rpc_error(404, rpc_id, -32001, "Task not found"),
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
                json!({
                    "jsonrpc": "2.0",
                    "id": rpc_id,
                    "result": { "tasks": hub.list_tasks(limit, None) }
                }),
            )
        }
        _ => hub_rpc_error(400, rpc_id, -32601, format!("Method not found: {}", method)),
    }
}

pub fn handle_hub_post(url: &str, raw: &str, hub: &Arc<HubConfig>) -> (u16, Value) {
    let (path, _) = url.split_once('?').unwrap_or((url, ""));
    match path {
        "/" => handle_hub_a2a_rpc(raw, hub),
        "/hub/register" => match serde_json::from_str::<RegisterRequest>(raw) {
            Ok(req) => match hub.register_worker(req) {
                Ok(entry) => {
                    hub.trigger_board_report();
                    (200, json!({ "status": "ok", "worker": entry }))
                }
                Err(e) => (400, json!({ "error": e.to_string() })),
            },
            Err(e) => (400, json!({ "error": format!("Invalid register payload: {}", e) })),
        },
        "/hub/submit" => match serde_json::from_str::<SubmitRequest>(raw) {
            Ok(req) => hub.submit_task(req),
            Err(e) => (400, json!({ "error": format!("Invalid submit payload: {}", e) })),
        },
        "/hub/callback" => match serde_json::from_str::<CallbackRequest>(raw) {
            Ok(req) => hub.handle_callback(req),
            Err(e) => (400, json!({ "error": format!("Invalid callback payload: {}", e) })),
        },
        _ => (404, json!({ "error": "not found" })),
    }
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

fn handle_hub_request(mut req: Request, hub: Arc<HubConfig>) {
    let method = req.method().clone();
    let url = req.url().to_string();

    if method == Method::Get {
        let (status, body) = handle_hub_get(&url, &hub);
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
            respond_json(req, 400, &json!({ "error": "Read error" }));
            return;
        }
        if buf.len() > MAX_BODY_BYTES {
            respond_json(req, 413, &json!({ "error": "Payload too large" }));
            return;
        }
        let Ok(raw) = String::from_utf8(buf) else {
            respond_json(req, 400, &json!({ "error": "Invalid UTF-8 body" }));
            return;
        };

        let (status, body) = handle_hub_post(&url, &raw, &hub);
        respond_json(req, status, &body);
        return;
    }

    respond_json(req, 405, &json!({ "error": "method not allowed" }));
}

pub fn run_hub_server(hub: Arc<HubConfig>) -> Result<()> {
    let primary_addr = format_bind_addr(&hub.hosts[0], hub.port);
    let server = Server::http(&primary_addr)
        .map_err(|e| anyhow::anyhow!("Failed to bind Hub {}: {}", primary_addr, e))?;

    println!(
        "bot2bot v{} Hub '{}' listening on http://{} (hosts: {:?}, advertise: {}, state: {}, ai-router: {}, router-runner: {})",
        VERSION,
        hub.effective_display_name(),
        primary_addr,
        hub.hosts,
        hub.advertise_url,
        hub.state_dir.display(),
        hub.ai_router,
        if hub.ai_router {
            hub.router_runner.as_str()
        } else {
            "disabled"
        }
    );

    // Spawn resilient background listeners for each additional host in `--host`
    for extra_host in hub.hosts.iter().skip(1).cloned() {
        let extra_hub = Arc::clone(&hub);
        let port = hub.port;
        std::thread::spawn(move || {
            let extra_addr = format_bind_addr(&extra_host, port);
            let mut warned = false;
            loop {
                match Server::http(&extra_addr) {
                    Ok(extra_server) => {
                        warned = false;
                        println!("[bot2bot-hub] Bound additional listener on http://{}", extra_addr);
                        for req in extra_server.incoming_requests() {
                            let req_hub = Arc::clone(&extra_hub);
                            std::thread::spawn(move || handle_hub_request(req, req_hub));
                        }
                        eprintln!(
                            "[bot2bot-hub] Additional listener {} stopped; retrying every 5s...",
                            extra_addr
                        );
                    }
                    Err(e) => {
                        if !warned {
                            eprintln!(
                                "[bot2bot-hub] Additional listener {} not ready ({}); retrying every 5s...",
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

    if hub.board_url.is_some() && hub.board_token.is_some() {
        let hb_hub = Arc::clone(&hub);
        std::thread::spawn(move || loop {
            hb_hub.report_to_board();
            std::thread::sleep(Duration::from_secs(60));
        });
    }

    for req in server.incoming_requests() {
        let req_hub = Arc::clone(&hub);
        std::thread::spawn(move || handle_hub_request(req, req_hub));
    }

    Ok(())
}

/// Execute `bot2bot submit` against a running Hub and emit JSON or human-readable output.
#[allow(clippy::too_many_arguments)]
pub fn run_submit_cli(
    hub_url: &str,
    target: Option<String>,
    tags_csv: &str,
    callback_to: Option<String>,
    task_id: Option<String>,
    runner: Option<String>,
    cwd: Option<String>,
    proxy: Option<&str>,
    as_json: bool,
    prompt: String,
) -> Result<()> {
    if prompt.trim().is_empty() {
        bail!("Prompt must not be empty");
    }

    let endpoint = format!("{}/hub/submit", hub_url.trim().trim_end_matches('/'));
    let tags = parse_csv_list(tags_csv);
    let mut payload = json!({
        "prompt": prompt,
        "tags": tags
    });
    let obj = payload.as_object_mut().expect("json object");
    if let Some(id) = task_id.filter(|s| !s.trim().is_empty()) {
        obj.insert("id".into(), json!(id));
    }
    if let Some(to) = target.filter(|s| !s.trim().is_empty()) {
        obj.insert("target".into(), json!(to));
    }
    if let Some(cb) = callback_to.filter(|s| !s.trim().is_empty()) {
        obj.insert("callbackTo".into(), json!(cb));
    }
    if let Some(r) = runner.filter(|s| !s.trim().is_empty()) {
        obj.insert("runner".into(), json!(r));
    }
    if let Some(c) = cwd.filter(|s| !s.trim().is_empty()) {
        obj.insert("cwd".into(), json!(c));
    }

    let agent = build_http_agent(proxy, 30);
    let res = agent
        .post(&endpoint)
        .set("User-Agent", &format!("bot2bot-submit/{}", VERSION))
        .send_json(payload);

    match res {
        Ok(resp) => {
            let body: Value = resp
                .into_json()
                .map_err(|e| anyhow::anyhow!("Invalid JSON from Hub: {}", e))?;
            if as_json {
                println!("{}", serde_json::to_string_pretty(&body)?);
            } else {
                let tid = body
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let worker = body
                    .get("routed_worker")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let level = body
                    .get("routing_level")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let state = body
                    .get("state")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                println!(
                    "Submitted {} -> {} [{}] (state: {})",
                    tid, worker, level, state
                );
            }
            Ok(())
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body: Value = resp
                .into_json()
                .unwrap_or_else(|_| json!({ "error": format!("HTTP {}", code) }));
            if as_json {
                println!("{}", serde_json::to_string_pretty(&body)?);
            }
            let msg = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("Hub returned an error");
            bail!("Hub rejected task (HTTP {}): {}", code, msg);
        }
        Err(e) => {
            if as_json {
                println!("{}", json!({ "error": e.to_string() }));
            }
            bail!("Failed to connect to Hub {}: {}", endpoint, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_worker(name: &str, url: &str, scopes: &[&str], last_seen_epoch: u64) -> WorkerEntry {
        WorkerEntry {
            name: name.into(),
            display_name: None,
            url: url.into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            os: Some("linux".into()),
            arch: Some("x86_64".into()),
            default_runner: Some("custom".into()),
            available_runners: vec!["custom".into()],
            last_seen_epoch,
            last_seen: "2026-12-17T12:00:00+0800".into(),
            status: "online".into(),
            current_task: None,
            agent_card: None,
        }
    }

    fn test_hub(suffix: &str) -> (Arc<HubConfig>, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "bot2bot_hub_test_{}_{}",
            std::process::id(),
            suffix
        ));
        let _ = fs::remove_dir_all(&dir);
        let hub = Arc::new(
            HubConfig::new(
                "127.0.0.1".into(),
                18090,
                "Test-Hub".into(),
                Some("HomeLab Hub".into()),
                None,
                dir.to_string_lossy().into_owned(),
                false,
                "auto".into(),
                None,
                90,
                None,
                None,
                None,
            )
            .unwrap(),
        );
        (hub, dir)
    }

    #[test]
    fn test_l1_explicit_target_routing() {
        let now = 1_000;
        let workers = vec![
            mk_worker("ios-eye", "http://127.0.0.1:8091/", &["ios-eye", "visual-diff"], now),
            mk_worker("notes-bot", "http://127.0.0.1:8092/", &["notes-bot", "wechat"], now - 200),
        ];

        // Online explicit target
        let dec = route_l1(Some("IOS-EYE"), &[], "anything", &workers, now, 90);
        assert!(matches!(
            dec,
            RouteDecision::Matched {
                ref worker_name,
                ref level,
                ..
            } if worker_name == "ios-eye" && level == "L1-explicit"
        ));

        // Offline explicit target
        let dec = route_l1(Some("notes-bot"), &[], "anything", &workers, now, 90);
        assert!(matches!(
            dec,
            RouteDecision::NoMatch {
                explicit_target_failed: true,
                ref reason,
            } if reason.contains("offline")
        ));

        // Unknown explicit target
        let dec = route_l1(Some("ghost"), &[], "anything", &workers, now, 90);
        assert!(matches!(
            dec,
            RouteDecision::NoMatch {
                explicit_target_failed: true,
                ref reason,
            } if reason.contains("not registered")
        ));
    }

    #[test]
    fn test_l1_scope_matching_and_scoring() {
        let now = 2_000;
        let workers = vec![
            mk_worker(
                "ios-eye",
                "http://127.0.0.1:8091/",
                &["ios-eye", "ios-testing", "visual-diff"],
                now,
            ),
            mk_worker(
                "notes-bot",
                "http://127.0.0.1:8092/",
                &["notes-bot", "wechat", "obsidian"],
                now,
            ),
            mk_worker(
                "ios-generic",
                "http://127.0.0.1:8093/",
                &["ios", "api"],
                now,
            ),
        ];

        // Mixed CJK + hyphenated scope exact match
        let dec = route_l1(
            None,
            &[],
            "在 837KB 大笔记实测中发现 visual-diff 阈值过严，请优化",
            &workers,
            now,
            90,
        );
        assert!(matches!(
            dec,
            RouteDecision::Matched {
                ref worker_name,
                ref level,
                ..
            } if worker_name == "ios-eye" && level == "L1-scope"
        ));

        // More specific scope `ios-eye` beats shorter prefix `ios`
        let dec = route_l1(None, &[], "ios-eye 截图对比失败", &workers, now, 90);
        assert!(matches!(
            dec,
            RouteDecision::Matched { ref worker_name, .. } if worker_name == "ios-eye"
        ));

        // Space-separated compound scope words `visual diff` still hit `visual-diff`
        let dec = route_l1(None, &[], "Please improve visual diff threshold", &workers, now, 90);
        assert!(matches!(
            dec,
            RouteDecision::Matched { ref worker_name, .. } if worker_name == "ios-eye"
        ));

        // Word boundary protection: `api` must NOT match inside `capital`
        let dec = route_l1(None, &[], "Capital city population report", &workers, now, 90);
        assert!(matches!(dec, RouteDecision::NoMatch { .. }));

        // Tags boost beats unrelated prompt
        let dec = route_l1(
            None,
            &["obsidian".into()],
            "please run sync job",
            &workers,
            now,
            90,
        );
        assert!(matches!(
            dec,
            RouteDecision::Matched { ref worker_name, .. } if worker_name == "notes-bot"
        ));
    }

    #[test]
    fn test_l1_tie_returns_ambiguous() {
        let now = 3_000;
        let workers = vec![
            mk_worker("worker-a", "http://127.0.0.1:8091/", &["rust", "cli"], now),
            mk_worker("worker-b", "http://127.0.0.1:8092/", &["rust", "web"], now),
        ];
        let dec = route_l1(None, &[], "fix rust compiler warning", &workers, now, 90);
        assert!(matches!(
            dec,
            RouteDecision::Ambiguous {
                ref candidates,
                top_score: 35,
                ..
            } if candidates == &vec!["worker-a".to_string(), "worker-b".to_string()]
        ));
    }

    #[test]
    fn test_parse_ai_router_response() {
        let now = 4_000;
        let workers = vec![
            mk_worker("ios-eye", "http://127.0.0.1:8091/", &["visual-diff"], now),
            mk_worker("notes-bot", "http://127.0.0.1:8092/", &["wechat"], now),
        ];

        let raw_fenced = "```json\n{\"worker\": \"ios-eye\", \"reason\": \"matches iOS testing\"}\n```";
        let (w, reason) = parse_ai_router_response(raw_fenced, &workers).unwrap();
        assert_eq!(w.as_deref(), Some("ios-eye"));
        assert_eq!(reason, "matches iOS testing");

        let raw_null = r#"{"worker": null, "reason": "none fit"}"#;
        let (w, _) = parse_ai_router_response(raw_null, &workers).unwrap();
        assert!(w.is_none());

        let raw_unknown = r#"{"worker": "nonexistent", "reason": "guess"}"#;
        assert!(parse_ai_router_response(raw_unknown, &workers).is_err());
    }

    #[test]
    fn test_hub_register_agent_card_and_persistence() {
        let (hub, dir) = test_hub("register");

        let payload = json!({
            "name": "ios-eye",
            "displayName": "MacBook Pro iOS",
            "url": "http://127.0.0.1:18091",
            "scopes": ["ios-eye", "visual-diff", "ios-testing"],
            "os": "macos",
            "arch": "aarch64",
            "defaultRunner": "custom",
            "availableRunners": ["custom"],
            "currentTask": "task-1: visual diff check"
        });
        let (st, body) = handle_hub_post("/hub/register", &payload.to_string(), &hub);
        assert_eq!(st, 200);
        assert_eq!(body["worker"]["name"], "ios-eye");
        assert_eq!(body["worker"]["displayName"], "MacBook Pro iOS");
        assert_eq!(body["worker"]["os"], "macos");
        assert_eq!(body["worker"]["arch"], "aarch64");
        assert_eq!(body["worker"]["currentTask"], "task-1: visual diff check");
        assert_eq!(body["worker"]["url"], "http://127.0.0.1:18091/");

        // GET /hub/workers returns registered worker
        let (st, workers_resp) = handle_hub_get("/hub/workers", &hub);
        assert_eq!(st, 200);
        assert_eq!(workers_resp["workers"].as_array().unwrap().len(), 1);

        // GET /.well-known/agent-card.json aggregates worker scopes & skills
        let (st, card) = handle_hub_get("/.well-known/agent-card.json", &hub);
        assert_eq!(st, 200);
        assert_eq!(card["mode"], "hub");
        assert_eq!(card["displayName"], "HomeLab Hub");
        assert_eq!(card["aiRouter"], false);
        assert!(
            card["scopes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v == "visual-diff")
        );
        assert_eq!(card["skills"].as_array().unwrap().len(), 1);

        // Reloading Hub from same state_dir preserves workers.json including new metadata
        let reloaded = HubConfig::new(
            "127.0.0.1".into(),
            18090,
            "Test-Hub".into(),
            None,
            None,
            dir.to_string_lossy().into_owned(),
            false,
            "auto".into(),
            None,
            90,
            None,
            None,
            None,
        )
        .unwrap();
        let reloaded_workers = reloaded.list_workers();
        assert_eq!(reloaded_workers.len(), 1);
        assert_eq!(
            reloaded_workers[0].display_name.as_deref(),
            Some("MacBook Pro iOS")
        );
        assert_eq!(reloaded_workers[0].os.as_deref(), Some("macos"));
        assert_eq!(reloaded_workers[0].arch.as_deref(), Some("aarch64"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hub_task_state_machine_and_callback() {
        let (hub, dir) = test_hub("callback");

        // Submit with no workers -> persisted as failed (HTTP 422)
        let submit_payload = json!({
            "id": "hub-t-01",
            "prompt": "fix visual-diff",
            "callbackTo": "notes-bot"
        });
        let (st, body) = handle_hub_post("/hub/submit", &submit_payload.to_string(), &hub);
        assert_eq!(st, 422);
        assert_eq!(body["state"], "failed");

        // GET /hub/tasks/hub-t-01 returns persisted record
        let (st, task_body) = handle_hub_get("/hub/tasks/hub-t-01", &hub);
        assert_eq!(st, 200);
        assert_eq!(task_body["id"], "hub-t-01");
        assert_eq!(task_body["state"], "failed");

        // Simulate a working task and deliver callback
        let working_rec = HubTaskRecord {
            id: "hub-t-02".into(),
            prompt: "optimize visual-diff".into(),
            target: Some("ios-eye".into()),
            tags: vec!["visual-diff".into()],
            callback_to: Some("notes-bot".into()),
            runner: None,
            cwd: None,
            routed_worker: Some("ios-eye".into()),
            routing_reason: Some("Explicit target".into()),
            routing_level: Some("L1-explicit".into()),
            worker_task_id: Some("hub-t-02".into()),
            state: HubTaskState::Working,
            summary: None,
            output: None,
            error: None,
            callback_dispatched: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        hub.save_task(&working_rec).unwrap();

        let cb_payload = json!({
            "taskId": "hub-t-02",
            "workerName": "ios-eye",
            "state": "completed",
            "summary": "Fixed visual-diff threshold"
        });
        let (st, cb_resp) = handle_hub_post("/hub/callback", &cb_payload.to_string(), &hub);
        assert_eq!(st, 200);
        assert_eq!(cb_resp["state"], "completed");
        assert_eq!(cb_resp["task"]["summary"], "Fixed visual-diff threshold");

        // GET /hub/tasks?state=completed filters properly
        let (st, list_resp) = handle_hub_get("/hub/tasks?state=completed", &hub);
        assert_eq!(st, 200);
        let arr = list_resp["tasks"].as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["id"], "hub-t-02");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_worker_entry_v030_backward_compat_deserialization() {
        let legacy_json = r#"{
            "name": "legacy-worker",
            "url": "http://127.0.0.1:8091/",
            "scopes": ["rust"],
            "defaultRunner": "claude",
            "availableRunners": ["claude"],
            "lastSeenEpoch": 1000,
            "lastSeen": "2026-12-17T12:00:00+0800",
            "status": "online"
        }"#;
        let entry: WorkerEntry = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(entry.name, "legacy-worker");
        assert!(entry.display_name.is_none());
        assert!(entry.os.is_none());
        assert!(entry.arch.is_none());
        assert!(entry.current_task.is_none());
    }

    #[test]
    fn test_build_board_payloads_hub_and_online_working_offline_workers() {
        let (hub, dir) = test_hub("board_payloads");
        let now = 10_000u64;

        {
            let mut guard = hub.workers.lock().unwrap();
            // 1. Online idle worker with scopes
            guard.insert(
                "alpha-worker".into(),
                WorkerEntry {
                    name: "alpha-worker".into(),
                    display_name: Some("Alpha Builder".into()),
                    url: "http://10.0.0.2:8091/".into(),
                    scopes: vec!["rust".into(), "cli".into()],
                    os: Some("linux".into()),
                    arch: Some("x86_64".into()),
                    default_runner: Some("claude".into()),
                    available_runners: vec!["agy".into(), "claude".into()],
                    last_seen_epoch: now - 10,
                    last_seen: "2026-12-17T12:00:00+0800".into(),
                    status: "online".into(),
                    current_task: None,
                    agent_card: None,
                },
            );
            // 2. Working worker
            guard.insert(
                "macbook-pro-ios".into(),
                WorkerEntry {
                    name: "macbook-pro-ios".into(),
                    display_name: Some("MacBook Pro iOS".into()),
                    url: "http://10.0.0.3:8091/".into(),
                    scopes: vec!["ios-eye".into()],
                    os: Some("macos".into()),
                    arch: Some("aarch64".into()),
                    default_runner: Some("agy".into()),
                    available_runners: vec!["agy".into()],
                    last_seen_epoch: now - 5,
                    last_seen: "2026-12-17T12:00:05+0800".into(),
                    status: "working".into(),
                    current_task: Some("task-42: run UI snapshot diff".into()),
                    agent_card: None,
                },
            );
            // 3. Offline worker (last_seen_epoch older than TTL=90)
            guard.insert(
                "stale-node".into(),
                WorkerEntry {
                    name: "stale-node".into(),
                    display_name: None,
                    url: "http://10.0.0.4:8091/".into(),
                    scopes: vec![],
                    os: Some("linux".into()),
                    arch: Some("aarch64".into()),
                    default_runner: Some("codex".into()),
                    available_runners: vec![],
                    last_seen_epoch: now - 300,
                    last_seen: "2026-12-17T11:55:00+0800".into(),
                    status: "online".into(),
                    current_task: None,
                    agent_card: None,
                },
            );
        }

        // Save one working Hub task
        let task = HubTaskRecord {
            id: "hub-work-1".into(),
            prompt: "Run iOS snapshot suite".into(),
            target: Some("macbook-pro-ios".into()),
            tags: vec!["ios-eye".into()],
            callback_to: None,
            runner: None,
            cwd: None,
            routed_worker: Some("macbook-pro-ios".into()),
            routing_reason: Some("Explicit".into()),
            routing_level: Some("L1-explicit".into()),
            worker_task_id: Some("hub-work-1".into()),
            state: HubTaskState::Working,
            summary: None,
            output: None,
            error: None,
            callback_dispatched: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        hub.save_task(&task).unwrap();

        let payloads = hub.build_board_payloads_at(now);
        assert_eq!(payloads.len(), 4);

        // Hub payload
        let hub_p = &payloads[0];
        assert_eq!(hub_p["agent"]["id"], "test-hub");
        assert_eq!(hub_p["agent"]["name"], "HomeLab Hub");
        assert_eq!(hub_p["agent"]["role"], "bot2bot Hub (2/3 workers online)");
        assert_eq!(hub_p["agent"]["status"], "working");
        assert_eq!(hub_p["tasks"].as_array().unwrap().len(), 1);

        // Alpha (online idle)
        let alpha_p = &payloads[1];
        assert_eq!(alpha_p["agent"]["id"], "alpha-worker");
        assert_eq!(alpha_p["agent"]["name"], "Alpha Builder");
        assert_eq!(alpha_p["agent"]["role"], "linux/x86_64 · agy, claude · alpha-worker");
        assert_eq!(alpha_p["agent"]["scopes"], json!(["rust", "cli"]));
        assert_eq!(alpha_p["agent"]["status"], "online");
        assert_eq!(alpha_p["agent"]["summary"], "Idle · scopes: rust, cli");
        assert_eq!(alpha_p["tasks"].as_array().unwrap().len(), 0);

        // MacBook Pro iOS (working)
        let mac_p = &payloads[2];
        assert_eq!(mac_p["agent"]["id"], "macbook-pro-ios");
        assert_eq!(mac_p["agent"]["name"], "MacBook Pro iOS");
        assert_eq!(mac_p["agent"]["role"], "macos/aarch64 · agy · macbook-pro-ios");
        assert_eq!(mac_p["agent"]["status"], "working");
        assert_eq!(mac_p["agent"]["summary"], "task-42: run UI snapshot diff");
        assert_eq!(mac_p["tasks"].as_array().unwrap().len(), 0);

        // Stale node (offline due to TTL)
        let stale_p = &payloads[3];
        assert_eq!(stale_p["agent"]["id"], "stale-node");
        assert_eq!(stale_p["agent"]["name"], "stale-node");
        assert_eq!(stale_p["agent"]["role"], "linux/aarch64 · codex · stale-node");
        assert_eq!(stale_p["agent"]["status"], "offline");
        assert_eq!(
            stale_p["agent"]["summary"],
            "Offline · last seen 2026-12-17T11:55:00+0800"
        );
        assert_eq!(stale_p["tasks"].as_array().unwrap().len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }
}
