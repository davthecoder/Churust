# Stability

What Churust promises from 1.0.0, and what it does not.

## Semantic versioning

Within 1.x, a release does not break code that compiled and behaved as
documented against an earlier 1.x release. Breaking changes wait for 2.0.

Outside the promise:

- **`churust-lab`**, which stays on `0.x`.
- **HTTP/3** (the `http3` feature). It exposes `quinn` types and may break in a
  minor release.

A security fix may break behaviour in a minor release if correctness requires
it. The changelog says so.

## Dependencies in the public API

Some types in the API come from other crates. A new major version of one of
these in Churust would be a breaking change, so 1.x stays on:

| Crate | Version | Where it appears |
| --- | --- | --- |
| `tokio` | 1 | re-exported as `churust::tokio` |
| `http` | 1 | methods, headers, status codes |
| `bytes` | 1 | bodies |
| `serde`, `serde_json` | 1 | extractors and JSON |
| `async-trait` | 0.1 | implementing middleware and extractors |
| `futures-core` | 0.3 | streaming bodies |
| `tower-service`, `tower-layer` | 0.3 | the `tower` adapter |
| `tracing` | 0.1 | log levels |
| `minijinja` | 3 | templates |
| `redis` | 1 | `RedisStore` |

The crates still on `0.x` are the ecosystem's interfaces. If `minijinja` needs a
newer major for a security fix, that forces a Churust major.

## Supported versions

Only the latest release gets fixes. They ship forward as a new release, not as
patches to old ones. See
[SECURITY.md](https://github.com/davthecoder/Churust/blob/main/SECURITY.md).

## Minimum Rust version

The minimum Rust version is raised only in a minor release, never in a patch.

## Deprecation

A deprecated item carries `#[deprecated]` with its replacement, stays for at
least one minor release, and is removed only in a major.
