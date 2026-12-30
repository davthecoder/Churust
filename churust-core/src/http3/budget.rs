//! What one server's HTTP/3 connections may hold.
//!
//! Memory is refused before a request is dispatched, never taken back after:
//! a connection that has dispatched one is never closed for room. Making room
//! closes connections that never did, oldest first, or retires an idle one with
//! the ordinary GOAWAY, which waits for its responses to be acknowledged.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

/// For connections: their state, small windows and unfinished headers.
// ponytail: fixed, like the two below; settings if a deployment needs others.
pub(super) const CONNECTIONS: usize = 512 << 20;

/// For responses handlers have returned and QUIC has not yet taken.
pub(super) const RESPONSES: usize = 256 << 20;

/// Connections that may have widened windows at once.
pub(super) const WIDE: usize = 64;

/// Held for a running handler, until the size of its response is known.
const RESERVE: usize = 16 << 10;

#[derive(Default)]
struct State {
    next: u64,
    all: HashMap<u64, Entry>,
    /// Never dispatched, oldest first.
    fresh: BTreeMap<u64, u64>,
    /// Dispatched, least recently first.
    dispatched: BTreeMap<u64, u64>,
    fresh_bytes: usize,
    dispatched_bytes: usize,
    responses: usize,
    /// Dispatched connection bytes and response bytes of each address.
    peers: HashMap<IpAddr, (usize, usize)>,
}

struct Entry {
    peer: IpAddr,
    bytes: usize,
    responses: usize,
    /// Its key in `fresh` or `dispatched`.
    age: u64,
    dispatched: bool,
    evict: Arc<Notify>,
    retire: Arc<Notify>,
}

impl State {
    /// Ask the dispatched connection that has waited longest to close if idle.
    fn retire_one(&mut self) {
        let Some((_, id)) = self.dispatched.pop_first() else {
            return;
        };
        self.next += 1;
        self.dispatched.insert(self.next, id);
        if let Some(entry) = self.all.get_mut(&id) {
            entry.age = self.next;
            entry.retire.notify_one();
        }
    }
}

pub(super) struct Budget {
    connections: usize,
    responses: usize,
    state: Mutex<State>,
    wide: Arc<Semaphore>,
}

impl Budget {
    pub(super) fn new(connections: usize, responses: usize) -> Arc<Self> {
        Arc::new(Self {
            connections,
            responses,
            state: Mutex::default(),
            wide: Arc::new(Semaphore::new(WIDE)),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Kept for connections that have not dispatched anything yet.
    fn headroom(&self) -> usize {
        self.connections / 4
    }

    /// Enter a new connection from `peer` that can pin `bytes` by itself.
    pub(super) fn join(self: &Arc<Self>, peer: IpAddr, bytes: usize) -> Account {
        let mut state = self.state();
        state.next += 1;
        let id = state.next;
        let evict = Arc::new(Notify::new());
        let retire = Arc::new(Notify::new());
        let entry = Entry {
            peer,
            bytes,
            responses: 0,
            age: id,
            dispatched: false,
            evict: evict.clone(),
            retire: retire.clone(),
        };
        state.all.insert(id, entry);
        state.fresh.insert(id, id);
        state.fresh_bytes += bytes;
        self.make_room(&mut state);
        drop(state);
        Account(Arc::new(Member {
            budget: self.clone(),
            id,
            evict,
            retire,
        }))
    }

    /// Evict never-dispatched connections, oldest first, down to the headroom.
    fn make_room(&self, state: &mut State) {
        while state.fresh_bytes + state.dispatched_bytes > self.connections
            && state.fresh_bytes > self.headroom()
        {
            let Some((_, id)) = state.fresh.pop_first() else {
                break;
            };
            if let Some(entry) = state.all.remove(&id) {
                state.fresh_bytes -= entry.bytes;
                entry.evict.notify_one();
            }
        }
    }
}

struct Member {
    budget: Arc<Budget>,
    id: u64,
    evict: Arc<Notify>,
    retire: Arc<Notify>,
}

impl Drop for Member {
    fn drop(&mut self) {
        let mut state = self.budget.state();
        let Some(entry) = state.all.remove(&self.id) else {
            return;
        };
        if entry.dispatched {
            state.dispatched.remove(&entry.age);
            state.dispatched_bytes -= entry.bytes;
        } else {
            state.fresh.remove(&entry.age);
            state.fresh_bytes -= entry.bytes;
        }
        state.responses -= entry.responses;
        if let Some(peer) = state.peers.get_mut(&entry.peer) {
            peer.0 -= if entry.dispatched { entry.bytes } else { 0 };
            peer.1 -= entry.responses;
            if *peer == (0, 0) {
                state.peers.remove(&entry.peer);
            }
        }
    }
}

/// One connection's place in the [`Budget`], left when the last clone drops.
#[derive(Clone)]
pub(super) struct Account(Arc<Member>);

impl Account {
    /// Resolves once this connection, having dispatched nothing, is told to go.
    pub(super) async fn evicted(&self) {
        self.0.evict.notified().await;
    }

    /// Resolves when this connection is asked to close if it is idle.
    pub(super) async fn retired(&self) {
        self.0.retire.notified().await;
    }

    /// Charge the connection `bytes` until the [`Charge`] drops. `None`: it has
    /// been evicted, or it has dispatched and there is no room to grow.
    pub(super) fn charge(&self, bytes: usize) -> Option<Charge> {
        let mut charge = Charge {
            account: self.clone(),
            bytes: 0,
            response: false,
        };
        charge.add(bytes).then_some(charge)
    }

    /// Dispatch one request, or `None` if there is no room to answer it. Holds
    /// room for its response until the size is known.
    pub(super) fn admit(&self) -> Option<Charge> {
        let budget = &self.0.budget;
        let mut state = budget.state();
        let state = &mut *state;
        let entry = state.all.get_mut(&self.0.id)?;
        // Written back only on success, so a refused address leaves no entry.
        let mut peer = state.peers.get(&entry.peer).copied().unwrap_or_default();
        // The last quarter is for connections with no response held.
        let shared = match entry.responses {
            0 => budget.responses,
            _ => budget.responses / 4 * 3,
        };
        if entry.responses >= budget.responses / 8
            || peer.1 >= budget.responses / 4
            || state.responses + RESERVE > shared
        {
            return None;
        }
        if !entry.dispatched {
            let room = budget.connections - budget.headroom();
            if state.dispatched_bytes + entry.bytes > room || peer.0 + entry.bytes > room / 2 {
                state.retire_one();
                return None;
            }
            entry.dispatched = true;
            state.fresh.remove(&entry.age);
            state.fresh_bytes -= entry.bytes;
            state.dispatched_bytes += entry.bytes;
            peer.0 += entry.bytes;
        } else {
            state.dispatched.remove(&entry.age);
        }
        state.next += 1;
        entry.age = state.next;
        state.dispatched.insert(entry.age, self.0.id);
        entry.responses += RESERVE;
        state.responses += RESERVE;
        peer.1 += RESERVE;
        state.peers.insert(entry.peer, peer);
        Some(Charge {
            account: self.clone(),
            bytes: RESERVE,
            response: true,
        })
    }

    /// Charge response bytes in memory. Never refused: the handler has run.
    pub(super) fn respond(&self, bytes: usize) -> Charge {
        let mut state = self.0.budget.state();
        let state = &mut *state;
        if let Some(entry) = state.all.get_mut(&self.0.id) {
            entry.responses += bytes;
            state.responses += bytes;
            state.peers.entry(entry.peer).or_default().1 += bytes;
        }
        Charge {
            account: self.clone(),
            bytes,
            response: true,
        }
    }

    /// Leave to widen this connection's windows, if any is left.
    pub(super) fn widen(&self) -> Option<OwnedSemaphorePermit> {
        self.0.budget.wide.clone().try_acquire_owned().ok()
    }
}

pub(super) struct Charge {
    account: Account,
    bytes: usize,
    response: bool,
}

impl Charge {
    /// Charge more to the connection. `false` as for [`Account::charge`].
    pub(super) fn add(&mut self, bytes: usize) -> bool {
        let Member { budget, id, .. } = &*self.account.0;
        let mut state = budget.state();
        let state = &mut *state;
        let Some(entry) = state.all.get_mut(id) else {
            return false;
        };
        if entry.dispatched {
            let total = state.fresh_bytes + state.dispatched_bytes;
            let peer = state.peers.entry(entry.peer).or_default();
            let share = (budget.connections - budget.headroom()) / 2;
            if bytes > 0 && (total + bytes > budget.connections || peer.0 + bytes > share) {
                state.retire_one();
                return false;
            }
            peer.0 += bytes;
            state.dispatched_bytes += bytes;
        } else {
            state.fresh_bytes += bytes;
        }
        entry.bytes += bytes;
        self.bytes += bytes;
        budget.make_room(state);
        state.all.contains_key(id)
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let Member { budget, id, .. } = &*self.account.0;
        let mut state = budget.state();
        let state = &mut *state;
        // An evicted connection's bytes left with it.
        let Some(entry) = state.all.get_mut(id) else {
            return;
        };
        // Responses and dispatched bytes are counted by address too.
        let peer = state.peers.get_mut(&entry.peer);
        if self.response {
            entry.responses -= self.bytes;
            state.responses -= self.bytes;
            if let Some(peer) = peer {
                peer.1 -= self.bytes;
            }
        } else {
            entry.bytes -= self.bytes;
            if entry.dispatched {
                state.dispatched_bytes -= self.bytes;
                if let Some(peer) = peer {
                    peer.0 -= self.bytes;
                }
            } else {
                state.fresh_bytes -= self.bytes;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));

    fn gone(account: &Account) -> bool {
        account.evicted().now_or_never().is_some()
    }

    fn retired(account: &Account) -> bool {
        account.retired().now_or_never().is_some()
    }

    #[test]
    fn the_oldest_never_dispatched_goes_first_and_the_newcomer_stays() {
        let budget = Budget::new(400, 1 << 20);
        let all: Vec<_> = (0..5).map(|_| budget.join(A, 100)).collect();
        assert!(gone(&all[0]) && !all[1..].iter().any(gone));
        assert!(all[0].admit().is_none(), "nothing more is dispatched on it");
        assert!(all[0].charge(1).is_none());
    }

    #[test]
    fn a_dispatched_connection_is_never_evicted_and_newcomers_keep_headroom() {
        let budget = Budget::new(400, 1 << 20);
        let (a, b) = (budget.join(A, 100), budget.join(B, 100));
        let _running = (a.admit().unwrap(), b.admit().unwrap());
        let c = budget.join(IpAddr::from([10, 0, 0, 3]), 100);
        let _third = c.admit().expect("the third of three places");
        // 100 is the headroom: one newcomer stands, the next takes its place.
        let d = budget.join(A, 100);
        assert!(!gone(&d));
        assert!(d.admit().is_none(), "no room to dispatch a fourth");
        assert!(retired(&a), "so the oldest is asked to close when idle");
        let e = budget.join(A, 100);
        assert!(gone(&d) && !gone(&e) && !gone(&a) && !gone(&b));
    }

    #[test]
    fn one_address_cannot_take_every_dispatched_place() {
        let budget = Budget::new(800, 1 << 20);
        let ones: Vec<_> = (0..4).map(|_| budget.join(A, 100)).collect();
        assert!(ones[..3].iter().all(|a| a.admit().is_some()));
        assert!(ones[3].admit().is_none());
        assert!(budget.join(B, 100).admit().is_some());
    }

    #[test]
    fn held_responses_refuse_dispatch_one_connection_and_one_address_at_a_time() {
        let budget = Budget::new(1 << 20, 8 * RESERVE * 10);
        let bad = budget.join(A, 100);
        assert!(bad.admit().is_some());
        let held = bad.respond(RESERVE * 100);
        assert!(bad.admit().is_none(), "its own share");
        assert!(budget.join(A, 100).admit().is_none(), "its address's share");
        assert!(budget.join(B, 100).admit().is_none(), "the whole pool");
        drop(held);
        assert!(bad.admit().is_some());
    }

    #[test]
    fn everything_charged_is_returned() {
        let budget = Budget::new(1000, 1 << 20);
        let a = budget.join(A, 100);
        let mut head = a.charge(10).unwrap();
        let answer = a.admit().unwrap();
        assert!(head.add(10));
        assert!(!head.add(1000), "a dispatched connection does not evict");
        let body = a.respond(50);
        drop((head, answer, body));
        {
            let state = budget.state();
            assert_eq!((state.dispatched_bytes, state.responses), (100, 0));
        }
        drop(a);
        let state = budget.state();
        assert_eq!((state.fresh_bytes, state.dispatched_bytes), (0, 0));
        assert!(state.all.is_empty() && state.peers.is_empty() && state.dispatched.is_empty());
    }
}
