# Recipe: deployment

## Binary

```bash
cargo build --release -p my-api
# target/release/my-api
```

Pin features you actually need to keep compile times and attack surface small.

## Configuration in production

Prefer env over baking secrets into images:

```bash
export CHURUST_SERVER_HOST=0.0.0.0
export CHURUST_SERVER_PORT=8080
export CHURUST_SERVER_MAX_BODY_BYTES=2097152
./my-api
```

Or ship a `churust.toml` next to the binary and override with env/DSL as needed.
See [Configuration keys](../reference/config.md).

## Process model

| Concern | Suggestion |
| --- | --- |
| TLS | Terminate at reverse proxy **or** [in process](#tls-in-process) |
| Logs | [`tracing` subscriber](#observability) → stdout; ship to your aggregator |
| Health | A cheap `GET /health` or `/ready` route; see [health checks](#health-checks-and-proxies) |
| Graceful stop | SIGTERM or Ctrl-C closes the listeners, then drains; keep `shutdown_timeout_ms` (default 30 s) under the orchestrator's grace period (`docker stop` waits 10 s) |
| Connections | Tune the [limits](#limits-and-timeouts) for your traffic |

## TLS in process

Enable the `tls` feature and give the server a PEM certificate chain and key,
with `.tls("cert.pem", "key.pem")` or in `churust.toml`:

```toml
[tls]
cert = "/run/secrets/cert.pem"
key = "/run/secrets/key.pem"
```

The files are read at startup, so restart after renewing a certificate.

## Limits and timeouts

Each is a key under `[server]` and an environment variable:
`CHURUST_SERVER_` plus the key in capitals. `0` does not mean the same for every
key; see [Configuration keys](../reference/config.md).

| Key | Default | Bounds |
| --- | --- | --- |
| `max_body_bytes` | 1048576 | Request body |
| `max_headers` | 100 | Headers per request (HTTP/1) |
| `max_path_segments` | 64 | Path depth |
| `request_timeout_ms` | 30000 | One request |
| `header_read_timeout_ms` | 10000 | Waiting for the request head |
| `keep_alive_ms` | 75000 | Idle connection |
| `write_timeout_ms` | 30000 | A response the client is not reading |
| `max_connections` | 25000 | Concurrent connections |
| `max_in_flight_requests` | 25000 | Handlers running at once, then `503` |
| `backlog` | 1024 | Accept queue |
| `max_tls_handshakes` | 256 | Concurrent TLS handshakes |
| `tls_handshake_timeout_ms` | 10000 | TLS handshake, queueing included |
| `shutdown_timeout_ms` | 30000 | Drain on shutdown |
| `h2_max_header_list_size` | 16384 | HTTP/2 header block |
| `h2_max_concurrent_streams` | 200 | Streams per HTTP/2 connection |
| `ws_max_frame_bytes` | 1048576 | WebSocket frame |
| `ws_max_message_bytes` | 4194304 | WebSocket message |
| `ws_idle_timeout_ms` | 300000 | Silent WebSocket |

`h2_max_concurrent_streams` also caps the handlers one connection has running,
which a stream reset does not end. A request past that waits, and can get `408`
without ever starting. `0` lets one connection use the whole
`max_in_flight_requests` budget. A `503` for a full server means nothing ran; a
`408` or a reset may mean the handler ran.

A handler that has started runs to completion, whatever the client does. So a
`408` does not mean nothing happened: check before repeating a request that has
side effects. Put a deadline on the handler's outgoing calls (database, other
services), because one that never returns holds its place until the process
exits.

There are two exceptions to running to completion, so payment work needs
idempotency keys or a durable record:

- A handler still running after `shutdown_timeout_ms` is cut when the runtime
  ends. The default equals that of `request_timeout_ms`; set it above your
  longest handler.
- HTTP/3 has no graceful shutdown, so a deploy can cut a handler there. Do not
  serve payment routes over HTTP/3 yet.

`host` (`127.0.0.1`), `port` (`8080`) and `path_policy` (`strict`) complete the
section. Keep `max_connections` below the process file descriptor limit.

## Health checks and proxies

A full server answers `503`, which suits a readiness check and not a liveness
one: restarting a busy process cuts its handlers. Serve liveness from a separate
small `App` on its own port (not a clone, since clones share the cap).
Rate-limit slow routes, so that they cannot take every place.

Behind a proxy that speaks HTTP/2 to the server, many clients share one
connection. Abandoned requests use up that connection's
`h2_max_concurrent_streams` places until their handlers end, and after a client
reset an unread body can stall other uploads on it. Raise the cap, or use
HTTP/1.1 between the proxy and the server.

## A known limit: floods of stalled TLS handshakes

A connection takes one of `max_tls_handshakes` slots once its whole
`ClientHello` has arrived. When all are taken and another connection is waiting,
a handshake that has held its slot for over a second is aborted. Peers that send
a `ClientHello` and stall, faster than `max_tls_handshakes` per second, can
still keep new TLS clients queued until they are dropped. Memory stays bounded
and the server recovers when the flood stops. On a public address, put a load
balancer or reverse proxy that limits connections per source in front.

## Observability

```rust,ignore
use churust::logging::CallLogging;

tracing_subscriber::fmt::init();
Churust::server().install(CallLogging::new());
```

`CallLogging` (feature `logging`) logs one event per request, and sends an
`x-request-id` header with each response. Handlers read the same id with the
`RequestId` extractor, which also carries the trace id of an inbound W3C
`traceparent`. Add `tracing-subscriber` to your own dependencies.

## Reverse proxy sketch (nginx)

```nginx
location / {
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    # WebSockets:
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
}
```

If you rate-limit by peer address **behind** a proxy, key on a trusted
forwarded client IP header instead of the proxy’s address — use
`RateLimit::by(...)`.

## Containers

```dockerfile
FROM rust:1-trixie AS build
# The image can trail a new Rust release, so name the toolchain you need.
RUN rustup default 1.101.0
WORKDIR /app
COPY . .
RUN cargo build --release -p my-api

FROM gcr.io/distroless/cc-debian13
COPY --from=build /app/target/release/my-api /my-api
ENV CHURUST_SERVER_HOST=0.0.0.0
ENV CHURUST_SERVER_PORT=8080
EXPOSE 8080
CMD ["/my-api"]
```

Adjust the runtime image for your glibc/musl and TLS needs.

## Checklist

- [ ] Features limited to production needs  
- [ ] Body/timeout/connection caps set consciously  
- [ ] CORS origins are explicit  
- [ ] Secrets via env or secret manager  
- [ ] Security headers left on (see [Security defaults](../reference/security.md))  
- [ ] Health/readiness probes  
- [ ] Load test with realistic keep-alive and payload sizes  
