#!/usr/bin/env python3
"""
cli2a2a — Turn any AI Coding CLI (agy / claude / codex / gemini / custom)
into a standard A2A (Agent-to-Agent) HTTP worker with zero external dependencies.

Usage:
  python3 cli2a2a.py --host 127.0.0.1 --port 8090 --runner auto
"""
import argparse
import json
import os
import shlex
import shutil
import subprocess
import threading
import time
import urllib.request
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Dict, List, Optional

VERSION = "0.1.0"

BUILTIN_RUNNERS = {
    "agy": {
        "binary": "agy",
        "label": "Antigravity CLI",
        "build_cmd": lambda binary, prompt, extra: [
            binary, "-p", prompt, "--dangerously-skip-permissions", "--output-format", "text", *extra
        ],
    },
    "claude": {
        "binary": "claude",
        "label": "Claude Code CLI",
        "build_cmd": lambda binary, prompt, extra: [
            binary, "-p", prompt, "--dangerously-skip-permissions", *extra
        ],
    },
    "codex": {
        "binary": "codex",
        "label": "OpenAI Codex CLI",
        "build_cmd": lambda binary, prompt, extra: [
            binary, "exec", prompt, *extra
        ],
    },
    "gemini": {
        "binary": "gemini",
        "label": "Gemini CLI",
        "build_cmd": lambda binary, prompt, extra: [
            binary, "-p", prompt, *extra
        ],
    },
}


def discover_available_runners() -> Dict[str, str]:
    """Return a mapping of runner_name -> resolved binary path found on this host."""
    found: Dict[str, str] = {}
    for name, spec in BUILTIN_RUNNERS.items():
        path = shutil.which(spec["binary"])
        if path:
            found[name] = path
    return found


def build_command(
    runner_name: str,
    prompt: str,
    available: Dict[str, str],
    custom_cmd_template: Optional[str] = None,
    extra_args: Optional[List[str]] = None,
) -> List[str]:
    extra = extra_args or []
    if runner_name == "custom":
        if not custom_cmd_template:
            raise ValueError("Custom runner selected but --custom-cmd / A2A_CUSTOM_CMD is not set")
        parts = shlex.split(custom_cmd_template)
        return [p.replace("{prompt}", prompt) for p in parts] + extra

    if runner_name not in BUILTIN_RUNNERS:
        raise ValueError(f"Unsupported runner: {runner_name}")

    binary = available.get(runner_name) or BUILTIN_RUNNERS[runner_name]["binary"]
    return BUILTIN_RUNNERS[runner_name]["build_cmd"](binary, prompt, extra)


class A2AServerState:
    def __init__(self, args: argparse.Namespace):
        self.host: str = args.host
        self.port: int = args.port
        self.name: str = args.name
        self.default_cwd: str = os.path.expanduser(args.cwd)
        self.tasks_dir: Path = Path(os.path.expanduser(args.tasks_dir))
        self.tasks_dir.mkdir(parents=True, exist_ok=True)
        self.proxy: Optional[str] = args.proxy or os.environ.get("A2A_PROXY")
        self.timeout_secs: int = args.timeout
        self.custom_cmd: Optional[str] = args.custom_cmd or os.environ.get("A2A_CUSTOM_CMD")
        self.extra_args: List[str] = shlex.split(args.extra_args) if args.extra_args else []
        self.board_url: Optional[str] = args.board_url or os.environ.get("A2A_BOARD_URL")
        self.board_token: Optional[str] = args.board_token or os.environ.get("A2A_BOARD_TOKEN")
        self.available_runners: Dict[str, str] = discover_available_runners()

        if args.runner == "auto":
            if self.custom_cmd:
                self.default_runner = "custom"
            elif self.available_runners:
                self.default_runner = next(iter(self.available_runners.keys()))
            else:
                self.default_runner = "agy"
        else:
            self.default_runner = args.runner

    def agent_card(self) -> dict:
        skills = []
        for rname in self.available_runners:
            skills.append({
                "id": f"cli-{rname}",
                "name": BUILTIN_RUNNERS[rname]["label"],
                "description": f"Execute autonomous tasks via `{rname}` CLI on {self.name}."
            })
        if self.custom_cmd:
            skills.append({
                "id": "cli-custom",
                "name": "Custom CLI Runner",
                "description": f"Execute autonomous tasks via custom CLI template on {self.name}."
            })
        if not skills:
            skills.append({
                "id": f"cli-{self.default_runner}",
                "name": f"{self.default_runner} CLI Runner",
                "description": f"Configured default runner `{self.default_runner}`."
            })

        return {
            "name": self.name,
            "description": f"Universal CLI-to-A2A worker (default runner: {self.default_runner}; detected: {', '.join(self.available_runners.keys()) or 'none'}).",
            "url": f"http://{self.host}:{self.port}/",
            "version": VERSION,
            "protocolVersion": "2026-12",
            "capabilities": {
                "streaming": False,
                "pushNotifications": False,
                "stateTransitionHistory": True,
            },
            "defaultInputModes": ["text/plain"],
            "defaultOutputModes": ["text/plain"],
            "skills": skills,
        }

    def task_path(self, task_id: str) -> Path:
        safe_id = "".join(c for c in task_id if c.isalnum() or c in ("-", "_"))[:64] or "task"
        return self.tasks_dir / f"{safe_id}.json"

    def save_task(self, task: dict):
        p = self.task_path(task["id"])
        tmp = p.with_suffix(".tmp")
        tmp.write_text(json.dumps(task, ensure_ascii=False, indent=2), encoding="utf-8")
        tmp.replace(p)

    def load_task(self, task_id: str) -> Optional[dict]:
        p = self.task_path(task_id)
        if not p.exists():
            return None
        return json.loads(p.read_text(encoding="utf-8"))

    def list_tasks(self, limit: int = 20) -> List[dict]:
        items = []
        for f in sorted(self.tasks_dir.glob("*.json"), key=lambda p: p.stat().st_mtime, reverse=True)[:limit]:
            try:
                t = json.loads(f.read_text(encoding="utf-8"))
                items.append({
                    "id": t["id"],
                    "runner": t.get("runner", self.default_runner),
                    "state": t["status"]["state"],
                    "createdAt": t.get("createdAt"),
                    "updatedAt": t.get("updatedAt"),
                    "promptPreview": t.get("prompt", "")[:100],
                })
            except Exception:
                pass
        return items

    def report_to_board(self):
        if not (self.board_url and self.board_token):
            return
        try:
            tasks = []
            working_now = None
            for f in sorted(self.tasks_dir.glob("*.json"), key=lambda p: p.stat().st_mtime, reverse=True)[:20]:
                t = json.loads(f.read_text(encoding="utf-8"))
                st = t.get("status", {}).get("state", "unknown")
                title = t.get("prompt", "").splitlines()[0][:100]
                detail = ""
                parts = t.get("status", {}).get("message", {}).get("parts", [])
                if parts and isinstance(parts[0], dict):
                    detail = parts[0].get("text", "").strip()[:240]
                if st == "working" and not working_now:
                    working_now = f"{t['id']}: {title}"
                tasks.append({
                    "id": t["id"],
                    "agent": self.name,
                    "runner": t.get("runner", self.default_runner),
                    "state": st,
                    "title": title,
                    "detail": detail,
                    "createdAt": t.get("createdAt"),
                    "updatedAt": t.get("updatedAt"),
                })

            payload = {
                "agent": {
                    "id": self.name.lower().replace(" ", "-"),
                    "name": self.name,
                    "role": f"cli2a2a ({', '.join(self.available_runners.keys()) or self.default_runner})",
                    "status": "working" if working_now else "online",
                    "summary": working_now or "Idle · waiting for A2A tasks",
                },
                "tasks": tasks,
            }
            req = urllib.request.Request(
                self.board_url,
                data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
                headers={
                    "Content-Type": "application/json",
                    "Authorization": f"Bearer {self.board_token}",
                    "User-Agent": f"cli2a2a/{VERSION}",
                },
                method="POST",
            )
            if self.proxy:
                opener = urllib.request.build_opener(
                    urllib.request.ProxyHandler({"http": self.proxy, "https": self.proxy})
                )
                opener.open(req, timeout=12).read()
            else:
                urllib.request.urlopen(req, timeout=12).read()
        except Exception as e:
            print(f"[board-report] warning: {e}", flush=True)

    def run_task_async(self, task_id: str, prompt: str, runner: str, cwd: str):
        task = self.load_task(task_id)
        if not task:
            return

        env = os.environ.copy()
        # Prevent headless Linux services from blocking on locked desktop keyrings
        env.pop("DBUS_SESSION_BUS_ADDRESS", None)
        env.pop("GNOME_KEYRING_CONTROL", None)
        if runner == "agy" and "SSH_CONNECTION" not in env:
            env["SSH_CONNECTION"] = f"127.0.0.1 0 {self.host} {self.port}"
        if self.proxy:
            env["http_proxy"] = self.proxy
            env["https_proxy"] = self.proxy
            env["HTTP_PROXY"] = self.proxy
            env["HTTPS_PROXY"] = self.proxy

        work_dir = os.path.expanduser(cwd) if cwd else self.default_cwd
        if not os.path.isdir(work_dir):
            work_dir = self.default_cwd

        try:
            cmd = build_command(
                runner_name=runner,
                prompt=prompt,
                available=self.available_runners,
                custom_cmd_template=self.custom_cmd,
                extra_args=self.extra_args,
            )
            proc = subprocess.run(
                cmd,
                cwd=work_dir,
                env=env,
                capture_output=True,
                text=True,
                timeout=self.timeout_secs,
            )
            task["updatedAt"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
            if proc.returncode == 0:
                task["status"] = {
                    "state": "completed",
                    "message": {
                        "role": "agent",
                        "parts": [{"type": "text", "text": proc.stdout.strip()}],
                    },
                }
            else:
                err = (proc.stderr or proc.stdout or f"exit code {proc.returncode}").strip()
                task["status"] = {
                    "state": "failed",
                    "message": {
                        "role": "agent",
                        "parts": [{"type": "text", "text": err[-4000:]}],
                    },
                }
        except Exception as e:
            task["updatedAt"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
            task["status"] = {
                "state": "failed",
                "message": {
                    "role": "agent",
                    "parts": [{"type": "text", "text": str(e)}],
                },
            }

        self.save_task(task)
        self.report_to_board()


def make_handler(state: A2AServerState):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, fmt, *args):
            ts = time.strftime("%H:%M:%S")
            print(f"[{ts}] {self.address_string()} {fmt % args}", flush=True)

        def send_json(self, code: int, payload: dict):
            body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path in ("/.well-known/agent-card.json", "/.well-known/agent.json"):
                self.send_json(200, state.agent_card())
            elif self.path == "/health":
                self.send_json(200, {
                    "status": "ok",
                    "version": VERSION,
                    "defaultRunner": state.default_runner,
                    "availableRunners": list(state.available_runners.keys()),
                })
            elif self.path == "/tasks":
                self.send_json(200, {"tasks": state.list_tasks()})
            else:
                self.send_json(404, {"error": "not found"})

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            try:
                req = json.loads(raw.decode("utf-8"))
            except Exception:
                return self.send_json(400, {"jsonrpc": "2.0", "id": None, "error": {"code": -32700, "message": "Parse error"}})

            rpc_id = req.get("id")
            method = req.get("method", "")
            params = req.get("params") or {}

            if method in ("tasks/send", "message/send"):
                task_id = params.get("id") or str(uuid.uuid4())[:8]
                msg = params.get("message") or {}
                parts = msg.get("parts") or []
                prompt = "\n".join(p.get("text", "") for p in parts if isinstance(p, dict) and p.get("text"))
                if not prompt:
                    prompt = params.get("prompt", "")
                if not prompt:
                    return self.send_json(400, {"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32602, "message": "Empty prompt"}})

                meta = params.get("metadata") or {}
                runner = meta.get("runner") or state.default_runner
                cwd = meta.get("cwd") or state.default_cwd

                now = time.strftime("%Y-%m-%dT%H:%M:%S%z")
                task = {
                    "id": task_id,
                    "runner": runner,
                    "createdAt": now,
                    "updatedAt": now,
                    "cwd": cwd,
                    "prompt": prompt,
                    "status": {"state": "working"},
                }
                state.save_task(task)
                threading.Thread(target=state.report_to_board, daemon=True).start()
                threading.Thread(
                    target=state.run_task_async,
                    args=(task_id, prompt, runner, cwd),
                    daemon=True,
                ).start()
                return self.send_json(200, {"jsonrpc": "2.0", "id": rpc_id, "result": task})

            if method == "tasks/get":
                task = state.load_task(params.get("id", ""))
                if not task:
                    return self.send_json(404, {"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32001, "message": "Task not found"}})
                return self.send_json(200, {"jsonrpc": "2.0", "id": rpc_id, "result": task})

            if method == "tasks/list":
                return self.send_json(200, {"jsonrpc": "2.0", "id": rpc_id, "result": {"tasks": state.list_tasks()}})

            return self.send_json(400, {"jsonrpc": "2.0", "id": rpc_id, "error": {"code": -32601, "message": f"Method not found: {method}"}})

    return Handler


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="cli2a2a — Turn any AI Coding CLI into a standard A2A worker")
    p.add_argument("--host", default=os.environ.get("A2A_HOST", "127.0.0.1"), help="Bind IP (use WireGuard/LAN IP for security)")
    p.add_argument("--port", type=int, default=int(os.environ.get("A2A_PORT", "8090")), help="Listen port")
    p.add_argument("--name", default=os.environ.get("A2A_NAME", "Home-A2A-Worker"), help="Agent display name")
    p.add_argument("--runner", default=os.environ.get("A2A_RUNNER", "auto"), choices=["auto", "agy", "claude", "codex", "gemini", "custom"])
    p.add_argument("--custom-cmd", default=None, help="Custom command template with {prompt}, e.g. 'my-cli -p {prompt}'")
    p.add_argument("--extra-args", default=os.environ.get("A2A_EXTRA_ARGS", ""), help="Extra CLI flags appended to runner")
    p.add_argument("--cwd", default=os.environ.get("A2A_CWD", "~"), help="Default working directory")
    p.add_argument("--tasks-dir", default=os.environ.get("A2A_TASKS_DIR", "~/.cli2a2a/tasks"), help="Directory for task JSON files")
    p.add_argument("--proxy", default=None, help="Optional HTTP/HTTPS proxy URL (e.g. http://127.0.0.1:7897)")
    p.add_argument("--timeout", type=int, default=1800, help="Task timeout in seconds")
    p.add_argument("--board-url", default=None, help="Optional read-only dashboard report endpoint")
    p.add_argument("--board-token", default=None, help="Optional Bearer token for dashboard reporting")
    return p.parse_args()


def main():
    args = parse_args()
    state = A2AServerState(args)
    print(
        f"cli2a2a v{VERSION} listening on http://{state.host}:{state.port} "
        f"(default runner: {state.default_runner}, detected: {list(state.available_runners.keys())})",
        flush=True,
    )
    if state.board_url and state.board_token:
        def heartbeat():
            while True:
                state.report_to_board()
                time.sleep(60)
        threading.Thread(target=heartbeat, daemon=True).start()

    ThreadingHTTPServer((state.host, state.port), make_handler(state)).serve_forever()


if __name__ == "__main__":
    main()
