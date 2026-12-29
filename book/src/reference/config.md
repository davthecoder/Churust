# Configuration keys

## Loading

```rust
Churust::from_config() // defaults < churust.toml < env < later DSL
```

Environment variables use the `CHURUST_` prefix with nested keys separated by
`_`. Example: `CHURUST_SERVER_PORT=9090`. A value that does not parse stops startup;
an empty one counts as unset.

## `[server]`

| Key | Example | Meaning |
| --- | --- | --- |
| `host` | `"0.0.0.0"` | Bind address |
| `port` | `8080` | Port |
| `max_body_bytes` | `1048576` | Max request body size |
| `request_timeout_ms` | `30000` | Then `408`; a started handler still runs to completion. `0` disables |
| `keep_alive_ms` | `75000` | Idle keep-alive; `0` answers and closes |
| `write_timeout_ms` | `30000` | Close a connection whose writes make no progress this long; `0` disables. HTTP/1 and HTTP/2 sockets only |
| `max_connections` | `25000` | Concurrent connections; `0` unlimited |
| `max_in_flight_requests` | `25000` | Handlers running at once, then `503`; `0` unlimited |
| `max_tls_handshakes` | `256` | Concurrent TLS handshakes (QUIC included) |
| `tls_handshake_timeout_ms` | `10000` | Handshake deadline, the wait for the `ClientHello` and for a slot included |
| `shutdown_timeout_ms` | `30000` | Bounded drain on shutdown |
| `path_policy` | `"strict"` | `strict` \| `redirect` \| `collapse` |

Header-read timeouts cover a connection from accept time, so a peer that
connects and stays silent is still bounded (slow-loris protection). It does not
apply to HTTP/3 — see [HTTP/3](../plugins/http3.md) for why, and for what bounds
that transport instead.

### Which transports a knob reaches

One setting should mean one thing on every transport this server speaks, so
unless noted below a `[server]` key applies to HTTP/1.1, HTTP/2 and HTTP/3 alike.
Two deliberate differences are worth knowing:

- **`keep_alive_ms = 0`** means "answer and close". HTTP/1.1 closes after the
  response and HTTP/2 closes once nothing is in flight. A QUIC connection
  multiplexes streams and cannot be closed after a single response, so there is
  nothing for the setting to mean there — the HTTP/3 listener keeps the default
  `75000` ms idle bound rather than never expiring, which would leave a
  connection holding a `max_connections` permit for good.
- **`h2_max_concurrent_streams`** is named for HTTP/2 and also caps concurrent
  request streams per HTTP/3 connection, and on every transport the handlers one
  connection has running. `0` removes the handler cap everywhere, but the stream
  limit only on HTTP/2: QUIC allocates against whatever cap is advertised, so
  HTTP/3 keeps the default.

An HTTP/3 request body is collected before the request is dispatched, where the
TCP path streams it to the handler. That is what lets a body truncated mid-flight
be refused *without the handler running* on a fragment, and the cost is one
`max_body_bytes` per request. Bodies still being collected are bounded by
`max_body_bytes × h2_max_concurrent_streams × max_connections`. A handler can
keep its body after its connection has ended, so bodies held by handlers are
bounded by `max_in_flight_requests × max_body_bytes` (unbounded if
`max_in_flight_requests` is `0`).

## `[tls]`

Requires the `tls` feature.

| Key | Meaning |
| --- | --- |
| `cert` | Path to certificate PEM |
| `key` | Path to private key PEM |

## Strictness

A missing file means defaults. A file that cannot be read or parsed stops
startup, and so does an unknown table or key: keep your application's own
settings in another file.

## Example file

```toml
[server]
host = "0.0.0.0"
port = 8080
max_body_bytes = 1048576
request_timeout_ms = 30000
keep_alive_ms = 75000
write_timeout_ms = 30000
max_connections = 25000
max_in_flight_requests = 25000
max_tls_handshakes = 256
tls_handshake_timeout_ms = 10000
shutdown_timeout_ms = 30000
path_policy = "strict"

[tls]
cert = "cert.pem"
key  = "key.pem"
```

Additional knobs (HTTP/2 limits, multi-bind, Unix sockets, backlog) may be
available on the builder — see [docs.rs/churust-core](https://docs.rs/churust-core)
and [State & configuration](../fundamentals/state-config.md).
