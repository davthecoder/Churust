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
pub(crate) struct Slot {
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
    pub(crate) async fn admit(self: &Arc<Self>) -> Option<(Slot, oneshot::Receiver<()>)> {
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
        // `into_stream` runs the key exchange and signature as it is called, so
        // it comes after the slot.
        let Some(budget) = budget else {
            return hello.into_stream(acceptor.config().clone()).await;
        };
        let aborted = || std::io::Error::other("aborted to free a handshake slot");
        let (_slot, evicted) = budget.admit().await.ok_or_else(aborted)?;
        let handshake = hello.into_stream(acceptor.config().clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::AsyncWriteExt;
    use tokio_rustls::rustls;

    /// Counts how often the server gets as far as choosing a certificate, which
    /// is where it starts the key exchange and signature.
    #[derive(Debug)]
    struct Counting {
        key: Arc<rustls::sign::CertifiedKey>,
        asked: AtomicUsize,
    }

    impl rustls::server::ResolvesServerCert for Counting {
        fn resolve(
            &self,
            _: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            Some(self.key.clone())
        }
    }

    #[tokio::test]
    async fn no_cryptography_is_done_before_a_slot_is_free() {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let made = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let key = rustls::pki_types::PrivatePkcs8KeyDer::from(made.signing_key.serialize_der());
        let resolver = Arc::new(Counting {
            key: Arc::new(rustls::sign::CertifiedKey::new(
                vec![made.cert.der().clone()],
                provider.key_provider.load_private_key(key.into()).unwrap(),
            )),
            asked: AtomicUsize::new(0),
        });
        let server = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(resolver.clone());

        let client = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut hello = Vec::new();
        let mut connection = rustls::ClientConnection::new(Arc::new(client), name).unwrap();
        while connection.wants_write() {
            connection.write_tls(&mut hello).unwrap();
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        peer.write_all(&hello).await.unwrap();
        let (stream, addr) = listener.accept().await.unwrap();

        let budget = Budget::new(1);
        let (taken, _evicted) = budget.admit().await.unwrap();
        let waiting = tokio::spawn(accept(
            tokio_rustls::TlsAcceptor::from(Arc::new(server)),
            stream,
            Some(budget),
            Some(Duration::from_secs(5)),
            addr,
        ));

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(resolver.asked.load(Ordering::SeqCst), 0, "still queued");

        drop(taken);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(resolver.asked.load(Ordering::SeqCst), 1);
        waiting.abort();
    }
}
