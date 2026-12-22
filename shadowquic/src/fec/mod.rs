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
use tracing::{Instrument, info};

use crate::{
    AnyUdpRecv, AnyUdpSend, UdpRecv, UdpSend, UdpSession, config::FecCfg, error::SError,
    msgs::socks5::SocksAddr,
};

pub use codec::{FEC_HEADER_LEN, MAX_BLOCK_ID, effective_parity_count};
pub use reed_solomon::ReedSolomonCodebook;

use codec::{EncodedPacket, MultiAddrFecDecoder, MultiAddrFecEncoder};

#[cfg(target_has_atomic = "64")]
mod atomic {
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Debug, Default)]
    pub(super) struct CounterU64(AtomicU64);

    impl CounterU64 {
        #[inline]
        pub fn add(&self, n: u64) {
            self.0.fetch_add(n, Ordering::Relaxed);
        }

        #[inline]
        pub fn load(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }
}

#[cfg(all(not(target_has_atomic = "64"), feature = "statistics"))]
mod atomic {
    use portable_atomic::{AtomicU64, Ordering};

    #[derive(Debug, Default)]
    pub(super) struct CounterU64(AtomicU64);

    impl CounterU64 {
        #[inline]
        pub fn add(&self, n: u64) {
            self.0.fetch_add(n, Ordering::Relaxed);
        }

        #[inline]
        pub fn load(&self) -> u64 {
            self.0.load(Ordering::Relaxed)
        }
    }
}

#[cfg(all(not(target_has_atomic = "64"), not(feature = "statistics")))]
mod atomic {
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    pub(super) struct CounterU64(Mutex<u64>);

    impl CounterU64 {
        #[inline]
        pub fn add(&self, n: u64) {
            *self.0.lock().unwrap() += n;
        }

        #[inline]
        pub fn load(&self) -> u64 {
            *self.0.lock().unwrap()
        }
    }
}

/// Point-in-time snapshot of UDP FEC symbol counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FecStats {
    pub source_sent: u64,
    pub parity_sent: u64,
    pub source_received: u64,
    pub source_recovered: u64,
}

/// Thread-safe counter tracking FEC symbols sent, received, and recovered.
#[derive(Debug, Default)]
pub struct FecCounter {
    source_sent: atomic::CounterU64,
    parity_sent: atomic::CounterU64,
    source_received: atomic::CounterU64,
    source_recovered: atomic::CounterU64,
}

impl FecCounter {
    pub fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub fn source_sent(&self) -> u64 {
        self.source_sent.load()
    }

    #[inline]
    pub fn parity_sent(&self) -> u64 {
        self.parity_sent.load()
    }

    #[inline]
    pub fn source_received(&self) -> u64 {
        self.source_received.load()
    }

    #[inline]
    pub fn source_recovered(&self) -> u64 {
        self.source_recovered.load()
    }

    pub fn snapshot(&self) -> FecStats {
        FecStats {
            source_sent: self.source_sent(),
            parity_sent: self.parity_sent(),
            source_received: self.source_received(),
            source_recovered: self.source_recovered(),
        }
    }

    #[inline]
    fn record_sent(&self, is_parity: bool) {
        if is_parity {
            self.parity_sent.add(1);
        } else {
            self.source_sent.add(1);
        }
    }

    #[inline]
    fn record_decoded(&self, source_received: u64, source_recovered: u64) {
        if source_received > 0 {
            self.source_received.add(source_received);
        }
        if source_recovered > 0 {
            self.source_recovered.add(source_recovered);
        }
    }
}

struct SessionCounterGuard {
    session: FecCounter,
    total: Arc<FecCounter>,
}

impl SessionCounterGuard {
    fn new(total: Arc<FecCounter>) -> Arc<Self> {
        Arc::new(Self {
            session: FecCounter::new(),
            total,
        })
    }

    #[inline]
    fn record_sent(&self, is_parity: bool) {
        self.session.record_sent(is_parity);
        self.total.record_sent(is_parity);
    }

    #[inline]
    fn record_decoded(&self, source_received: u64, source_recovered: u64) {
        self.session
            .record_decoded(source_received, source_recovered);
        self.total.record_decoded(source_received, source_recovered);
    }
}

impl Drop for SessionCounterGuard {
    fn drop(&mut self) {
        let stats = self.session.snapshot();
        if stats.source_sent > 0
            || stats.parity_sent > 0
            || stats.source_received > 0
            || stats.source_recovered > 0
        {
            info!(
                event = "fec:session_stats",
                source_sent = stats.source_sent,
                parity_sent = stats.parity_sent,
                source_received = stats.source_received,
                source_recovered = stats.source_recovered,
                "udp fec session stats",
            );
        }
    }
}

#[derive(Clone)]
enum CounterSink {
    Total(Arc<FecCounter>),
    Session(Arc<SessionCounterGuard>),
}

impl CounterSink {
    #[inline]
    fn record_sent(&self, is_parity: bool) {
        match self {
            Self::Total(c) => c.record_sent(is_parity),
            Self::Session(g) => g.record_sent(is_parity),
        }
    }

    #[inline]
    fn record_decoded(&self, source_received: u64, source_recovered: u64) {
        match self {
            Self::Total(c) => c.record_decoded(source_received, source_recovered),
            Self::Session(g) => g.record_decoded(source_received, source_recovered),
        }
    }

    #[inline]
    fn total_counter(&self) -> &Arc<FecCounter> {
        match self {
            Self::Total(c) => c,
            Self::Session(g) => &g.total,
        }
    }
}

/// Shared, pre-validated FEC parameters, codebook, and cumulative symbol counter.
#[derive(Clone, Debug)]
pub struct FecConfig {
    codebook: Arc<ReedSolomonCodebook>,
    flush_timeout: Duration,
    counter: Arc<FecCounter>,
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
                    counter: Arc::new(FecCounter::new()),
                })
            }
        }
    }

    pub fn reed_solomon(n: u8, k: u8, flush_timeout: Duration) -> Result<Self, SError> {
        let codebook = Arc::new(ReedSolomonCodebook::new(n, k)?);
        Ok(Self {
            codebook,
            flush_timeout,
            counter: Arc::new(FecCounter::new()),
        })
    }

    pub fn with_counter(mut self, counter: Arc<FecCounter>) -> Self {
        self.counter = counter;
        self
    }

    #[inline]
    pub fn codebook(&self) -> &Arc<ReedSolomonCodebook> {
        &self.codebook
    }

    #[inline]
    pub fn flush_timeout(&self) -> Duration {
        self.flush_timeout
    }

    #[inline]
    pub fn counter(&self) -> &Arc<FecCounter> {
        &self.counter
    }

    #[inline]
    pub fn stats(&self) -> FecStats {
        self.counter.snapshot()
    }

    /// Wrap a transport `(UdpSend, UdpRecv)` pair so outgoing packets are FEC-encoded
    /// and incoming FEC packets are decoded back to raw UDP payloads.
    pub fn wrap_transport(&self, send: AnyUdpSend, recv: AnyUdpRecv) -> (AnyUdpSend, AnyUdpRecv) {
        let sink = CounterSink::Session(SessionCounterGuard::new(self.counter.clone()));
        (
            Arc::new(FecEncodeSend::with_sink(send, self.clone(), sink.clone())),
            Box::new(FecDecodeRecv::with_sink(recv, self.clone(), sink)),
        )
    }

    /// Wrap an inbound [`UdpSession`] accepted from an FEC-protected transport:
    /// `session.recv` is FEC-decoded and `session.send` is FEC-encoded.
    pub fn wrap_inbound_session(&self, session: &mut UdpSession) {
        let sink = CounterSink::Session(SessionCounterGuard::new(self.counter.clone()));
        let placeholder_recv: AnyUdpRecv = Box::new(ClosedUdpRecv);
        let raw_recv = std::mem::replace(&mut session.recv, placeholder_recv);
        session.recv = Box::new(FecDecodeRecv::with_sink(
            raw_recv,
            self.clone(),
            sink.clone(),
        ));
        session.send = Arc::new(FecEncodeSend::with_sink(
            session.send.clone(),
            self.clone(),
            sink,
        ));
    }

    /// Wrap an outbound [`UdpSession`] before handing it to an FEC-protected transport:
    /// `session.recv` is FEC-encoded and `session.send` is FEC-decoded.
    pub fn wrap_outbound_session(&self, session: &mut UdpSession) {
        let sink = CounterSink::Session(SessionCounterGuard::new(self.counter.clone()));
        let placeholder_recv: AnyUdpRecv = Box::new(ClosedUdpRecv);
        let raw_recv = std::mem::replace(&mut session.recv, placeholder_recv);
        session.recv = Box::new(FecEncodeRecv::with_sink(
            raw_recv,
            self.clone(),
            sink.clone(),
        ));
        session.send = Arc::new(FecDecodeSend::with_sink(
            session.send.clone(),
            self.clone(),
            sink,
        ));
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
    counter: CounterSink,
}

impl<S: UdpSend + ?Sized + 'static> FecEncodeSend<S> {
    pub fn new(inner: Arc<S>, config: FecConfig) -> Self {
        let sink = CounterSink::Total(config.counter.clone());
        Self::with_sink(inner, config, sink)
    }

    fn with_sink(inner: Arc<S>, config: FecConfig, counter: CounterSink) -> Self {
        let encoder = Arc::new(Mutex::new(MultiAddrFecEncoder::new(
            config.codebook,
            config.flush_timeout,
        )));
        let notify = Arc::new(Notify::new());
        let weak_inner = Arc::downgrade(&inner);
        let encoder_bg = encoder.clone();
        let notify_bg = notify.clone();
        let counter_bg = counter.clone();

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
                        if inner.send_to(pkt.bytes, addr).await.is_err() {
                            break;
                        }
                        counter_bg.record_sent(pkt.is_parity);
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
            counter,
        }
    }

    #[inline]
    pub fn counter(&self) -> &Arc<FecCounter> {
        self.counter.total_counter()
    }

    #[inline]
    pub fn stats(&self) -> FecStats {
        self.counter().snapshot()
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
            self.inner.send_to(pkt.bytes, addr.clone()).await?;
            self.counter.record_sent(pkt.is_parity);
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
    counter: CounterSink,
}

impl<R: UdpRecv + ?Sized + 'static> FecDecodeRecv<R> {
    pub fn new(inner: Box<R>, config: FecConfig) -> Self {
        let sink = CounterSink::Total(config.counter.clone());
        Self::with_sink(inner, config, sink)
    }

    fn with_sink(inner: Box<R>, config: FecConfig, counter: CounterSink) -> Self {
        Self {
            inner,
            decoder: MultiAddrFecDecoder::new(config.codebook),
            pending: VecDeque::new(),
            counter,
        }
    }

    #[inline]
    pub fn counter(&self) -> &Arc<FecCounter> {
        self.counter.total_counter()
    }

    #[inline]
    pub fn stats(&self) -> FecStats {
        self.counter().snapshot()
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
            let decoded = self.decoder.decode(fec_pkt, &addr);
            self.counter
                .record_decoded(decoded.source_received, decoded.source_recovered);
            let mut outputs = decoded.packets.into_iter();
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
    pending: VecDeque<(EncodedPacket, SocksAddr)>,
    terminal_err: Option<SError>,
    counter: CounterSink,
}

impl FecEncodeRecv {
    pub fn new<R: UdpRecv + ?Sized + 'static>(inner: Box<R>, config: FecConfig) -> Self {
        let sink = CounterSink::Total(config.counter.clone());
        Self::with_sink(inner, config, sink)
    }

    fn with_sink<R: UdpRecv + ?Sized + 'static>(
        mut inner: Box<R>,
        config: FecConfig,
        counter: CounterSink,
    ) -> Self {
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
            counter,
        }
    }

    #[inline]
    pub fn counter(&self) -> &Arc<FecCounter> {
        self.counter.total_counter()
    }

    #[inline]
    pub fn stats(&self) -> FecStats {
        self.counter().snapshot()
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
            if let Some((pkt, addr)) = self.pending.pop_front() {
                self.counter.record_sent(pkt.is_parity);
                return Ok((pkt.bytes, addr));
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
                        self.counter.record_sent(first.is_parity);
                        return Ok((first.bytes, addr));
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
    counter: CounterSink,
}

impl<S: UdpSend + ?Sized + 'static> FecDecodeSend<S> {
    pub fn new(inner: Arc<S>, config: FecConfig) -> Self {
        let sink = CounterSink::Total(config.counter.clone());
        Self::with_sink(inner, config, sink)
    }

    fn with_sink(inner: Arc<S>, config: FecConfig, counter: CounterSink) -> Self {
        Self {
            inner,
            decoder: Mutex::new(MultiAddrFecDecoder::new(config.codebook)),
            counter,
        }
    }

    #[inline]
    pub fn counter(&self) -> &Arc<FecCounter> {
        self.counter.total_counter()
    }

    #[inline]
    pub fn stats(&self) -> FecStats {
        self.counter().snapshot()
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
        let decoded = self.decoder.lock().unwrap().decode(buf, &addr);
        self.counter
            .record_decoded(decoded.source_received, decoded.source_recovered);
        let mut outputs = decoded.packets;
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
