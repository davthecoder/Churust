//! The TLS handshake, and the budget for how many may be in progress.
//!
//! A slot is taken only once a whole ClientHello has arrived, so a peer that
//! says nothing, or half of it, holds none. A peer that says hello and then
//! stalls does hold one, and loses it after [`EVICT_AFTER`] if somebody else is
//! waiting.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::{oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use tokio_rustls::server::TlsStream;

/// How long a handshake keeps its slot against a waiting one.
// ponytail: fixed; make it a setting if a deployment needs another value.
const EVICT_AFTER: Duration = Duration::from_secs(1);

/// The handshakes in progress, oldest first.
#[derive(Default)]
struct Held {
    next: u64,
    since: BTreeMap<u64, (Instant, oneshot::Sender<()>)>,
}

pub(crate) struct Budget {
    slots: Arc<Semaphore>,
    held: Mutex<Held>,
}

/// One slot, returned on drop.
struct Slot {
    budget: Arc<Budget>,
    id: u64,
    _permit: OwnedSemaphorePermit,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.budget.held().since.remove(&self.id);
    }
}

impl Budget {
    pub(crate) fn new(slots: usize) -> Arc<Self> {
        Arc::new(Self {
            slots: Arc::new(Semaphore::new(slots)),
            held: Mutex::default(),
        })
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a slot, aborting at most one stale handshake per
    /// [`EVICT_AFTER`] to get it. The receiver resolves if this handshake is aborted in turn.
    async fn admit(self: &Arc<Self>) -> Option<(Slot, oneshot::Receiver<()>)> {
        // Kept across the loop: a new `acquire` would rejoin at the back.
        let acquire = self.slots.clone().acquire_owned();
        tokio::pin!(acquire);
        // The slot freed by an abort may go to a waiter ahead, so try again.
        let mut not_before = Instant::now();
        let permit = loop {
            let oldest = self.held().since.values().next().map(|(since, _)| *since);
            let check_at = (oldest.unwrap_or_else(Instant::now) + EVICT_AFTER).max(not_before);
            tokio::select! {
                // Closed only if the semaphore is, and nothing closes it.
                permit = &mut acquire => break permit.ok()?,
                _ = tokio::time::sleep_until(check_at) => {
                    let mut held = self.held();
                    let stale = held
                        .since
                        .first_key_value()
                        .is_some_and(|(_, (since, _))| since.elapsed() >= EVICT_AFTER);
                    if stale {
                        if let Some((_, (_, abort))) = held.since.pop_first() {
                            let _ = abort.send(());
                            not_before = Instant::now() + EVICT_AFTER;
                        }
                    }
                }
            }
        };

        let (abort, evicted) = oneshot::channel();
        let mut held = self.held();
        let id = held.next;
        held.next += 1;
        held.since.insert(id, (Instant::now(), abort));
        drop(held);
        let slot = Slot {
            budget: self.clone(),
            id,
            _permit: permit,
        };
        Some((slot, evicted))
    }
}

/// Handshake `stream`, or `None` if it failed, ran out of time or was aborted.
///
/// `deadline` covers everything, the wait for a slot included: it bounds how
/// long a peer that has not proved it speaks TLS holds a *connection* permit.
pub(crate) async fn accept(
    acceptor: tokio_rustls::TlsAcceptor,
    stream: TcpStream,
    budget: Option<Arc<Budget>>,
    deadline: Option<Duration>,
    peer: SocketAddr,
) -> Option<TlsStream<TcpStream>> {
    let shake = async {
        let hello = tokio_rustls::LazyConfigAcceptor::new(Default::default(), stream).await?;
        let handshake = hello.into_stream(acceptor.config().clone());
        let Some(budget) = budget else {
            return handshake.await;
        };
        let aborted = || std::io::Error::other("aborted to free a handshake slot");
        let (_slot, evicted) = budget.admit().await.ok_or_else(aborted)?;
        tokio::select! {
            done = handshake => done,
            _ = evicted => Err(aborted()),
        }
    };
    let done = match deadline {
        Some(limit) => match tokio::time::timeout(limit, shake).await {
            Ok(done) => done,
            Err(_) => {
                tracing::debug!(%peer, "TLS handshake timed out");
                return None;
            }
        },
        None => shake.await,
    };
    // Debug only: an internet-facing port sees scanner noise constantly, and a
    // warning per probe is its own denial of service on the log pipeline.
    done.map_err(|e| tracing::debug!(%peer, error = %e, "TLS handshake failed"))
        .ok()
}
