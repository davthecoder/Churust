# Security defaults

Churust aims to be **secure by default**. This page summarizes guarantees you
get without turning on optional features.

## Always on

| Control | Behavior |
| --- | --- |
| Security headers | Applied on every response, including transport-written `413` / `400` / `408` / `503` |
| Body size limits | `max_body_bytes` bounds every request |
| Request timeouts | Bound the client's wait and the reading of its body, not handler work: use `max_in_flight_requests` and deadlines on outgoing calls |
| Header-read timeouts | From **accept**, not only after protocol selection (slow-loris) |
| Header / path-depth caps | Limit parser work |
| Panic isolation | Panicking handler → `500` through the middleware and `on_error`, process keeps serving. Churust's log line omits the panic message; Rust's panic hook still prints it to stderr, so keep secrets out of it |
| Version banner | Not advertised |
| Path policy | Default `strict` refuses non-canonical paths |
| Host validation | A malformed `Host` or `:authority` → `400` on every transport |

## Cookies

Cookie helper defaults: **`HttpOnly`**, **`SameSite=Lax`**. Session cookies are
also **`Secure`** and expire after **24 hours**. Prefer signed sessions; use
Redis when revocation must be real.

## Secrets

Use `secure_compare` for token/password compares. Never use plain `==` on
secrets in production examples you copy forward.

## Auth

- Bearer / Basic / JWT behind `auth`  
- Basic **only over TLS**  
- `Principal<P>` so protected handlers cannot forget the check  

## CORS

Default builder is restrictive (no origins). Wildcard
`allow_any_origin_insecure` is explicit and uncomfortable on purpose.

## TLS / HTTP

- Opt-in rustls TLS  
- Ambiguous `Transfer-Encoding` + `Content-Length` refused  
- WebSocket frame/message caps when `ws` is enabled  
- Cross-origin [WebSocket handshakes](../plugins/websockets.md) refused  

## Static files

Traversal and symlink escape → 404. Missing root fails at startup.

## What security is not

Churust does not replace:

- Application authorization design  
- Secrets management  
- Dependency auditing (`cargo audit`)  
- Network policy / WAF  

See also [What is not supported](non-goals.md).
