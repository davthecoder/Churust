//! h3's view of a QUIC connection, with what h3 leaves to its transport.
//!
//! - GOAWAY carries the first stream that was not accepted. h3 0.0.9 sends the
//!   last one it *did* accept, which RFC 9114 §5.2 reads as "not processed, safe
//!   to retry". No stream is accepted once it is sent.
//! - A header or trailer block is refused from its declared length. h3 buffers
//!   up to 1 MiB of one before looking at it.
//! - Header block bytes are copied out of their packets and charged to the
//!   memory budget, and control stream frames are bounded like header blocks.
//! - A request stream dropped with nothing sent is reset `H3_REQUEST_REJECTED`,
//!   not finished.

use super::budget::{Account, Charge};
use bytes::{Buf, Bytes};
use h3::error::Code;
use h3::quic::{
    self, ConnectionErrorIncoming, SendStream as _, SendStreamUnframed, StreamErrorIncoming,
    StreamId, WriteBuf,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::task::{ready, Context, Poll};

const HEADERS: u64 = 0x1;
const PUSH_PROMISE: u64 = 0x5;
const GOAWAY: u8 = 0x7;
const CONTROL_STREAM: u8 = 0x0;

#[derive(Default)]
struct Gate {
    /// The id of the first request stream not yet accepted.
    next: AtomicU64,
    /// A GOAWAY has been sent.
    closed: AtomicBool,
}

pub(super) struct Connection<B: Buf> {
    inner: h3_quinn::Connection,
    gate: Arc<Gate>,
    max_head: u64,
    account: Account,
    _body: std::marker::PhantomData<fn() -> B>,
}

impl<B: Buf> Connection<B> {
    /// `max_head` is the longest encoded header block accepted.
    pub(super) fn new(quic: quinn::Connection, max_head: u64, account: Account) -> Self {
        Self {
            inner: h3_quinn::Connection::new(quic),
            gate: Arc::default(),
            max_head,
            account,
            _body: std::marker::PhantomData,
        }
    }
}

impl<B: Buf> quic::Connection<B> for Connection<B> {
    type RecvStream = Recv;
    type OpenStreams = Opener;

    fn poll_accept_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Recv, ConnectionErrorIncoming>> {
        let inner = ready!(quic::Connection::<B>::poll_accept_recv(&mut self.inner, cx))?;
        // h3 buffers a whole SETTINGS frame, whatever length it declares.
        let scan = Some(Scan::control(self.max_head));
        Poll::Ready(Ok(Recv {
            inner,
            scan,
            held: None,
        }))
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Bidi<B>, ConnectionErrorIncoming>> {
        loop {
            let stream = ready!(quic::Connection::<B>::poll_accept_bidi(&mut self.inner, cx))?;
            let (mut send, mut recv) = quic::BidiStream::split(stream);
            if self.gate.closed.load(Relaxed) {
                send.reset(Code::H3_REQUEST_REJECTED.value());
                quic::RecvStream::stop_sending(&mut recv, Code::H3_REQUEST_REJECTED.value());
                continue;
            }
            // quinn hands streams out in id order, four apart.
            self.gate.next.fetch_add(4, Relaxed);
            let mut send = Send::new(send, self.gate.clone());
            send.reject_on_drop = true;
            let scan = Some(Scan::new(self.max_head));
            return Poll::Ready(Ok(Bidi {
                send,
                recv: Recv {
                    inner: recv,
                    scan,
                    held: self.account.charge(0),
                },
            }));
        }
    }

    fn opener(&self) -> Opener {
        Opener {
            inner: quic::Connection::<B>::opener(&self.inner),
            gate: self.gate.clone(),
        }
    }
}

impl<B: Buf> quic::OpenStreams<B> for Connection<B> {
    type BidiStream = Bidi<B>;
    type SendStream = Send<B>;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Bidi<B>, StreamErrorIncoming>> {
        let stream = ready!(quic::OpenStreams::<B>::poll_open_bidi(&mut self.inner, cx))?;
        Poll::Ready(Ok(Bidi::opened(stream, self.gate.clone())))
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Send<B>, StreamErrorIncoming>> {
        let stream = ready!(quic::OpenStreams::<B>::poll_open_send(&mut self.inner, cx))?;
        Poll::Ready(Ok(Send::new(stream, self.gate.clone())))
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        quic::OpenStreams::<B>::close(&mut self.inner, code, reason);
    }
}

pub(super) struct Opener {
    inner: h3_quinn::OpenStreams,
    gate: Arc<Gate>,
}

impl<B: Buf> quic::OpenStreams<B> for Opener {
    type BidiStream = Bidi<B>;
    type SendStream = Send<B>;

    fn poll_open_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Bidi<B>, StreamErrorIncoming>> {
        let stream = ready!(quic::OpenStreams::<B>::poll_open_bidi(&mut self.inner, cx))?;
        Poll::Ready(Ok(Bidi::opened(stream, self.gate.clone())))
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Send<B>, StreamErrorIncoming>> {
        let stream = ready!(quic::OpenStreams::<B>::poll_open_send(&mut self.inner, cx))?;
        Poll::Ready(Ok(Send::new(stream, self.gate.clone())))
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        quic::OpenStreams::<B>::close(&mut self.inner, code, reason);
    }
}

pub(super) struct Send<B: Buf> {
    inner: h3_quinn::SendStream<B>,
    gate: Arc<Gate>,
    /// This is the server's control stream.
    control: bool,
    /// Our GOAWAY, going out in place of h3's.
    goaway: Option<Bytes>,
    reject_on_drop: bool,
}

impl<B: Buf> Send<B> {
    fn new(inner: h3_quinn::SendStream<B>, gate: Arc<Gate>) -> Self {
        Self {
            inner,
            gate,
            control: false,
            goaway: None,
            reject_on_drop: false,
        }
    }
}

impl<B: Buf> Drop for Send<B> {
    fn drop(&mut self) {
        if self.reject_on_drop {
            self.inner.reset(Code::H3_REQUEST_REJECTED.value());
        }
    }
}

impl<B: Buf> quic::SendStream<B> for Send<B> {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        if let Some(goaway) = &mut self.goaway {
            while goaway.has_remaining() {
                ready!(self.inner.poll_send(cx, goaway))?;
            }
            self.goaway = None;
        }
        self.inner.poll_ready(cx)
    }

    fn send_data<D: Into<WriteBuf<B>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        let data: WriteBuf<B> = data.into();
        let first = data.chunk().first().copied();
        // A request stream (`reject_on_drop`) never carries either.
        if !self.reject_on_drop {
            self.control |= first == Some(CONTROL_STREAM);
            if self.control && first == Some(GOAWAY) {
                self.gate.closed.store(true, Relaxed);
                let id = self.gate.next.load(Relaxed);
                // Type, length, and the id as an eight-byte varint.
                let mut frame = vec![GOAWAY, 8];
                frame.extend_from_slice(&(0xc000_0000_0000_0000 | id).to_be_bytes());
                self.goaway = Some(frame.into());
                return Ok(());
            }
        }
        self.reject_on_drop = false;
        self.inner.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.reject_on_drop = false;
        self.inner.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.reject_on_drop = false;
        self.inner.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.inner.send_id()
    }
}

pub(super) struct Recv {
    inner: h3_quinn::RecvStream,
    /// Set on request streams.
    scan: Option<Scan>,
    /// The header bytes of a request, which h3 holds until the block is whole.
    held: Option<Charge>,
}

impl quic::RecvStream for Recv {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Bytes>, StreamErrorIncoming>> {
        let mut chunk = ready!(self.inner.poll_data(cx))?;
        if let (Some(scan), Some(chunk)) = (&mut self.scan, &mut chunk) {
            if !scan.headed {
                // A slice keeps its whole packet alive: copy it out, and count
                // what a tiny one costs besides its bytes.
                *chunk = Bytes::copy_from_slice(chunk);
                if let Some(held) = &mut self.held {
                    if !held.add(chunk.len() + 64) {
                        let error_code = Code::H3_REQUEST_REJECTED.value();
                        self.inner.stop_sending(error_code);
                        return Poll::Ready(Err(StreamErrorIncoming::StreamTerminated {
                            error_code,
                        }));
                    }
                }
            }
            if !scan.accepts(chunk) {
                let error_code = Code::H3_EXCESSIVE_LOAD.value();
                self.inner.stop_sending(error_code);
                return Poll::Ready(Err(StreamErrorIncoming::StreamTerminated { error_code }));
            }
        }
        Poll::Ready(Ok(chunk))
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.inner.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.inner.recv_id()
    }
}

/// Follows the frame boundaries of a request stream.
struct Scan {
    max_head: u64,
    /// The type and length varints of the next frame, so far.
    head: [u8; 16],
    have: usize,
    /// Payload left of the current frame.
    skip: u64,
    /// A unidirectional stream whose type is still to come, or is control.
    uni: bool,
    typed: bool,
    /// The header block is complete.
    headed: bool,
}

impl Scan {
    fn new(max_head: u64) -> Self {
        Self {
            max_head,
            head: [0; 16],
            have: 0,
            skip: 0,
            uni: false,
            typed: true,
            headed: false,
        }
    }

    /// For a unidirectional stream: only the control stream has frames.
    fn control(max_head: u64) -> Self {
        Self {
            uni: true,
            typed: false,
            ..Self::new(max_head)
        }
    }

    /// `false` once a header block declares more than `max_head`.
    fn accepts(&mut self, mut bytes: &[u8]) -> bool {
        while let Some(&byte) = bytes.first() {
            if self.skip > 0 {
                let take = self.skip.min(bytes.len() as u64);
                bytes = &bytes[take as usize..];
                self.skip -= take;
                self.headed |= self.skip == 0 && self.head[0] == HEADERS as u8;
                continue;
            }
            self.head[self.have] = byte;
            self.have += 1;
            bytes = &bytes[1..];
            let head = &self.head[..self.have];
            if !self.typed {
                let Some((ty, _)) = varint(head) else {
                    continue;
                };
                self.typed = true;
                self.have = 0;
                if ty != u64::from(CONTROL_STREAM) {
                    self.uni = false;
                    self.skip = u64::MAX;
                }
                continue;
            }
            let Some((ty, used)) = varint(head) else {
                continue;
            };
            let Some((len, _)) = varint(&head[used..]) else {
                continue;
            };
            if (self.uni || ty == HEADERS || ty == PUSH_PROMISE) && len > self.max_head {
                return false;
            }
            self.skip = len;
            self.have = 0;
        }
        true
    }
}

/// A QUIC variable-length integer and the bytes it took, once all are there.
fn varint(bytes: &[u8]) -> Option<(u64, usize)> {
    let len = 1 << (bytes.first()? >> 6);
    let rest = bytes.get(1..len)?;
    let first = u64::from(bytes[0] & 0x3f);
    Some((rest.iter().fold(first, |v, b| v << 8 | u64::from(*b)), len))
}

pub(super) struct Bidi<B: Buf> {
    send: Send<B>,
    recv: Recv,
}

impl<B: Buf> Bidi<B> {
    /// A stream this side opened; a server using h3 opens none.
    fn opened(stream: h3_quinn::BidiStream<B>, gate: Arc<Gate>) -> Self {
        let (send, inner) = quic::BidiStream::split(stream);
        Self {
            send: Send::new(send, gate),
            recv: Recv {
                inner,
                scan: None,
                held: None,
            },
        }
    }
}

impl<B: Buf> quic::BidiStream<B> for Bidi<B> {
    type SendStream = Send<B>;
    type RecvStream = Recv;

    fn split(self) -> (Send<B>, Recv) {
        (self.send, self.recv)
    }
}

impl<B: Buf> quic::SendStream<B> for Bidi<B> {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_ready(cx)
    }

    fn send_data<D: Into<WriteBuf<B>>>(&mut self, data: D) -> Result<(), StreamErrorIncoming> {
        self.send.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.send.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.send.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.send.send_id()
    }
}

impl<B: Buf> quic::RecvStream for Bidi<B> {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Bytes>, StreamErrorIncoming>> {
        self.recv.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.recv.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.recv.recv_id()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_control_frame_is_judged_by_its_length_whatever_the_type_encoding() {
        // Control stream type (long form), then SETTINGS declaring 9.
        assert!(!Scan::control(8).accepts(&[0x40, 0x00, 0x04, 0x09]));
        assert!(Scan::control(9).accepts(&[0x00, 0x04, 0x09]));
        // A QPACK stream carries no frames.
        assert!(Scan::control(8).accepts(&[0x02, 0x04, 0x09]));
    }

    #[test]
    fn a_header_block_is_judged_by_its_length_however_the_bytes_arrive() {
        // DATA of 3, then HEADERS declaring 9.
        let bytes = [0x00, 0x03, b'a', b'b', b'c', 0x01, 0x40, 0x09];
        for split in 0..bytes.len() {
            let mut scan = Scan::new(8);
            let (a, b) = bytes.split_at(split);
            assert!(!(scan.accepts(a) && scan.accepts(b)), "split at {split}");
            let mut scan = Scan::new(9);
            assert!(scan.accepts(a) && scan.accepts(b), "split at {split}");
        }
    }
}
