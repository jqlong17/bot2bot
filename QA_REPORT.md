# cli2a2a v0.2.0 Quality Assurance Report

- **Date**: 2026-12-17
- **Target**: `cli2a2a` Rust `v0.2.0` (baseline commit `94ae890`)
- **Environment**: Linux x86_64, `rustc 1.93.1`, local isolated bind `127.0.0.1:18090`
- **Artifacts Verified**:
  1. GitHub Release `v0.2.0` binary: `cli2a2a-linux-x86_64.tar.gz` (1.2 MB compressed / 2.4 MB stripped ELF; `ldd` confirms only `libc.so.6` + `libgcc_s.so.1`, zero external runtime dependencies).
  2. Post-fix local Release binary: `cargo build --release --locked` (`target/release/cli2a2a`, 2.4 MB stripped ELF).

---

## 1. Executive Summary

End-to-end testing of the released `v0.2.0` binary on `127.0.0.1:18090` confirmed that the core A2A happy path (`agent-card.json`, `/health`, `/tasks`, `tasks/send` -> async completion -> `tasks/get`, `tasks/list`) worked reliably with zero crashes.

However, boundary and adversarial testing uncovered **8 real defects/edge-case flaws** (1 High, 6 Medium, 1 Low/Docs). All 8 have been fixed in `src/` and `README*.md`, unit test coverage was expanded from **2 to 13 tests** (`cargo test --locked`: 13/13 passed, 0 warnings), and full post-fix E2E regression tests passed 100%.

---

## 2. Findings & Fixes

| # | Severity | Issue Found in `v0.2.0` | Root Cause | Fix Applied |
| --- | --- | --- | --- | --- |
| 1 | **High** | **Task ID collision & empty/special-char lookup leak**: `tasks/send` with `id: "!!!"` wrote to `task.json`; subsequent `tasks/get` with `id: ""` or `id: "???"` returned HTTP `200` with task `"!!!"`. Distinct IDs like `foo/bar` and `foobar` also collided on disk. | `task_path()` stripped disallowed characters and defaulted empty results to `"task"`; `tasks/get` did not reject empty IDs or verify `record.id == task_id`. | Added strict `is_valid_task_id()` (`1..=64` ASCII `[A-Za-z0-9._-]`, no leading `.`, no `..`) for 1-to-1 filename mapping (`src/state.rs`). `tasks/send` rejects invalid IDs with `-32602`; `tasks/get` rejects empty IDs with `-32602`, returns `404 -32001` for invalid/missing IDs, and verifies `record.id == task_id`. |
| 2 | **Medium** | **GET endpoints broke with query strings**: `GET /health?check=1`, `GET /tasks?limit=5`, and `GET /.well-known/agent-card.json?v=1` all returned `404`. | `handle_request()` matched full `req.url()` literally without splitting off `?query`. | Split URL on `?` into `(path, query)` (`src/main.rs`) and added `limit` support (`1..=100`, default `20`) for both `GET /tasks?limit=N` and `POST /` `tasks/list`. |
| 3 | **Medium** | **`POST` ignored request path**: `POST /nonexistent` executed JSON-RPC methods and returned `200 OK`. | `if method == Method::Post` never checked `path == "/"`. | Enforced `path == "/"` for `POST` requests; other paths return `404 {"error": "not found"}` (`src/main.rs`). |
| 4 | **Medium** | **Non-standard JSON-RPC 2.0 validation**: Non-object JSON payloads (`[]`, `null`, `123`) returned `-32601 Method not found: ` instead of `-32600 Invalid Request`; non-object `params` fell through as `"Empty prompt"`; non-`2.0` `jsonrpc` was accepted; no request body size cap. | Missing structural validation on root JSON object, `jsonrpc`, `method`, `params`, `metadata`, and unbounded `read_to_string()`. | Validated root object, `jsonrpc == "2.0"`, non-empty string `method`, object-or-null `params`/`metadata` with proper `-32600`/`-32602` error codes, and capped POST body at 10 MiB (`413 Payload too large`) (`src/main.rs`). |
| 5 | **Medium** | **Unsupported runner accepted then failed asynchronously**: `metadata.runner: "invalid_xyz"` returned `200 working`, saved a junk task file, reported to dashboard, and later transitioned to `failed`. Invalid `--runner` at CLI startup also silently started listening. | Runner validation only happened inside the background worker thread in `build_command()`. | Extracted `runner::validate_runner()` (`src/runner.rs`) and enforced it upfront in both `ServerConfig::new()` (CLI fail-fast) and `tasks/send` (`400 -32602`) before persisting or spawning. |
| 6 | **Medium** | **Auto-ID sub-millisecond collision & `.tmp` write race**: Auto-generated IDs used `ts_millis % 10_000_000` (could collide in same millisecond or wrap every ~2.7h). `save_task()` wrote to fixed `<id>.tmp`, risking concurrent write clobbering. | No monotonic sequence counter for IDs or temp files. | Added `AtomicU64`-backed `generate_task_id()` (`task-<epoch_ms>-<seq>`) and per-write unique temp filenames (`.<id>.<pid>.<seq>.tmp`) with cleanup on error (`src/state.rs`). |
| 7 | **Medium** | **Stale `cwd` recorded on fallback & Unix PATH non-executable false positive**: Non-existent `metadata.cwd` fell back at runtime to `default_cwd`, but `TaskRecord.cwd` persisted the invalid path. On Unix, `find_in_path()` accepted non-executable files (`mode 0644`). | `cwd` resolution happened only inside `spawn_task()`; `find_in_path()` only checked `Path::is_file()`. | Added `ServerConfig::resolve_work_dir()` before creating `TaskRecord` so persisted `cwd` matches actual execution directory (`src/state.rs`), and added Unix executable-bit check (`mode & 0o111 != 0`) in `find_in_path()` (`src/runner.rs`). |
| 8 | **Low** | **`/health` `availableRunners` mismatch & README residual `cli2a2a.py` references**: When `--custom-cmd` was configured, `agent-card.json` listed `cli-custom` and `/health` set `defaultRunner: "custom"`, yet `availableRunners` omitted `"custom"`. `README.md` / `README.en.md` still mentioned `cli2a2a.py` in dashboard/security sections. | `/health` read `available_runners.keys()` directly; v0.1.0 Python filename remained in docs. | Added `ServerConfig::available_runner_names()` so `/health` includes `"custom"` when configured (`src/state.rs`, `src/main.rs`), and updated `cli2a2a.py` -> `cli2a2a` in `README.md` and `README.en.md`. |

---

## 3. End-to-End Verification Matrix (`127.0.0.1:18090`)

| Test Case | `v0.2.0` Release Result | Post-Fix Result |
| --- | --- | --- |
| `GET /.well-known/agent-card.json` & `/.well-known/agent.json` | PASS (`200`) | PASS (`200`, also with `?v=1`) |
| `GET /health` (+ `?check=1`) | PARTIAL (`404` on query; `"custom"` missing) | PASS (`200`, query ok, `availableRunners` consistent) |
| `GET /tasks` (+ `?limit=N`) | PARTIAL (`404` on `?limit=5`) | PASS (`200`, respects `limit`) |
| `GET /unknown` / `DELETE /tasks` | PASS (`404` / `405`) | PASS (`404` / `405`) |
| `POST /nonexistent` | FAIL (`200` executed RPC) | PASS (`404`) |
| `POST /` malformed JSON / empty body | PASS (`400 -32700`) | PASS (`400 -32700`) |
| `POST /` non-object JSON (`[]`, `null`, `123`) | FAIL (`400 -32601`) | PASS (`400 -32600 Invalid Request`) |
| `POST /` invalid `jsonrpc` (`"1.0"`) / non-object `params` | FAIL (accepted / wrong msg) | PASS (`400 -32600` / `400 -32602`) |
| `POST /` unknown method | PASS (`400 -32601`) | PASS (`400 -32601`) |
| `tasks/send` empty / whitespace prompt | PASS (`400 -32602`) | PASS (`400 -32602`) |
| `tasks/send` invalid `id` (`!!!`, `../evil`, `foo/bar`) | FAIL (`200`, mapped to `task.json` / collided) | PASS (`400 -32602`) |
| `tasks/send` unsupported `metadata.runner` | FAIL (`200 working` -> async `failed`) | PASS (`400 -32602`, no junk task file) |
| `tasks/get` missing/empty `id` (`""`) | FAIL (`200` returned wrong task from `task.json`) | PASS (`400 -32602`) |
| `tasks/get` path traversal / non-existent `id` | PASS (`404 -32001`) | PASS (`404 -32001`) |
| `tasks/send` -> `tasks/get` happy path + bad `cwd` fallback | PARTIAL (completed, but stored invalid `cwd`) | PASS (`completed`, stored resolved `cwd`) |
| 10x burst auto-generated IDs + `tasks/list` `limit` | PARTIAL (no `limit` param; ms collision risk) | PASS (10/10 unique, `limit` respected) |
| CLI startup `--runner invalid` / `--runner custom` (no template) | FAIL (started listening anyway) | PASS (fail-fast exit non-zero with clear error) |

---

## 4. Unit Tests (`cargo test --locked`)

Expanded from 2 to **13 unit tests** covering `runner`, `state`, and HTTP/JSON-RPC routing (`src/main.rs`):

```text
running 13 tests
test runner::tests::test_builtin_command_builders ... ok
test runner::tests::test_custom_runner_template ... ok
test runner::tests::test_find_in_path_requires_executable_bit ... ok
test runner::tests::test_split_simple_args_quotes ... ok
test runner::tests::test_validate_runner ... ok
test state::tests::test_available_runner_names_includes_custom ... ok
test state::tests::test_generate_task_id_unique ... ok
test state::tests::test_is_valid_task_id ... ok
test state::tests::test_resolve_work_dir_fallback ... ok
test state::tests::test_save_load_and_reject_invalid_ids ... ok
test tests::test_get_routes_and_query_strings ... ok
test tests::test_post_path_and_jsonrpc_validation ... ok
test tests::test_tasks_send_validation_and_get_list ... ok

test result: ok. 13 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

---

## 5. Banner Visual Upgrade Verification (`assets/banner.jpg`)

- **Specs**: 1344×756 (exact 16:9), JPEG, 430 KB, dark cyber-minimalist geek style.
- **Manual Visual Inspection Checklist**:
  - Wordmark & subtitle: `cli2a2a`, `Turn Any AI CLI into a Standard A2A Worker` — exact spelling, crisp rendering.
  - Feature badges: `Rust Single Binary ~1.8MB`, `Zero Dependencies`, `Linux · macOS · Windows` — exact spelling, high contrast.
  - Architecture diagram: `AUTO-DISCOVER` (`>_ agy`, `>_ claude`, `>_ codex`, `>_ gemini`) -> `A2A Protocol` (`Private LAN · WireGuard`) -> `Read-Only Board` — exact spelling, clean visual flow.
  - Privacy & security check: Zero private IPs, zero personal domains, zero secrets or watermarks.
