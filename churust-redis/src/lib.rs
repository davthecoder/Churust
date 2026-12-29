//! Redis-backed sessions for the [Churust] web framework.
//!
//! [`RedisStore`] implements [`SessionStore`], so it drops into
//! [`Sessions::with_store`]:
//!
//! ```no_run
//! use churust_core::{Churust, Sessions};
//! use churust_redis::RedisStore;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let store = RedisStore::connect("redis://127.0.0.1/").await?;
//! let app = Churust::server()
//!     .install(Sessions::with_store(store.ttl(3600)))
//!     .build();
//! # let _ = app;
//! # Ok(())
//! # }
//! ```
//!
//! # What this buys over the cookie store
//!
//! Revocation, and room. [`CookieStore`](churust_core::CookieStore) keeps the
//! whole session in the visitor's cookie: it travels on every request, it is
//! readable by whoever holds it, and a copy taken before logout stays valid
//! until its signed deadline because nothing server-side records that it was
//! withdrawn. Here the cookie carries only an opaque identifier, the contents
//! live in Redis, and logging out deletes the record, so a stolen cookie stops
//! working the moment its owner signs out.
//!
//! That promise is only worth having if a broken one is audible, so a delete
//! that does not reach Redis fails the request instead of returning a farewell
//! page over a session that is still alive.
//!
//! The cost is an ordinary one: a network round trip per request that touches
//! the session, and a Redis to keep running.
//!
//! # Session identifiers
//!
//! 256 bits from the operating system's CSPRNG, base64url encoded. A session id
//! is a bearer credential for the whole account, so it is generated the same
//! way a token would be, and identifiers that do not match that shape are
//! refused on load without a round trip rather than passed through into a key.
//!
//! [Churust]: churust_core::Churust
//! [`Sessions::with_store`]: churust_core::Sessions::with_store

#![deny(missing_docs)]

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use churust_core::{Error, SessionStore, SESSION_ID_KEY};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Bytes of entropy in a session identifier.
const ID_BYTES: usize = 32;
/// Encoded length of `ID_BYTES` in base64url without padding.
const ID_CHARS: usize = 43;
/// How long a session lives without being written, in seconds.
const DEFAULT_TTL: u64 = 24 * 60 * 60;
/// What every key is prefixed with, so a shared Redis stays legible.
const DEFAULT_PREFIX: &str = "churust:session:";

/// Set by `load` to the identifier it read. `Session::rotate` removes
/// [`SESSION_ID_KEY`] but not this, which is how `store` tells a loaded session
/// from a new one that merely arrived with a stale cookie. Never written out.
const LOADED_KEY: &str = "__churust_redis_loaded";
/// How long a rotated identifier points at its successor, in seconds. Long
/// enough for a request already in flight, short so that an identifier planted
/// by an attacker is useless to them soon after the victim signs in.
const FORWARD_TTL: u64 = 60;

/// Delete `KEYS[1]` and, if it was there, leave `KEYS[2]` naming `ARGV[1]`.
const RETIRE: &str = "if redis.call('DEL', KEYS[1]) == 0 then return 0 end
redis.call('SET', KEYS[2], ARGV[1], 'EX', ARGV[2])
return 1";

/// Delete `KEYS[1]`, or whatever it was rotated into, following `KEYS[2]`.
/// `ARGV[1]` and `ARGV[2]` prefix a session key and a forwarding key.
const REVOKE: &str = "if redis.call('DEL', KEYS[1]) == 1 then return 1 end
local pointer = KEYS[2]
for _ = 1, 8 do
  local successor = redis.call('GET', pointer)
  if not successor then break end
  if redis.call('DEL', ARGV[1] .. successor) == 1 then return 1 end
  pointer = ARGV[2] .. successor
end
return 0";

/// The key/value operations a session store needs.
///
/// Private on purpose: it exists so the store's own logic can be tested without
/// a running server, not as an extension point. A different backing store
/// should implement [`SessionStore`] directly.
#[async_trait]
trait Backend: Send + Sync + 'static {
    async fn get(&self, key: &str) -> Option<String>;
    async fn set(&self, key: &str, value: &str, ttl: u64);
    /// Write only if the key still exists. `false` means nothing was written.
    async fn replace(&self, key: &str, value: &str, ttl: u64) -> bool;
    async fn touch(&self, key: &str, ttl: u64);
    /// Atomically delete `key` for a rotation and record its successor.
    ///
    /// `Some(true)` if this call removed the key, `Some(false)` if it was
    /// already absent, `None` if the command did not get through, which the
    /// store must not mistake for a revocation.
    async fn retire(&self, key: &str, forward: &str, successor: &str) -> Option<bool>;
    /// Atomically delete the session `id`, or the one it was rotated into.
    /// `None` as for [`Backend::retire`].
    async fn revoke(&self, prefix: &str, id: &str) -> Option<()>;
}

/// A [`SessionStore`] that keeps session contents in Redis.
#[derive(Clone)]
pub struct RedisStore {
    backend: Arc<dyn Backend>,
    prefix: String,
    ttl: u64,
    sliding: bool,
}

impl std::fmt::Debug for RedisStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedisStore")
            .field("prefix", &self.prefix)
            .field("ttl", &self.ttl)
            .field("sliding", &self.sliding)
            .finish_non_exhaustive()
    }
}

impl RedisStore {
    /// Connect to `url` (for example `redis://127.0.0.1/`).
    ///
    /// The connection is established now and then multiplexed: one socket
    /// carries every session operation concurrently. If it drops, the next
    /// operation reconnects.
    ///
    /// # Errors
    ///
    /// If the URL does not parse or the first connection cannot be made.
    /// Connecting at startup rather than lazily is deliberate: a typo in the
    /// URL should stop the boot, not surface later as everybody being logged
    /// out.
    pub async fn connect(url: &str) -> Result<Self, redis::RedisError> {
        let client = redis::Client::open(url)?;
        // Prove the endpoint answers before returning a store that claims to
        // work, then keep the connection for the first request to use.
        let connection = client.get_multiplexed_async_connection().await?;
        Ok(Self::from_backend(RedisBackend {
            client,
            connection: tokio::sync::Mutex::new(Some(connection)),
        }))
    }

    /// Use an already-configured client.
    ///
    /// Reach for this when the connection needs settings `connect` does not
    /// expose. No connection is made until the first request touches a session.
    pub fn from_client(client: redis::Client) -> Self {
        Self::from_backend(RedisBackend {
            client,
            connection: tokio::sync::Mutex::new(None),
        })
    }

    fn from_backend(backend: impl Backend) -> Self {
        Self {
            backend: Arc::new(backend),
            prefix: DEFAULT_PREFIX.to_string(),
            ttl: DEFAULT_TTL,
            sliding: true,
        }
    }

    /// Expire a session `secs` after it was last touched (default 24 hours).
    ///
    /// # Panics
    ///
    /// If `secs` is zero, which would delete every session as it was written.
    pub fn ttl(mut self, secs: u64) -> Self {
        assert!(secs > 0, "session ttl must be at least one second");
        self.ttl = secs;
        self
    }

    /// Prefix every Redis key (default `churust:session:`).
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into();
        self
    }

    /// Whether reading a session extends its expiry (default `true`).
    ///
    /// Sliding keeps an active visitor signed in without writing the session on
    /// every request, at the cost of one `EXPIRE` per read. Turn it off for an
    /// absolute lifetime, where a session ends a fixed time after it started no
    /// matter how busy the visitor is.
    pub fn sliding(mut self, yes: bool) -> Self {
        self.sliding = yes;
        self
    }

    fn key(&self, id: &str) -> String {
        format!("{}{}", self.prefix, id)
    }
}

/// Where a rotated identifier names its successor. An identifier cannot
/// contain `:`, so this never collides with a session key.
fn forward_key(prefix: &str, id: &str) -> String {
    format!("{prefix}moved:{id}")
}

/// A fresh session identifier: 256 bits of OS entropy, base64url encoded.
///
/// # Panics
///
/// If the operating system cannot supply randomness. There is no safe fallback:
/// a predictable session id is a hijacked account, and continuing with a weak
/// one would be worse than not starting.
fn new_id() -> String {
    let mut bytes = [0u8; ID_BYTES];
    getrandom::fill(&mut bytes).expect("the OS must be able to supply randomness for a session id");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Whether `raw` has the shape this store issues.
///
/// Checked before the key is built so a hostile cookie cannot smuggle a colon,
/// a newline or a glob into a Redis key, and so junk costs no round trip.
fn is_well_formed(raw: &str) -> bool {
    raw.len() == ID_CHARS
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[async_trait]
impl SessionStore for RedisStore {
    async fn load(&self, raw: &str) -> Option<BTreeMap<String, String>> {
        if !is_well_formed(raw) {
            return None;
        }
        let key = self.key(raw);
        let stored = self.backend.get(&key).await?;
        let mut data: BTreeMap<String, String> = serde_json::from_str(&stored).ok()?;

        if self.sliding {
            self.backend.touch(&key, self.ttl).await;
        }

        // Put the identifier back so `store` knows which record it is
        // replacing, and so `Session::rotate` has something to remove.
        data.insert(SESSION_ID_KEY.to_string(), raw.to_string());
        data.insert(LOADED_KEY.to_string(), raw.to_string());
        Some(data)
    }

    async fn store(
        &self,
        data: &BTreeMap<String, String>,
        previous: Option<&str>,
    ) -> Result<Option<String>, Error> {
        // An emptied session is a logout. Delete the record rather than writing
        // an empty one: the point of a server-side store is that the withdrawal
        // is real, not advisory.
        if data.keys().all(|k| k == LOADED_KEY) {
            if let Some(old) = previous.filter(|raw| is_well_formed(raw)) {
                if self.backend.revoke(&self.prefix, old).await.is_none() {
                    return Err(revocation_failed());
                }
            }
            return Ok(None);
        }

        let carried = data.get(SESSION_ID_KEY).filter(|id| is_well_formed(id));
        let id = carried.cloned().unwrap_or_else(new_id);

        // The identifier is the key; storing it in the value as well would be
        // one more thing that can disagree with itself.
        let mut payload = data.clone();
        payload.remove(SESSION_ID_KEY);
        payload.remove(LOADED_KEY);
        let Ok(encoded) = serde_json::to_string(&payload) else {
            return Ok(None);
        };

        // A failed write is deliberately not an error: the visitor signs in
        // again, which is the degradation this store promises when Redis is
        // unwell. Only a failed *withdrawal* is worth a response, because that
        // one leaves a credential alive that somebody asked to have killed.
        let key = self.key(&id);
        if carried.is_some() {
            // An existing record is only ever updated, never recreated: if it
            // has gone, another request logged this visitor out (or it expired)
            // while this one was running, and writing would undo that.
            if !self.backend.replace(&key, &encoded, self.ttl).await {
                return Ok(None);
            }
        } else {
            self.backend.set(&key, &encoded, self.ttl).await;
        }

        // A rotated session (`Session::rotate`, which `Identity::login` calls)
        // arrives without its identifier, so a new one was just minted above.
        // The record it came from is withdrawn here, which is what stops a
        // planted session id from surviving a privilege change.
        if let Some(old) = previous.filter(|raw| is_well_formed(raw) && *raw != id) {
            // Same reasoning as the logout above, and the same consequence if
            // it is ignored: the planted identifier keeps resolving, so the
            // fixation defence this delete *is* did not happen. Better to fail
            // the privilege change than to complete it and leave the attacker
            // holding a session the victim's browser has already moved on from.
            let forward = forward_key(&self.prefix, old);
            let retired = self.backend.retire(&self.key(old), &forward, &id).await;
            let Some(removed) = retired else {
                return Err(revocation_failed());
            };
            // A loaded record that is no longer there was logged out (or
            // expired) while this request ran. Writing its contents under the
            // new identifier would undo that. `DEL` is atomic, so of two racing
            // requests only one sees the record. A retried `DEL` whose first
            // reply was lost also lands here, which fails closed.
            if !removed && data.get(LOADED_KEY).map(String::as_str) == Some(old) {
                // Best effort: nobody has been told this identifier yet.
                let _ = self.backend.revoke(&self.prefix, &id).await;
                return Ok(None);
            }
        }
        Ok(Some(id))
    }
}

/// The error a caller sees when a session could not be withdrawn.
///
/// Deliberately says nothing about Redis. The message is the response body, and
/// which backing store an application uses, or that it is having a bad day, is
/// not the visitor's business; what they need to know is that they are still
/// signed in and should try again.
fn revocation_failed() -> Error {
    Error::internal("the session could not be ended; please try again")
}

/// The real backend: one multiplexed connection, reconnected on failure.
struct RedisBackend {
    client: redis::Client,
    /// `None` until the first successful connection, and set back to `None`
    /// whenever an operation fails so the next one redials.
    connection: tokio::sync::Mutex<Option<redis::aio::MultiplexedConnection>>,
}

impl RedisBackend {
    /// Run `cmd`, reconnecting once if the cached connection has gone away.
    ///
    /// Redis being down must not take the application with it: a session that
    /// cannot be read is an anonymous visitor, and a session that cannot be
    /// written is a visitor who has to sign in again. Both are worse than
    /// working and much better than a 500 on every route.
    ///
    /// A delete is the exception, and it is why [`Backend::del`] reports its
    /// outcome while the others do not. Degrading a read or a write costs the
    /// visitor a sign-in; degrading a delete hands an attacker the session the
    /// visitor was trying to destroy, so that one is raised rather than
    /// shrugged off.
    async fn run<T: redis::FromRedisValue>(&self, cmd: &redis::Cmd) -> Option<T> {
        for attempt in 0..2 {
            let mut conn = self.connection().await?;

            match cmd.query_async::<T>(&mut conn).await {
                Ok(value) => return Some(value),
                Err(_) if attempt == 0 => {
                    // Drop the connection so the retry dials a new one.
                    *self.connection.lock().await = None;
                }
                Err(_) => return None,
            }
        }
        None
    }

    /// The shared connection, dialling one if there is not one yet.
    ///
    /// The dial happens with the mutex *released*. Holding it across
    /// `get_multiplexed_async_connection` is what made an unreachable Redis take
    /// the application down with it after all: every session operation in the
    /// process queued behind one in-progress dial, so throughput collapsed to one
    /// operation per dial attempt — and a dial to a host that blackholes packets
    /// rather than refusing them takes as long as the OS says it does. The
    /// comment on the round trip below already knew the lock must not span an
    /// await; the dial was inside it.
    ///
    /// Racing dials are the deliberate trade. Several tasks arriving at a cold
    /// cache will each dial, and the first to finish is the one everybody keeps —
    /// the losers drop theirs. That costs a few extra sockets exactly once,
    /// against serialising every session operation for as long as Redis is
    /// unwell, which is the failure this exists to avoid.
    async fn connection(&self) -> Option<redis::aio::MultiplexedConnection> {
        // Cloning the multiplexed connection is how concurrent commands share
        // the socket, so the lock is only ever held for the clone.
        if let Some(conn) = self.connection.lock().await.as_ref().cloned() {
            return Some(conn);
        }

        let fresh = self.client.get_multiplexed_async_connection().await.ok()?;

        let mut guard = self.connection.lock().await;
        match guard.as_ref() {
            // Someone else got there first. Keep theirs, so the process still
            // converges on one shared socket.
            Some(existing) => Some(existing.clone()),
            None => {
                *guard = Some(fresh.clone());
                Some(fresh)
            }
        }
    }
}

#[async_trait]
impl Backend for RedisBackend {
    async fn get(&self, key: &str) -> Option<String> {
        self.run::<Option<String>>(redis::cmd("GET").arg(key))
            .await
            .flatten()
    }

    async fn set(&self, key: &str, value: &str, ttl: u64) {
        // SET with EX rather than SET then EXPIRE: one round trip, and no
        // window in which a session exists without a deadline.
        let _ = self
            .run::<()>(redis::cmd("SET").arg(key).arg(value).arg("EX").arg(ttl))
            .await;
    }

    async fn replace(&self, key: &str, value: &str, ttl: u64) -> bool {
        // XX: set only if the key exists. Redis answers nil when it does not.
        self.run::<Option<String>>(
            redis::cmd("SET")
                .arg(key)
                .arg(value)
                .arg("EX")
                .arg(ttl)
                .arg("XX"),
        )
        .await
        .flatten()
        .is_some()
    }

    async fn touch(&self, key: &str, ttl: u64) {
        let _ = self.run::<()>(redis::cmd("EXPIRE").arg(key).arg(ttl)).await;
    }

    // `run` already retried once and redialled in between, so a `None` from
    // either of these means the key's fate is genuinely unknown, not merely that
    // the socket blinked.
    async fn retire(&self, key: &str, forward: &str, successor: &str) -> Option<bool> {
        self.run::<i64>(
            redis::cmd("EVAL")
                .arg(RETIRE)
                .arg(2)
                .arg(key)
                .arg(forward)
                .arg(successor)
                .arg(FORWARD_TTL),
        )
        .await
        .map(|removed| removed > 0)
    }

    async fn revoke(&self, prefix: &str, id: &str) -> Option<()> {
        self.run::<i64>(
            redis::cmd("EVAL")
                .arg(REVOKE)
                .arg(2)
                .arg(format!("{prefix}{id}"))
                .arg(forward_key(prefix, id))
                .arg(prefix)
                .arg(forward_key(prefix, "")),
        )
        .await
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// An in-process stand-in for Redis, with expiry, so the store's own logic
    /// is covered without a server in the loop.
    #[derive(Default)]
    struct MemoryBackend {
        entries: Mutex<BTreeMap<String, (String, Instant)>>,
    }

    impl MemoryBackend {
        fn live(&self, key: &str) -> Option<String> {
            let entries = self.entries.lock().unwrap();
            let (value, expires) = entries.get(key)?;
            (*expires > Instant::now()).then(|| value.clone())
        }

        fn remove(&self, key: &str) -> bool {
            let existed = self.live(key).is_some();
            self.entries.lock().unwrap().remove(key);
            existed
        }

        /// Live sessions; forwarding records are not sessions.
        fn len(&self) -> usize {
            let now = Instant::now();
            self.entries
                .lock()
                .unwrap()
                .iter()
                .filter(|(key, (_, expires))| !key.contains(":moved:") && *expires > now)
                .count()
        }
    }

    #[async_trait]
    impl Backend for Arc<MemoryBackend> {
        async fn get(&self, key: &str) -> Option<String> {
            self.live(key)
        }

        async fn set(&self, key: &str, value: &str, ttl: u64) {
            self.entries.lock().unwrap().insert(
                key.to_string(),
                (value.to_string(), Instant::now() + Duration::from_secs(ttl)),
            );
        }

        async fn replace(&self, key: &str, value: &str, ttl: u64) -> bool {
            let exists = self.live(key).is_some();
            if exists {
                self.set(key, value, ttl).await;
            }
            exists
        }

        async fn touch(&self, key: &str, ttl: u64) {
            if let Some(entry) = self.entries.lock().unwrap().get_mut(key) {
                entry.1 = Instant::now() + Duration::from_secs(ttl);
            }
        }

        async fn retire(&self, key: &str, forward: &str, successor: &str) -> Option<bool> {
            let existed = self.remove(key);
            if existed {
                self.set(forward, successor, FORWARD_TTL).await;
            }
            Some(existed)
        }

        async fn revoke(&self, prefix: &str, id: &str) -> Option<()> {
            let mut id = id.to_string();
            while !self.remove(&format!("{prefix}{id}")) {
                let Some(successor) = self.live(&forward_key(prefix, &id)) else {
                    break;
                };
                id = successor;
            }
            Some(())
        }
    }

    fn store() -> (RedisStore, Arc<MemoryBackend>) {
        let backend = Arc::new(MemoryBackend::default());
        let store = RedisStore {
            backend: Arc::new(backend.clone()),
            prefix: DEFAULT_PREFIX.to_string(),
            ttl: DEFAULT_TTL,
            sliding: true,
        };
        (store, backend)
    }

    /// A backend that reads and writes happily but never manages a delete.
    ///
    /// It is not merely a broken `del`: it is the shape of the interesting
    /// failure, where everything looks healthy right up to the moment a
    /// visitor asks to be signed out and the one operation that matters is the
    /// one that does not happen.
    struct RefusesDeletes(Arc<MemoryBackend>);

    #[async_trait]
    impl Backend for RefusesDeletes {
        async fn get(&self, key: &str) -> Option<String> {
            self.0.get(key).await
        }

        async fn set(&self, key: &str, value: &str, ttl: u64) {
            self.0.set(key, value, ttl).await
        }

        async fn replace(&self, key: &str, value: &str, ttl: u64) -> bool {
            self.0.replace(key, value, ttl).await
        }

        async fn touch(&self, key: &str, ttl: u64) {
            self.0.touch(key, ttl).await
        }

        async fn retire(&self, _key: &str, _forward: &str, _successor: &str) -> Option<bool> {
            None
        }

        async fn revoke(&self, _prefix: &str, _id: &str) -> Option<()> {
            None
        }
    }

    fn refusing_store() -> (RedisStore, Arc<MemoryBackend>) {
        let backend = Arc::new(MemoryBackend::default());
        let store = RedisStore {
            backend: Arc::new(RefusesDeletes(backend.clone())),
            prefix: DEFAULT_PREFIX.to_string(),
            ttl: DEFAULT_TTL,
            sliding: true,
        };
        (store, backend)
    }

    fn data(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn a_session_round_trips_through_the_backend() {
        let (store, _) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .expect("the write must succeed")
            .expect("a new session gets an id");

        let back = store.load(&id).await.expect("it must load again");
        assert_eq!(back.get("user").map(String::as_str), Some("ana"));
    }

    #[tokio::test]
    async fn the_cookie_carries_only_an_identifier() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana"), ("secret", "hunter2")]), None)
            .await
            .unwrap()
            .unwrap();

        assert!(is_well_formed(&id));
        assert!(
            !id.contains("ana") && !id.contains("hunter2"),
            "session contents must not travel in the cookie: {id}"
        );
        let raw = backend.live(&format!("{DEFAULT_PREFIX}{id}")).unwrap();
        assert!(raw.contains("hunter2"), "the value lives server side");
    }

    #[tokio::test]
    async fn identifiers_are_unpredictable_and_distinct() {
        let (store, _) = store();
        let mut seen = std::collections::HashSet::new();
        for _ in 0..256 {
            let id = store
                .store(&data(&[("k", "v")]), None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(id.len(), ID_CHARS);
            assert!(seen.insert(id), "a session id was reused");
        }
    }

    #[tokio::test]
    async fn logging_out_deletes_the_record() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(backend.len(), 1);

        // An emptied session is what `Session::clear` produces.
        let reissued = store.store(&BTreeMap::new(), Some(&id)).await;
        assert!(
            matches!(reissued, Ok(None)),
            "a completed logout has no new cookie to set"
        );
        assert_eq!(
            backend.len(),
            0,
            "the record must be gone, not merely stale"
        );
        assert!(
            store.load(&id).await.is_none(),
            "a cookie copied before logout must stop working"
        );
    }

    #[tokio::test]
    async fn a_request_that_outlives_a_logout_does_not_revive_the_session() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        // One request loads the session and is still working when another logs
        // the visitor out.
        let mut in_flight = store.load(&id).await.unwrap();
        store.store(&BTreeMap::new(), Some(&id)).await.unwrap();
        in_flight.insert("theme".into(), "dark".into());

        let reissued = store.store(&in_flight, Some(&id)).await;

        assert!(
            matches!(reissued, Ok(None)),
            "a withdrawn session must not be handed back to the visitor"
        );
        assert!(store.load(&id).await.is_none(), "the logout was undone");
        assert_eq!(backend.len(), 0);
    }

    #[tokio::test]
    async fn a_rotation_that_outlives_a_logout_does_not_revive_the_session() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        // What `Session::rotate` leaves behind, on a request that was still
        // running when the visitor logged out.
        let mut rotated = store.load(&id).await.unwrap();
        rotated.remove(SESSION_ID_KEY);
        store.store(&BTreeMap::new(), Some(&id)).await.unwrap();

        let reissued = store.store(&rotated, Some(&id)).await;

        assert!(
            matches!(reissued, Ok(None)),
            "the withdrawn data must not come back under a new id"
        );
        assert_eq!(backend.len(), 0);
    }

    #[tokio::test]
    async fn a_logout_that_loses_the_race_with_a_rotation_still_ends_the_session() {
        let (store, _) = store();
        let first = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        // Two rotations land before a logout that was sent with the first cookie.
        let mut id = first.clone();
        for _ in 0..2 {
            let mut rotated = store.load(&id).await.unwrap();
            rotated.remove(SESSION_ID_KEY);
            id = store.store(&rotated, Some(&id)).await.unwrap().unwrap();
        }
        store.store(&BTreeMap::new(), Some(&first)).await.unwrap();

        assert!(
            store.load(&id).await.is_none(),
            "the visitor was told they are logged out"
        );
    }

    #[tokio::test]
    async fn a_login_with_an_expired_cookie_still_gets_a_session() {
        let (store, backend) = store();
        // Nothing loaded, so nothing was withdrawn under this request's feet.
        let id = store
            .store(&data(&[("user", "ana")]), Some(&new_id()))
            .await
            .unwrap();
        assert!(id.is_some());
        assert_eq!(backend.len(), 1);
    }

    #[tokio::test]
    async fn rotating_to_an_empty_session_still_deletes_it() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        let mut emptied = store.load(&id).await.unwrap();
        emptied.remove(SESSION_ID_KEY);
        emptied.remove("user");

        assert!(matches!(store.store(&emptied, Some(&id)).await, Ok(None)));
        assert_eq!(backend.len(), 0);
    }

    #[tokio::test]
    async fn a_logout_the_backend_refused_is_not_reported_as_a_logout() {
        let (store, backend) = refusing_store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        let outcome = store.store(&BTreeMap::new(), Some(&id)).await;

        assert!(
            store.load(&id).await.is_some(),
            "the stand-in must have kept the record, or this proves nothing"
        );
        assert_eq!(backend.len(), 1, "the record survived the failed delete");
        assert!(
            outcome.is_err(),
            "a session that is still valid must not be reported as withdrawn"
        );
    }

    #[tokio::test]
    async fn a_rotation_whose_withdrawal_failed_is_refused_too() {
        // `Session::rotate`, which `Identity::login` calls, is the session
        // fixation defence: the planted identifier must stop resolving. If the
        // delete does not happen the defence did not happen either, so the
        // request must not be answered as though it had.
        let (store, _) = refusing_store();
        let first = store
            .store(&data(&[("cart", "3")]), None)
            .await
            .unwrap()
            .unwrap();

        let mut rotated = store.load(&first).await.unwrap();
        rotated.remove(SESSION_ID_KEY);
        rotated.insert("user".into(), "ana".into());

        assert!(
            store.store(&rotated, Some(&first)).await.is_err(),
            "the pre-login identifier still resolves, so the rotation failed"
        );
        assert!(
            store.load(&first).await.is_some(),
            "the stand-in must have kept the record, or this proves nothing"
        );
    }

    #[tokio::test]
    async fn rotating_mints_a_new_id_and_withdraws_the_old_one() {
        let (store, backend) = store();
        let first = store
            .store(&data(&[("cart", "3")]), None)
            .await
            .unwrap()
            .unwrap();

        // What `Session::rotate` leaves behind: the contents, minus the id.
        let mut rotated = store.load(&first).await.unwrap();
        rotated.remove(SESSION_ID_KEY);
        rotated.insert("user".into(), "ana".into());

        let second = store.store(&rotated, Some(&first)).await.unwrap().unwrap();
        assert_ne!(first, second, "a rotated session must change identifier");
        assert!(
            store.load(&first).await.is_none(),
            "the pre-login identifier must not still resolve"
        );
        let carried = store.load(&second).await.unwrap();
        assert_eq!(carried.get("cart").map(String::as_str), Some("3"));
        assert_eq!(carried.get("user").map(String::as_str), Some("ana"));
        assert_eq!(backend.len(), 1, "the old record was not left behind");
    }

    #[tokio::test]
    async fn an_unchanged_session_keeps_its_identifier() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        let mut loaded = store.load(&id).await.unwrap();
        loaded.insert("theme".into(), "dark".into());
        let again = store.store(&loaded, Some(&id)).await.unwrap().unwrap();

        assert_eq!(id, again, "an ordinary write must not rotate the session");
        assert_eq!(backend.len(), 1);
    }

    #[tokio::test]
    async fn a_malformed_identifier_is_refused_without_a_lookup() {
        let (store, _) = store();
        for hostile in [
            "",
            "short",
            "../../etc/passwd",
            "churust:session:*",
            "a b",
            &"x".repeat(4096),
        ] {
            assert!(!is_well_formed(hostile), "{hostile:?} should not be valid");
            assert!(store.load(hostile).await.is_none());
        }
    }

    #[tokio::test]
    async fn an_unknown_identifier_loads_nothing() {
        let (store, _) = store();
        assert!(store.load(&new_id()).await.is_none());
    }

    #[tokio::test]
    async fn the_stored_value_does_not_repeat_the_identifier() {
        let (store, backend) = store();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();
        let raw = backend.live(&format!("{DEFAULT_PREFIX}{id}")).unwrap();
        assert!(
            !raw.contains(SESSION_ID_KEY),
            "the key is the identifier; storing it twice invites disagreement: {raw}"
        );
    }

    #[tokio::test]
    async fn expiry_removes_a_session() {
        let (mut store, _) = store();
        store.ttl = 1;
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();
        assert!(store.load(&id).await.is_some());

        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(
            store.load(&id).await.is_none(),
            "a session past its ttl must not load"
        );
    }

    #[tokio::test]
    async fn sliding_expiry_extends_on_read() {
        let (mut store, backend) = store();
        store.ttl = 2;
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        // Read across more than the original ttl, in steps shorter than it.
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(800)).await;
            assert!(store.load(&id).await.is_some());
        }
        assert_eq!(backend.len(), 1);
    }

    #[tokio::test]
    async fn absolute_expiry_does_not_extend_on_read() {
        let (mut store, _) = store();
        store.ttl = 1;
        store.sliding = false;
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();

        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(store.load(&id).await.is_some());
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            store.load(&id).await.is_none(),
            "reading must not have extended the deadline"
        );
    }

    #[tokio::test]
    async fn a_custom_prefix_is_applied() {
        let (mut store, backend) = store();
        store.prefix = "app:sess:".into();
        let id = store
            .store(&data(&[("user", "ana")]), None)
            .await
            .unwrap()
            .unwrap();
        assert!(backend.live(&format!("app:sess:{id}")).is_some());
    }

    #[test]
    #[should_panic(expected = "at least one second")]
    fn a_zero_ttl_is_refused() {
        let (store, _) = store();
        let _ = store.ttl(0);
    }

    /// Several session operations against an unreachable Redis must dial
    /// concurrently, not queue behind one another.
    ///
    /// The dial used to happen with the connection mutex held, so every session
    /// operation in the process waited for whichever one was currently trying to
    /// reach Redis. That is invisible while Redis is healthy — the cache is warm
    /// after the first call — and is exactly the wrong behaviour when it is not,
    /// which is when a session store most needs to degrade rather than block.
    ///
    /// Counting connection attempts is what discriminates it. A timing assertion
    /// would not: with the dial never completing, both the serialised and the
    /// concurrent version leave every caller waiting, and the difference only
    /// shows in how many of them got as far as opening a socket. The listener
    /// accepts and then says nothing, so the dial hangs in the Redis handshake
    /// rather than failing fast the way a closed port would.
    #[tokio::test]
    async fn a_cold_dial_does_not_serialise_every_other_session_operation() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = seen.clone();
        tokio::spawn(async move {
            // Held, never spoken to: the Redis handshake never completes.
            while let Ok((sock, _)) = listener.accept().await {
                counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                std::mem::forget(sock);
            }
        });

        let client = redis::Client::open(format!("redis://{addr}")).expect("a client");
        let backend = Arc::new(RedisBackend {
            client,
            connection: tokio::sync::Mutex::new(None),
        });

        const CALLERS: usize = 5;
        let mut tasks = Vec::new();
        for _ in 0..CALLERS {
            let backend = backend.clone();
            tasks.push(tokio::spawn(async move { backend.get("k").await }));
        }

        // Long enough for every caller to reach its dial, short enough that the
        // test does not wait on anything completing — nothing will.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let dials = seen.load(std::sync::atomic::Ordering::Relaxed);
        for t in tasks {
            t.abort();
        }

        assert!(
            dials > 1,
            "only {dials} of {CALLERS} callers reached a dial: they are queued \
             behind one another on the connection lock"
        );
    }

    #[tokio::test]
    async fn the_session_cookie_is_secure_and_lasts_a_day() {
        use churust_core::{Churust, Session, Sessions, TestClient};

        let (redis, _) = store();
        let app = Churust::server()
            .install(Sessions::with_store(redis))
            .routing(|r| {
                r.get("/", |s: Session| async move {
                    s.set("user", "ana");
                    ""
                });
            })
            .build();
        let res = TestClient::new(app).get("/").send().await;
        let cookie = res.header("set-cookie").unwrap();
        assert!(cookie.contains("; Secure"), "{cookie}");
        assert!(cookie.contains("; Max-Age=86400"), "{cookie}");
    }
}
