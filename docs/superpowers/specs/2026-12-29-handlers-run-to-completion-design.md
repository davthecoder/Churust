# Handlers run to completion

## Intent

A handler that has started must finish, whatever the client does. Today it is
dropped at its current `await` when the client disconnects or when
`request_timeout_ms` passes (measured on 0.6.0: started once, finished never).
A handler that charges a card and then records the charge can stop between the
two.

Release candidate 1.0.0 is on hold until the framework is judged safe.

## Approaches

| Approach | Trade-off | Decision |
|---|---|---|
| Every handler runs to completion | Behaviour change; one task per request | **Chosen** |
| Opt in per route | A payment route left unmarked is unsafe | Rejected |
| Each application spawns its own tasks | Safety depends on discipline | Rejected |

## Design

Applies to every listener: TCP, TLS, Unix and HTTP/3.

- **Execution.** The server runs each request on its own task and waits for it.
  A disconnect or a stream reset stops the waiting, not the task.
- **Timeout.** The client still gets `408` after `request_timeout_ms`. The
  handler keeps running. A `408` therefore does not mean nothing happened, and
  the documentation says so.
- **Request body.** Until the handler returns its response, the body must arrive
  within `request_timeout_ms`; after that, reading it fails. Without this, a
  client that never finishes its body would hold a handler for ever. A response
  returned in time lifts the limit, so a streaming response that reads the body
  (echo, proxy) is not cut. Once `408` is sent, reads fail for good, and on
  HTTP/1 it carries `Connection: close`. A body that failed to read stays failed.
- **Shutdown.** Graceful shutdown waits for running handlers, including those
  whose client has gone, within `shutdown_timeout_ms`. When the wait expires,
  the warning reports how many were still running. HTTP/3 has no graceful
  shutdown today and this change does not add one.
- **Total cap.** New setting `max_in_flight_requests`, default 25000. When that
  many handlers are running, a new request gets `503`.
- **Per-connection cap.** A connection never has more handlers running than
  `h2_max_concurrent_streams`, so opening and resetting streams cannot create
  unbounded work.
- **Unchanged.** A panic still answers `500`. A streaming response still stops
  when the client goes. WebSocket sessions are not affected. `App::process`
  still runs in the caller's future.
- **Test client.** Times out the same way as the server.
- **Tracing.** The task keeps the caller's current span.

## Known limit

A handler that never returns holds its place until the process exits. Handlers
must put a deadline on their own outgoing calls.

## Not in this change

No opt-out. No signal telling a handler its client has gone.

## Tests

Each fails today or guards a bound:

1. HTTP/1.1 disconnect mid-handler: the handler finishes.
2. HTTP/2 stream reset: the handler finishes.
3. HTTP/3 disconnect and timeout: the handler finishes.
4. Timeout: the client gets `408` and the handler finishes.
5. Shutdown waits for a handler whose client has gone.
6. Total cap reached: `503`.
7. Many reset streams on one connection: running handlers stay at the cap.
8. A panic in an abandoned handler does not stop the server.
9. A body that stalls past the timeout fails the read and frees the handler.

The benchmark comparison must stay within its limit.

## Release

A breaking behaviour change, so `0.7.0`, listed under `Changed` in the
changelog. Afterwards, a separate safety audit: slow request bodies, panics,
limits, paths and shutdown, each with a test.
