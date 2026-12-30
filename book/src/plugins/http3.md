# HTTP/3

<span class="feature-tag">feature: http3</span>

Implies `tls`.

## Enable

```toml
churust = { version = "0.7", features = ["http3"] }
```

## What you get

HTTP/3 over **QUIC** on its own listener. Use `advertise_http3` so responses can
emit the **`Alt-Svc`** header clients need in order to try h3.

## Serving

`App::start_with_http3` serves TCP on the configured address and HTTP/3 on the
one you give it, and both stop together:

```rust
use churust::{Call, Churust};

async fn run() -> std::io::Result<()> {
    let app = Churust::server()
        .tls("cert.pem", "key.pem")
        .advertise_http3(8443)
        .routing(|r| {
            r.get("/", |_c: Call| async { "hi" });
        })
        .build();
    let h3 = "0.0.0.0:8443".parse().unwrap();
    app.start_with_http3(h3, "cert.pem", "key.pem").await
}
```

| Entry point | Stops on |
| --- | --- |
| `App::start_with_http3` | Ctrl-C, SIGTERM |
| `App::start_with_http3_and_shutdown` | your future |
| `App::start_with_http3_config` | Ctrl-C, SIGTERM |
| `App::start_with_http3_config_and_shutdown` | your future |
| `http3::serve`, `http3::serve_with_config`, `Http3Server::serve` | Ctrl-C, SIGTERM |
| `http3::serve_with_shutdown`, `Http3Server::serve_with_shutdown` | your future |

`App::start` alone does **not** serve HTTP/3. Do not spawn `http3::serve` beside
it: when the TCP server returns, `main` ends and takes the HTTP/3 handlers with
it. There is no combined form of `run_sharded`.

## Shutdown

As on TCP: new connections are refused, open ones get GOAWAY, and the server
waits up to `shutdown_timeout_ms` for running handlers and for the peer to
acknowledge their responses.

A connection closing, for shutdown or for being idle, tells the client what is
safe to retry: the GOAWAY id is above every request the server took up, and a
request not yet handed to a handler is reset `H3_REQUEST_REJECTED`. So is one
whose headers time out. A request at or above the GOAWAY id was never
dispatched.

## TLS

The entry points that take certificate paths ask for no client certificate, and
**refuse** an app with a `tls_config`, which they would ignore.

For client certificates, or any other rustls setting, build the QUIC config with
`http3::server_config_from_rustls`. It offers only `h3`, applies the transport
bounds below, and turns session resumption off (a resumed session skips the
client verifier) unless the app has `allow_tls_resumption`. To serve TCP beside
it with the same verifier and one shutdown:

```rust
use churust::{http3, rustls, Call, Churust};
use std::sync::Arc;

async fn run(tls: rustls::ServerConfig) -> std::io::Result<()> {
    let tls = Arc::new(tls);
    let app = Churust::server()
        .tls_config(tls.clone())
        .advertise_http3(8443)
        .routing(|r| {
            r.get("/", |_c: Call| async { "hi" });
        })
        .build();
    let quic = http3::server_config_from_rustls(&app, tls)?;
    let h3 = "0.0.0.0:8443".parse().unwrap();
    app.start_with_http3_config(h3, quic).await
}
```

`Call::peer_certificates` is `None` over HTTP/3.

A `quinn::ServerConfig` you assemble yourself keeps rustls' session resumption,
so a returning client is **not** verified again. HTTP/3 never reads the app's
`tls_config`, and logs a warning when there is one.

## Signals

`App::start_with_http3`, `http3::serve`, `http3::serve_with_config` and
`Http3Server::serve` install process-wide SIGINT and SIGTERM handlers that stay
after they return. The `_with_shutdown` forms install none.

## Which `[server]` knobs apply

Enabling `http3` starts a second listener, and a setting that reached only the
TCP one would be a bound you believed you had. These all apply here:

| Key | On the HTTP/3 listener |
| --- | --- |
| `max_connections` | Concurrent QUIC connections |
| `max_tls_handshakes` | Concurrent QUIC handshakes; one held over 1 s is aborted if another is waiting |
| `tls_handshake_timeout_ms` | Handshake deadline, queue wait included |
| `keep_alive_ms` | A connection with no active request is closed (see below for `0`) |
| `header_read_timeout_ms` | A request whose headers do not finish is abandoned |
| `write_timeout_ms` | A response the peer stops taking is reset. The waits that end a connection stay bounded at `0`, by `keep_alive_ms` |
| `shutdown_timeout_ms` | How long shutdown waits |
| `h2_max_concurrent_streams` | Request streams, and running handlers, per connection (see below for `0`) |
| `max_in_flight_requests` | Handlers running at once, shared with TCP, then `503` |
| `h2_max_header_list_size` | h3 `max_field_section_size`; a header or trailer block longer than twice this, encoded, is refused from its declared length |
| `request_timeout_ms` | Body read plus handler, as one budget |
| `max_body_bytes` | Request body cap, tightened per route as on TCP |

## Memory a peer can hold

Memory is refused **before** a request reaches a handler and never taken back
after: a connection that has dispatched one request is not closed or reset to
make room. Only `write_timeout_ms`, `keep_alive_ms` and shutdown end it.

| Bound, per server | Size | When it is full |
| --- | --- | --- |
| Connections: 80 KiB each, two 32 KiB windows, 16 KiB per request stream, header bytes | 512 MiB | A connection that never dispatched is closed, oldest first (GOAWAY, `H3_REQUEST_REJECTED`); 128 MiB is kept for these, about 900 newcomers |
| of which connections that have dispatched | 384 MiB, half of it per peer address | The request is reset `H3_REQUEST_REJECTED`, and the longest-waiting idle one is closed with an ordinary GOAWAY |
| Response bytes not yet handed to QUIC | 256 MiB; per peer address 64 MiB, per connection 32 MiB | New requests are reset `H3_REQUEST_REJECTED`; the last quarter serves connections holding none |
| Windows widened to 1 MiB each way, for bodies and responses over 32 KiB | 64 connections, 128 MiB | Others stay at 32 KiB, which is slower |
| Packets for connections not yet accepted | 16 MiB | quinn drops them |

That is about **1 GiB**, and every client that has not been admitted is inside
it. So at most about 2,700 connections that have made a request stay open
(1,300 from one address, which matters behind a NAT), whatever
`max_connections` says.

**Not bounded by it:** a response is produced after its request was accepted, so
its size cannot be refused. It is counted whole when the handler returns and
sent whatever the count says. Requests already running can therefore take the
response total past 256 MiB by their number times the response size; each
connection runs at most `h2_max_concurrent_streams`, and the server at most
`max_in_flight_requests`. A response shared between requests is counted once
per request. Handshakes in progress (`max_tls_handshakes`) and connections
closing are on top for the moment they last. Admitted requests also hold their
headers, trailers, body (up to `max_body_bytes`) and whatever the handler
holds: **set `max_in_flight_requests` to what the machine can hold.**

The body streams to the pipeline as on TCP, so routing, authentication and the
in-flight cap answer before it has arrived. A body cut short, or not matching its
`Content-Length`, is an error to whoever reads it, never a shorter body; so is
data after trailers. `Content-Length` values that differ, or are not all digits,
are answered `400`. A
handler that ignores the body runs regardless.

Behaviour to know:

- **`keep_alive_ms = 0`** has no QUIC meaning — a connection multiplexes streams
  and cannot close after one response — so the listener keeps the default
  `75000` ms idle bound instead.
- **`h2_max_concurrent_streams = 0`** means "no limit" on HTTP/2 and cannot be
  translated: quinn allocates one slot per *advertised* stream when it builds a
  connection, so advertising a varint maximum is a four-quintillion-iteration
  loop triggered by the first packet from any peer. The listener keeps the
  default `200` instead. The cap on running handlers is still removed.
- A response body that fails or panics **resets** the stream.

As on TCP, a handler that has started runs to completion, even if its client
leaves or gets `408`. A request waiting for its connection's place does not
start if the client resets it first, or once its connection has closed. A client
that had already sent everything and then only stopped reading (`STOP_SENDING`)
cannot be seen, so its request still runs. A `408` therefore does not mean
nothing happened.

`serve` and `server_config_from_rustls` apply the transport bounds. The listener
sets both connection windows itself, so a `quinn::ServerConfig` you build keeps
only its first advertised receive window, which the figures above do not cover;
nor do they cover its stream counts and incoming buffers.

## Limits

WebSockets over HTTP/3 (RFC 9220 Extended CONNECT) are **not** implemented; the
`ws` feature uses the HTTP/1.1 upgrade handshake.

## API reference

- [docs.rs/churust-core](https://docs.rs/churust-core) `http3` module
