# Handlers Run to Completion Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A handler that has started always finishes, within bounded resources.

**Architecture:** Each request runs on its own task, which the connection waits for and may stop waiting for. The task owns its concurrency permits and its share of the shutdown drain.

**Tech Stack:** Rust 1.101.0, tokio, hyper, h3.

**Spec:** `docs/superpowers/specs/2026-12-29-handlers-run-to-completion-design.md`

## Global Constraints

- `max_in_flight_requests` defaults to 25000; `0` means unlimited. Full: `503`.
- A connection runs at most `h2_max_concurrent_streams` handlers; `0` means unlimited.
- Timeout answers `408`; the handler keeps running; body reads fail after the deadline.
- No opt-out. No disconnect signal. `App::process` is unchanged.
- No new dependency.
- `cargo fmt`, `clippy -D warnings` (`RUSTFLAGS="-D warnings"`) and every CI test command in `.github/workflows/ci.yml` pass.
- The maintainer makes all commits. "Checkpoint" means: leave the tree passing and do not run git.

## Review Focus

1. A client leaves half way through an upload: the handler's read is an error, never a shorter successful body.
2. A client stalls its body until the deadline: the handler's read fails and its permit is freed.
3. Requests waiting on the per-connection cap are reset: their handlers never start.
4. A handler never returns and `shutdown_timeout_ms` is set: shutdown still ends.
5. A log line inside a handler keeps the fields of the caller's span.

---

### Task 1: Run each request on its own task (HTTP/1, HTTP/2, Unix)

**Files:**
- Create: `churust-core/src/run.rs`, `churust-core/tests/run_to_completion.rs`
- Modify: `churust-core/src/lib.rs`, `churust-core/src/engine.rs` (`respond`), `churust-core/src/test.rs` (`TestRequest::send`)

**Interfaces:**
- Produces: `pub(crate) async fn run<F, H>(process: F, deadline: Option<tokio::time::Instant>, hold: H) -> Option<Response>` where `F: Future<Output = Response> + Send + 'static`, `H: Send + 'static`. `None` means the deadline passed. `hold` is dropped when the handler ends, not when the caller stops waiting.

- [ ] **Step 1: Write the failing tests**

A helper `serve(timeout_ms, routes)` in the style of `tests/timeout.rs`. The handler counts `STARTED`, sleeps 500 ms, counts `FINISHED` (per-test `Arc<AtomicUsize>`, not statics).

| Test | Action | Assert |
|---|---|---|
| `a_disconnected_http1_handler_finishes` | send POST, drop the socket after 100 ms | `finished == 1` |
| `a_reset_http2_handler_finishes` | `h2` client, `send_reset(Reason::CANCEL)` | `finished == 1` |
| `a_timed_out_handler_finishes` | `request_timeout_ms(100)` | status line `408`, then `finished == 1` |
| `a_panic_after_disconnect_leaves_the_server_up` | handler panics after the client left | next request answers `200` |
| `a_half_sent_body_is_an_error` | `Content-Length: 10`, send 3 bytes, drop | handler saw `Err` |
| `a_stalled_body_fails_at_the_deadline` | `request_timeout_ms(200)`, send 3 of 10 bytes, stay open | handler saw `Err` within 1 s |
| `the_handler_keeps_the_callers_span` | handler records `tracing::Span::current().id()` | equals the id the pipeline saw before the spawn |

- [ ] **Step 2:** `cargo test -p churust-core --test run_to_completion`. Expected: disconnect, reset and timeout tests FAIL with `finished == 0`.
- [ ] **Step 3:** Implement `run` with `tokio::spawn` of `process.instrument(Span::current())`, `hold` moved into the task, `timeout_at` on the `JoinHandle`. A `JoinError` answers `500`.
- [ ] **Step 4:** In `respond`, call `run` in place of the pinned `timeout`; box the process future. Make the body stream yield `Error` with `408` once `deadline` passes. Update the comment about pinning, which no longer describes the code.
- [ ] **Step 5:** `TestRequest::send` uses `run`, so it times out like the server.
- [ ] **Step 6:** `cargo test -p churust-core --all-features`. Expected: PASS. Checkpoint.

### Task 2: Caps

**Files:**
- Modify: `churust-core/src/config.rs` (field, default, `CHURUST_SERVER_MAX_IN_FLIGHT_REQUESTS`), `churust-core/src/app.rs` (field, default, builder, `from_config` copy), `churust-core/src/engine.rs` (`AcceptLimits`, `serve_stream`, `respond`)
- Test: `churust-core/tests/run_to_completion.rs`, the env test beside `CHURUST_SERVER_MAX_CONNECTIONS`

**Interfaces:**
- Produces: `AppBuilder::max_in_flight_requests(self, n: usize) -> Self` (with a doc example, as its neighbours have); `ServerConfig::max_in_flight_requests: usize`; `AcceptLimits::requests: Option<Arc<Semaphore>>`, one for the process.
- Consumes: `run`, whose `hold` now carries both `Option<OwnedSemaphorePermit>`.

- [ ] **Step 1: Write the failing tests**

| Test | Setup | Assert |
|---|---|---|
| `a_full_server_answers_503` | cap 1, one slow request running | second gets `503` with `x-content-type-options: nosniff` |
| `an_abandoned_handler_still_counts` | cap 1, first client disconnects | second gets `503` until the first ends, then `200` |
| `reset_streams_do_not_exceed_the_connection_cap` | `h2_max_concurrent_streams(2)`, 20 streams each reset at once | peak concurrent handlers `<= 2` |
| `a_request_reset_while_waiting_never_starts` | cap 1 per connection, reset the second | `started == 1` |
| `zero_means_unlimited` | cap 0, 3 concurrent | all `200` |
| env | `CHURUST_SERVER_MAX_IN_FLIGHT_REQUESTS=7` | field is `7` |

- [ ] **Step 2:** Run them. Expected: compile failure, `max_in_flight_requests` not found.
- [ ] **Step 3:** Per connection: a semaphore created in `serve_stream`, awaited before spawning and inside the deadline. Total: `try_acquire_owned`, refusal is `503`.
- [ ] **Step 4:** Run the tests and `cargo test -p churust-core --all-features`. Expected: PASS. Checkpoint.

### Task 3: Shutdown waits for abandoned handlers

**Files:**
- Modify: `churust-core/src/engine.rs` (`Drain`, `DrainToken`, `tracing_drain_timeout`)
- Test: `churust-core/tests/run_to_completion.rs`

**Interfaces:**
- Produces: `DrainToken::tracker(&self) -> Tracker`, held in `run`'s `hold`; it clones the drain's sender and counts in a shared `Arc<AtomicUsize>` that `Drain::wait` reports as `running`.

- [ ] **Step 1: Write the failing tests**

| Test | Assert |
|---|---|
| `shutdown_waits_for_a_handler_whose_client_left` | when `start_on` returns, `finished == 1` |
| `shutdown_does_not_wait_past_its_timeout` | `shutdown_timeout_ms(200)`, handler sleeps 60 s: returns within 2 s |

- [ ] **Step 2:** Run. Expected: the first FAILS with `finished == 0`.
- [ ] **Step 3:** Implement, covering the four `Drain::new` users.
- [ ] **Step 4:** `cargo test -p churust-core --all-features`, which includes `graceful_drain`, `sigterm`, `sharded` and `ws_drain`. Expected: PASS. Checkpoint.

### Task 4: HTTP/3

**Files:**
- Modify: `churust-core/src/http3.rs` (`accept_loop`, `serve_connection`, `serve_request`)
- Test: `churust-core/tests/http3.rs`

**Interfaces:**
- Consumes: `run`, both caps.

- [ ] **Step 1: Write the failing tests:** `a_timed_out_h3_handler_finishes` (status `408`, then `finished == 1`), `a_disconnected_h3_handler_finishes`, `a_full_h3_server_answers_503`.
- [ ] **Step 2:** Run with `--features http3`. Expected: timeout and `503` FAIL; disconnect passes already, keep it as a guard.
- [ ] **Step 3:** Use `run`; one total semaphore per `accept_loop`, one per connection.
- [ ] **Step 4:** `cargo test -p churust-core --all-features`. Expected: PASS. Checkpoint.

### Task 5: Documentation and verification

**Files:**
- Modify: `CHANGELOG.md` (`Changed`, marked **Breaking**), the `request_timeout_ms` docs in `app.rs` and `config.rs`, `book/src/recipes/deployment.md`, `book/src/reference/` configuration table if it lists server keys, `examples/api/src/main.rs` (show the new setting)

- [ ] **Step 1:** Document: a `408` does not mean nothing happened; put a deadline on outgoing calls; the new setting and its `503`; HTTP/3 has no graceful shutdown.
- [ ] **Step 2:** Run every command in `.github/workflows/ci.yml`, `cargo deny check`, `bash .github/scripts/h2spec.sh`, `mdbook build book`. Expected: all pass, no warning.
- [ ] **Step 3:** Compare the benchmarks with `main` as `.github/workflows/bench.yml` does. Expected: no move past 20%. If one does, stop and report it.
- [ ] **Step 4:** Checkpoint. Report to the maintainer; the `0.7.0` release is a separate step.
