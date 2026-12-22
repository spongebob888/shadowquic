//! Per-`SocksAddr` systematic UDP Forward Error Correction (FEC) wrappers for
//! [`UdpRecv`] and [`UdpSend`].

mod codec;
mod reed_solomon;
#[cfg(test)]
mod tests;

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use tokio::{
    sync::{Notify, mpsc},
    task::AbortHandle,
    time::Instant,
};
use tracing::Instrument;

use crate::{
    AnyUdpRecv, AnyUdpSend, UdpRecv, UdpSend, UdpSession, config::FecCfg, error::SError,
    msgs::socks5::SocksAddr,
};

pub use codec::{FEC_HEADER_LEN, MAX_BLOCK_ID, effective_parity_count};
pub use reed_solomon::ReedSolomonCodebook;

use codec::{MultiAddrFecDecoder, MultiAddrFecEncoder};

/// Shared, pre-validated FEC parameters and codebook.
#[derive(Clone, Debug)]
pub struct FecConfig {
    codebook: Arc<ReedSolomonCodebook>,
    flush_timeout: Duration,
}

impl FecConfig {
    pub fn from_cfg(cfg: &FecCfg) -> Result<Self, SError> {
        match cfg {
            FecCfg::ReedSolomon(rs) => {
                rs.validate()?;
                let codebook = Arc::new(ReedSolomonCodebook::new(rs.n, rs.k)?);
                Ok(Self {
                    codebook,
                    flush_timeout: Duration::from_millis(*rs.flush_timeout),
                })
            }
        }
    }

    pub fn reed_solomon(n: u8, k: u8, flush_timeout: Duration) -> Result<Self, SError> {
        let codebook = Arc::new(ReedSolomonCodebook::new(n, k)?);
        Ok(Self {
            codebook,
            flush_timeout,
        })
    }

    #[inline]
    pub fn codebook(&self) -> &Arc<ReedSolomonCodebook> {
        &self.codebook
    }

    #[inline]
    pub fn flush_timeout(&self) -> Duration {
        self.flush_timeout
    }

    /// Wrap a transport `(UdpSend, UdpRecv)` pair so outgoing packets are FEC-encoded
    /// and incoming FEC packets are decoded back to raw UDP payloads.
    pub fn wrap_transport(&self, send: AnyUdpSend, recv: AnyUdpRecv) -> (AnyUdpSend, AnyUdpRecv) {
        (
            Arc::new(FecEncodeSend::new(send, self.clone())),
            Box::new(FecDecodeRecv::new(recv, self.clone())),
        )
    }

    /// Wrap an inbound [`UdpSession`] accepted from an FEC-protected transport:
    /// `session.recv` is FEC-decoded and `session.send` is FEC-encoded.
    pub fn wrap_inbound_session(&self, session: &mut UdpSession) {
        let placeholder_recv: AnyUdpRecv = Box::new(ClosedUdpRecv);
        let raw_recv = std::mem::replace(&mut session.recv, placeholder_recv);
        session.recv = Box::new(FecDecodeRecv::new(raw_recv, self.clone()));
        session.send = Arc::new(FecEncodeSend::new(session.send.clone(), self.clone()));
    }

    /// Wrap an outbound [`UdpSession`] before handing it to an FEC-protected transport:
    /// `session.recv` is FEC-encoded and `session.send` is FEC-decoded.
    pub fn wrap_outbound_session(&self, session: &mut UdpSession) {
        let placeholder_recv: AnyUdpRecv = Box::new(ClosedUdpRecv);
        let raw_recv = std::mem::replace(&mut session.recv, placeholder_recv);
        session.recv = Box::new(FecEncodeRecv::new(raw_recv, self.clone()));
        session.send = Arc::new(FecDecodeSend::new(session.send.clone(), self.clone()));
    }
}

struct ClosedUdpRecv;

#[async_trait]
impl UdpRecv for ClosedUdpRecv {
    async fn recv_from(&mut self) -> Result<(Bytes, SocksAddr), SError> {
        Err(SError::OutboundUnavailable)
    }
}

/// [`UdpSend`] wrapper that encodes outgoing UDP packets with systematic FEC per [`SocksAddr`]
/// and flushes partial blocks after `flush_timeout`.
pub struct FecEncodeSend<S: UdpSend + ?Sized + 'static = dyn UdpSend> {
    inner: Arc<S>,
    encoder: Arc<Mutex<MultiAddrFecEncoder>>,
    notify: Arc<Notify>,
    flush_abort: AbortHandle,
}

impl<S: UdpSend + ?Sized + 'static> FecEncodeSend<S> {
    pub fn new(inner: Arc<S>, config: FecConfig) -> Self {
        let encoder = Arc::new(Mutex::new(MultiAddrFecEncoder::new(
            config.codebook,
            config.flush_timeout,
        )));
        let notify = Arc::new(Notify::new());
        let weak_inner = Arc::downgrade(&inner);
        let encoder_bg = encoder.clone();
        let notify_bg = notify.clone();

        let join_handle = tokio::spawn(
            async move {
                loop {
                    let next_deadline = encoder_bg.lock().unwrap().next_deadline();
                    match next_deadline {
                        Some(deadline) => {
                            tokio::select! {
                                _ = tokio::time::sleep_until(deadline) => {}
                                _ = notify_bg.notified() => continue,
                            }
                        }
                        None => {
                            notify_bg.notified().await;
                            continue;
                        }
                    }

                    let Some(inner) = weak_inner.upgrade() else {
                        break;
                    };
                    let expired = encoder_bg.lock().unwrap().flush_expired(Instant::now());
                    for (pkt, addr) in expired {
                        if inner.send_to(pkt, addr).await.is_err() {
                            break;
                        }
                    }
                }
            }
            .in_current_span(),
        );

        Self {
            inner,
            encoder,
            notify,
            flush_abort: join_handle.abort_handle(),
        }
    }
}

impl<S: UdpSend + ?Sized + 'static> Drop for FecEncodeSend<S> {
    fn drop(&mut self) {
        self.flush_abort.abort();
    }
}

#[async_trait]
impl<S: UdpSend + ?Sized + 'static> UdpSend for FecEncodeSend<S> {
    async fn send_to(&self, buf: Bytes, addr: SocksAddr) -> Result<usize, SError> {
        let payload_len = buf.len();
        let (packets, arm_timer) = {
            let mut enc = self.encoder.lock().unwrap();
            let before = enc.next_deadline();
            let packets = enc.encode(buf, &addr, Instant::now())?;
            let after = enc.next_deadline();
            (packets, after != before && after.is_some())
        };
        if arm_timer {
            self.notify.notify_one();
        }
        for pkt in packets {
            self.inner.send_to(pkt, addr.clone()).await?;
        }
        Ok(payload_len)
    }
}

/// [`UdpRecv`] wrapper that decodes incoming FEC packets per [`SocksAddr`] back into
/// original UDP packets.
pub struct FecDecodeRecv<R: UdpRecv + ?Sized + 'static = dyn UdpRecv> {
    inner: Box<R>,
    decoder: MultiAddrFecDecoder,
    pending: VecDeque<(Bytes, SocksAddr)>,
}

impl<R: UdpRecv + ?Sized + 'static> FecDecodeRecv<R> {
    pub fn new(inner: Box<R>, config: FecConfig) -> Self {
        Self {
            inner,
            decoder: MultiAddrFecDecoder::new(config.codebook),
            pending: VecDeque::new(),
        }
    }
}

#[async_trait]
impl<R: UdpRecv + ?Sized + 'static> UdpRecv for FecDecodeRecv<R> {
    async fn recv_from(&mut self) -> Result<(Bytes, SocksAddr), SError> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Ok(item);
            }
            let (fec_pkt, addr) = self.inner.recv_from().await?;
            let mut outputs = self.decoder.decode(fec_pkt, &addr).into_iter();
            if let Some(first) = outputs.next() {
                for rest in outputs {
                    self.pending.push_back((rest, addr.clone()));
                }
                return Ok((first, addr));
            }
        }
    }
}

/// [`UdpRecv`] wrapper that reads raw UDP packets from an inner [`UdpRecv`] and emits
/// FEC-encoded source and parity packets per [`SocksAddr`], flushing partial blocks after
/// `flush_timeout` without cancelling in-flight `inner.recv_from()` futures.
pub struct FecEncodeRecv {
    rx: mpsc::Receiver<Result<(Bytes, SocksAddr), SError>>,
    reader_abort: AbortHandle,
    encoder: MultiAddrFecEncoder,
    pending: VecDeque<(Bytes, SocksAddr)>,
    terminal_err: Option<SError>,
}

impl FecEncodeRecv {
    pub fn new<R: UdpRecv + ?Sized + 'static>(mut inner: Box<R>, config: FecConfig) -> Self {
        let (tx, rx) = mpsc::channel(1);
        let join_handle = tokio::spawn(
            async move {
                loop {
                    let item = inner.recv_from().await;
                    let is_err = item.is_err();
                    if tx.send(item).await.is_err() || is_err {
                        break;
                    }
                }
            }
            .in_current_span(),
        );
        Self {
            rx,
            reader_abort: join_handle.abort_handle(),
            encoder: MultiAddrFecEncoder::new(config.codebook, config.flush_timeout),
            pending: VecDeque::new(),
            terminal_err: None,
        }
    }
}

impl Drop for FecEncodeRecv {
    fn drop(&mut self) {
        self.reader_abort.abort();
    }
}

#[async_trait]
impl UdpRecv for FecEncodeRecv {
    async fn recv_from(&mut self) -> Result<(Bytes, SocksAddr), SError> {
        loop {
            if let Some(item) = self.pending.pop_front() {
                return Ok(item);
            }
            if let Some(err) = self.terminal_err.take() {
                return Err(err);
            }

            let next_deadline = self.encoder.next_deadline();
            let recv_item = match next_deadline {
                Some(deadline) => {
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep_until(deadline) => {
                            for item in self.encoder.flush_expired(Instant::now()) {
                                self.pending.push_back(item);
                            }
                            continue;
                        }
                        res = self.rx.recv() => res,
                    }
                }
                None => self.rx.recv().await,
            };

            match recv_item {
                Some(Ok((payload, addr))) => {
                    let packets = self.encoder.encode(payload, &addr, Instant::now())?;
                    let mut iter = packets.into_iter();
                    if let Some(first) = iter.next() {
                        for rest in iter {
                            self.pending.push_back((rest, addr.clone()));
                        }
                        return Ok((first, addr));
                    }
                }
                Some(Err(err)) => {
                    for item in self.encoder.flush_all() {
                        self.pending.push_back(item);
                    }
                    if self.pending.is_empty() {
                        return Err(err);
                    }
                    self.terminal_err = Some(err);
                }
                None => {
                    for item in self.encoder.flush_all() {
                        self.pending.push_back(item);
                    }
                    if self.pending.is_empty() {
                        return Err(SError::OutboundUnavailable);
                    }
                    self.terminal_err = Some(SError::OutboundUnavailable);
                }
            }
        }
    }
}

/// [`UdpSend`] wrapper that accepts FEC-encoded packets, decodes them per [`SocksAddr`],
/// and forwards original and recovered UDP packets to the inner [`UdpSend`].
pub struct FecDecodeSend<S: UdpSend + ?Sized + 'static = dyn UdpSend> {
    inner: Arc<S>,
    decoder: Mutex<MultiAddrFecDecoder>,
}

impl<S: UdpSend + ?Sized + 'static> FecDecodeSend<S> {
    pub fn new(inner: Arc<S>, config: FecConfig) -> Self {
        Self {
            inner,
            decoder: Mutex::new(MultiAddrFecDecoder::new(config.codebook)),
        }
    }
}

struct FlushRecoveredGuard<S: UdpSend + ?Sized + 'static> {
    inner: Arc<S>,
    addr: SocksAddr,
    remaining: VecDeque<Bytes>,
}

impl<S: UdpSend + ?Sized + 'static> Drop for FlushRecoveredGuard<S> {
    fn drop(&mut self) {
        if self.remaining.is_empty() {
            return;
        }
        let inner = self.inner.clone();
        let addr = self.addr.clone();
        let remaining = std::mem::take(&mut self.remaining);
        tokio::spawn(
            async move {
                for pkt in remaining {
                    if inner.send_to(pkt, addr.clone()).await.is_err() {
                        break;
                    }
                }
            }
            .in_current_span(),
        );
    }
}

#[async_trait]
impl<S: UdpSend + ?Sized + 'static> UdpSend for FecDecodeSend<S> {
    async fn send_to(&self, buf: Bytes, addr: SocksAddr) -> Result<usize, SError> {
        let input_len = buf.len();
        let mut outputs = self.decoder.lock().unwrap().decode(buf, &addr);
        match outputs.len() {
            0 => Ok(input_len),
            1 => {
                let pkt = outputs.pop().unwrap();
                self.inner.send_to(pkt, addr).await?;
                Ok(input_len)
            }
            _ => {
                let mut guard = FlushRecoveredGuard {
                    inner: self.inner.clone(),
                    addr: addr.clone(),
                    remaining: VecDeque::from(outputs),
                };
                while let Some(pkt) = guard.remaining.front().cloned() {
                    let res = self.inner.send_to(pkt, addr.clone()).await;
                    guard.remaining.pop_front();
                    if let Err(err) = res {
                        guard.remaining.clear();
                        return Err(err);
                    }
                }
                Ok(input_len)
            }
        }
    }
}
