//! This module is shared by sunnyquic and shadowquic
//! It handles the general tcp/udp proxying logic over quic connection
//! It contains an optional authentication feature for sunnyquic only

use std::{
    collections::{
        HashMap,
        hash_map::{self, Entry},
    },
    io::Cursor,
    mem::replace,
    ops::Deref,
    sync::{Arc, atomic::AtomicU16},
    time::{Duration, Instant},
};

use bytes::{BufMut, Bytes, BytesMut};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::{
        Mutex, RwLock, SetOnce,
        watch::{Receiver, Sender, channel},
    },
    task::JoinSet,
};
use tracing::{Instrument, Level, debug, error, event, info, trace};

use crate::{
    AnyUdpRecv, AnyUdpSend, UdpSend, UdpSendExt,
    config::FecDirectionCfg,
    error::{SError, SResult},
    msgs::{
        SDecode, SEncode,
        socks5::SocksAddr,
        squic::{
            ConnStats, FECStats, SQPacketDatagramHeader, SQReq, SQUdpControlHeader, SunnyCredential,
        },
    },
    quic::{QuicConnection, SQConnTrait},
};

pub mod inbound;
pub mod outbound;

#[cfg(test)]
mod udp_recv_tests;

/// SQuic connection, it is shared by shadowquic and sunnyquic and is a wrapper of quic connection.
/// It contains a connection object and two ID store for managing UDP sockets.
/// The IDStore stores the mapping between ids and the destionation addresses as well as associated sockets
#[derive(Clone)]
pub struct SQConn<T: QuicConnection>(Arc<SQConnInner<T>>);

pub struct SQConnInner<T: QuicConnection> {
    pub(crate) conn: T,
    pub authed: SetOnce<SResult<String>>,
    pub(crate) send_id_store: IDStore<()>,
    pub(crate) recv_id_store: IDStore<(AnyUdpSend, SocksAddr)>,
    /// Latest successful peer stats response and the time it was received.
    pub stats: Mutex<Option<SQConnStats>>,
    /// Serialize remote refreshes without blocking readers of the cached sample.
    pub(crate) stats_refresh: Mutex<()>,
    /// Instant the connection established.
    pub birth_time: Instant,
    pub bg_tasks: Arc<JoinSet<()>>,
}

impl<T: QuicConnection> SQConn<T> {
    pub(crate) fn new(conn: T, authed: SetOnce<SResult<String>>) -> SQConn<T> {
        SQConn(Arc::new(SQConnInner {
            conn,
            authed,
            send_id_store: Default::default(),
            recv_id_store: IDStore {
                id_counter: Default::default(),
                inner: Default::default(),
            },
            stats: Default::default(),
            stats_refresh: Default::default(),
            birth_time: Instant::now(),
            bg_tasks: Default::default(),
        }))
    }
}

impl<T: SQConnTrait> SQConn<T> {
    pub(crate) fn start_initial_adaptive_fec(&self, tx: Option<FecDirectionCfg>) {
        if let Some(tx) = tx.filter(|tx| tx.is_initial() && tx.adaptive)
            && let Some((n, k)) = tx.resolved_dimensions()
        {
            self.start_adaptive_fec(n, k, Duration::from_millis(*tx.effective_flush_timeout()));
        }
    }

    /// Adjust the local TX repair count without renegotiating the code or the RX direction.
    fn start_adaptive_fec(&self, n: u8, k: u8, flush_timeout: Duration) {
        let max_repairs = n.saturating_sub(k);
        if max_repairs <= 1 {
            return;
        }

        // Do not keep the connection alive just to sample it.
        let conn = Arc::downgrade(&self.0);
        tokio::spawn(
            async move {
                let mut interval = tokio::time::interval(Duration::from_secs(2));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut control = AdaptiveFecControl::new();
                let mut repairs = max_repairs;
                loop {
                    interval.tick().await;
                    let Some(conn) = conn.upgrade().filter(|c| c.conn.close_reason().is_none())
                    else {
                        break;
                    };
                    let (Some(path), Some(_fec)) =
                        (conn.conn.get_conn_stats(), conn.conn.get_fec_stats())
                    else {
                        break;
                    };
                    if !control.on_tick(path.sent_packets, path.lost_packets) {
                        continue;
                    }
                    let next = control.repair_count(k, n);
                    if next != repairs {
                        if let Err(error) =
                            conn.conn
                                .enable_fec_transmit(n, k, flush_timeout, Some(next))
                        {
                            debug!(
                                event = "fec:adaptive_update_failed",
                                ?error,
                                "unable to change FEC repair count"
                            );
                            break;
                        }
                        debug!(
                            event = "fec:adaptive_updated",
                            previous = repairs,
                            repair_symbols = next,
                            packet_loss = control.packet_loss(),
                            "changed FEC repair count"
                        );
                        repairs = next;
                    }
                }
            }
            .in_current_span(),
        );
    }
}

struct AdaptiveFecControl {
    packet_loss: f32,
    baseline: Option<(u64, u64)>,
}

impl AdaptiveFecControl {
    fn new() -> Self {
        Self {
            packet_loss: 0.0,
            baseline: None,
        }
    }

    /// Return whether this tick produced a new loss estimate.
    fn on_tick(&mut self, sent: u64, lost: u64) -> bool {
        const MIN_DELTA: u64 = 50;
        const ALPHA_UP: f32 = 0.2;
        const ALPHA_DOWN: f32 = 0.05;

        let sample = (sent, lost);
        let Some((last_sent, last_lost)) = self.baseline else {
            self.baseline = Some(sample);
            return false;
        };
        if sent < last_sent || lost < last_lost {
            self.baseline = Some(sample);
            return false;
        }
        let delta_sent = sent - last_sent;
        // Accumulate small samples across ticks while FEC is active.
        if delta_sent < MIN_DELTA {
            return false;
        }
        self.baseline = Some(sample);
        // QUIC may report packets from an earlier window as lost in this one.
        debug_assert!(lost >= last_lost);
        let delta_lost = lost - last_lost;
        let rate_sample = delta_lost as f32 / delta_sent as f32;
        let alpha = if rate_sample > self.packet_loss {
            ALPHA_UP
        } else {
            ALPHA_DOWN
        };
        self.packet_loss += alpha * (rate_sample - self.packet_loss);
        true
    }

    fn packet_loss(&self) -> f32 {
        self.packet_loss
    }

    fn repair_count(&self, k: u8, n: u8) -> u8 {
        (1.1 * self.packet_loss() * f32::from(n))
            .ceil()
            .clamp(1.0, f32::from(n - k)) as u8
    }
}

#[cfg(test)]
#[test]
fn adaptive_fec_smooths_loss_and_bounds_repair_counts() {
    let mut control = AdaptiveFecControl::new();
    assert!(!control.on_tick(100, 20));
    assert_eq!(control.repair_count(64, 100), 1);

    assert!(control.on_tick(200, 60));
    assert!((control.packet_loss() - 0.08).abs() < 1e-6);
    assert_eq!(control.repair_count(64, 100), 9);
    assert_eq!(control.repair_count(95, 100), 5);

    assert!(control.on_tick(300, 60));
    assert!((control.packet_loss() - 0.076).abs() < 1e-6);
}

#[cfg(test)]
#[test]
fn adaptive_fec_accumulates_small_samples_without_reusing_consumed_counters() {
    let mut control = AdaptiveFecControl::new();
    assert!(!control.on_tick(100, 20));
    assert!(!control.on_tick(130, 30));
    assert!(control.on_tick(150, 40));
    assert!((control.packet_loss() - 0.08).abs() < 1e-6);

    assert!(!control.on_tick(190, 45));
    assert!(control.on_tick(200, 45));
    assert!((control.packet_loss() - 0.084).abs() < 1e-6);
}

#[cfg(test)]
#[test]
fn adaptive_fec_skips_idle_ticks_and_rebases_after_counter_resets() {
    let mut control = AdaptiveFecControl::new();
    assert!(!control.on_tick(100, 20));
    assert!(!control.on_tick(100, 20));
    assert!(!control.on_tick(110, 20));
    assert!(!control.on_tick(0, 0));
    assert_eq!(control.packet_loss(), 0.0);

    assert!(control.on_tick(50, 50));
    assert!((control.packet_loss() - 0.2).abs() < 1e-6);
}

impl<T: QuicConnection> Deref for SQConn<T> {
    type Target = SQConnInner<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: QuicConnection> Deref for SQConnInner<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.conn
    }
}

#[derive(Clone)]
pub struct SQConnStats {
    pub uplink: ConnStats,
    pub downlink: ConnStats,
    pub fec_local: Option<FECStats>,
    pub fec_remote: Option<FECStats>,
    pub time: Instant,
    pub birth_time: Instant,
}

async fn wait_sunny_auth<T: QuicConnection>(conn: &SQConn<T>) -> SResult<String> {
    match tokio::time::timeout(Duration::from_millis(3200), conn.authed.wait()).await {
        Ok(Ok(name)) => Ok(name.clone()),
        Ok(Err(SError::SunnyAuthError(_))) => {
            Err(SError::SunnyAuthError("Wrong password/username".into()))
        }
        Err(_) => Err(SError::SunnyAuthError("timeout".into())),
        _ => unreachable!(),
    }
}

pub(crate) async fn auth_sunny<T: QuicConnection>(
    conn: &SQConn<T>,
    username: &str,
    user_hash: SunnyCredential,
) -> SResult<()> {
    if conn.authed.get().is_none() {
        let (mut send, _recv, _id) = conn.conn.open_bi().await?;
        SQReq::SQAuthenticate(user_hash).encode(&mut send).await?;
        debug!(
            event = "security:authentication_request_sent",
            "authentication request sent"
        );
        conn.authed
            .set(Ok(username.to_string()))
            .expect("repeated authentication");
    }
    Ok(())
}

pub(crate) struct NotifyBuffer {
    pub(crate) notify: Sender<()>,
    pub(crate) buffer: Vec<Bytes>,
}

// Use watch channel here. Notify is not suitable here
// see https://github.com/tokio-rs/tokio/issues/3757
type IDStoreVal<T> = Result<T, NotifyBuffer>;
/// IDStore is a thread-safe store for managing UDP sockets and their associated ids.
/// It uses a HashMap to store the mapping between ids and the destination addresses as well as associated sockets.
/// It also uses an atomic counter to generate unique ids for new sockets.
#[derive(Clone, Default)]
pub(crate) struct IDStore<T = (AnyUdpSend, SocksAddr)> {
    pub(crate) id_counter: Arc<AtomicU16>,
    pub(crate) inner: Arc<RwLock<HashMap<u16, IDStoreVal<T>>>>,
}

impl<T> IDStore<T>
where
    T: Clone,
{
    async fn get_socket_or_notify(&self, id: u16) -> Result<T, Receiver<()>> {
        if let Some(r) = self.inner.read().await.get(&id) {
            r.as_ref().map_err(|x| x.notify.subscribe()).cloned()
        } else {
            // Need to recheck
            // During change from read lock to write lock, hashmap may be modified
            match self.inner.write().await.entry(id) {
                Entry::Occupied(occupied_entry) => occupied_entry
                    .get()
                    .as_ref()
                    .map_err(|x| x.notify.subscribe())
                    .cloned(),
                Entry::Vacant(vacant_entry) => {
                    let (s, r) = channel(());
                    vacant_entry.insert(Err(NotifyBuffer {
                        notify: s,
                        buffer: Vec::new(),
                    }));
                    Err(r)
                }
            }
        }
    }
    async fn try_get_socket(&self, id: u16) -> Option<T> {
        if let Some(r) = self.inner.read().await.get(&id) {
            match r {
                Ok(s) => Some(s.clone()),
                Err(_) => None,
            }
        } else {
            None
        }
    }
    async fn get_socket_or_wait(&self, id: u16) -> Result<T, SError> {
        match self.get_socket_or_notify(id).await {
            Ok(r) => Ok(r),
            Err(mut n) => {
                // This may fail is UDP session is closed right at this moment.
                n.changed()
                    .await
                    .map_err(|_| SError::UDPSessionClosed("notify sender dropped".to_string()))?;
                //
                let ret = self
                    .try_get_socket(id)
                    .await
                    .ok_or(SError::UDPSessionClosed("UDP session closed".to_string()))?;
                Ok(ret)
            }
        }
    }
    #[allow(dead_code)]
    async fn store_socket(&self, id: u16, val: T) -> Option<Vec<Bytes>> {
        let mut h = self.inner.write().await;
        trace!(
            event = "squic:receive_socket_count",
            "receiving side alive socket number: {}",
            h.len()
        );
        let r = h.get_mut(&id);
        if let Some(s) = r {
            match s {
                Ok(_) => {
                    error!(
                        event = "squic:context_id_conflict",
                        "id:{} already exists", id
                    );
                }
                Err(_) => {
                    let notify = replace(s, Ok(val));
                    //let _ = notify.map_err(|x| x.notify_one());
                    match notify {
                        Ok(_) => {
                            panic!("should be notify"); // should never happen
                        }
                        Err(n) => {
                            n.notify.send(()).unwrap_or_else(|_| {
                                debug!(
                                    event = "squic:context_subscriber_missing",
                                    "id:{} notifier without subscriber", id
                                )
                            });
                            event!(
                                Level::TRACE,
                                event = "squic:context_notified",
                                "notify socket id:{}",
                                id
                            );
                            return Some(n.buffer);
                        }
                    }
                }
            }
        } else {
            h.insert(id, Ok(val));
        }
        None
    }
    async fn fetch_new_id(&self, val: T) -> u16 {
        let mut inner = self.inner.write().await;
        trace!(
            event = "squic:send_socket_count",
            "sending side socket number: {}",
            inner.len()
        );
        let mut r;
        loop {
            r = self
                .id_counter
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst); // Wrapping occured if overflow
            if let Entry::Vacant(e) = inner.entry(r) {
                e.insert(Ok(val));
                break;
            }
        }
        r
    }
}

impl IDStore {
    async fn feed_datagram(&self, id: u16, packet: Bytes) -> SResult<()> {
        let lock = self.inner.read().await;
        if let Some(Ok((socket, addr))) = lock.get(&id) {
            let (socket, addr) = (socket.clone(), addr.clone());
            drop(lock);
            // Nonblocking sender
            socket.try_send_to(packet, addr.clone()).await?;
            Ok(())
        } else {
            drop(lock);
            let mut lock = self.inner.write().await;
            // Need to recheck
            // During change from read lock to write lock, hashmap may be modified
            match lock.entry(id) {
                Entry::Occupied(mut entry) => match entry.get_mut() {
                    Ok((socket, addr)) => {
                        let (socket, addr) = (socket.clone(), addr.clone());
                        drop(lock);
                        // Use nonblocking style incase it blocks quic datagram dispatcher.
                        socket.try_send_to(packet, addr).await?;
                        Ok(())
                    }
                    Err(notify) => {
                        notify.buffer.push(packet);
                        Ok(())
                    }
                },
                Entry::Vacant(vacant_entry) => {
                    let (s, _r) = channel(());
                    vacant_entry.insert(Err(NotifyBuffer {
                        notify: s,
                        buffer: vec![packet],
                    }));
                    Ok(())
                }
            }
        }
    }
    async fn store_socket_with_prelude(
        &self,
        id: u16,
        val: (Arc<dyn UdpSend>, SocksAddr),
    ) -> SResult<()> {
        let mut h = self.inner.write().await;
        trace!(
            event = "squic:receive_socket_count",
            "receiving side alive socket number: {}",
            h.len()
        );
        let r = h.get_mut(&id);
        if let Some(s) = r {
            match s {
                Ok(_) => {
                    error!(
                        event = "squic:context_id_conflict",
                        "id:{} already exists", id
                    );
                }
                Err(_) => {
                    let (socket, addr) = val.clone();
                    let notify = replace(s, Ok(val));
                    // Do not drop here, socket may be release
                    // too early and udp packet order may be changed
                    // drop(h);
                    //let _ = notify.map_err(|x| x.notify_one());
                    match notify {
                        Ok(_) => {
                            panic!("should be notify"); // should never happen
                        }
                        Err(n) => {
                            for bytes in n.buffer {
                                socket.send_to(bytes, addr.clone()).await?;
                            }

                            n.notify.send(()).unwrap_or_else(|_| {
                                debug!(
                                    event = "squic:context_subscriber_missing",
                                    "id:{} notifier without subscriber", id
                                )
                            });
                            event!(
                                Level::TRACE,
                                event = "squic:context_notified",
                                "notify socket id:{}",
                                id
                            );
                        }
                    }
                }
            }
        } else {
            h.insert(id, Ok(val));
        }
        Ok(())
    }
}

/// AssociateSendSession is a session for sending UDP packets.
/// It is created for each association task
/// The local dst_map works as a inverse map from destination to id
/// When session ended, the ids created by this session will be removed from the IDStore.
struct AssociateSendSession<W: AsyncWrite> {
    id_store: IDStore<()>,
    dst_map: HashMap<SocksAddr, u16>,
    unistream_map: HashMap<SocksAddr, W>,
}
impl<W: AsyncWrite> AssociateSendSession<W> {
    pub async fn get_id_or_insert(&mut self, addr: &SocksAddr) -> (u16, bool) {
        if let Some(id) = self.dst_map.get(addr) {
            (*id, false)
        } else {
            let id = self.id_store.fetch_new_id(()).await;
            self.dst_map.insert(addr.clone(), id);
            debug!(event = "squic:send_context_id_created", context_id = id, dst = %addr, "send session insert");
            (id, true)
        }
    }
}

impl<W: AsyncWrite> Drop for AssociateSendSession<W> {
    fn drop(&mut self) {
        let id_store = self.id_store.inner.clone();
        let id_remove = self.dst_map.clone();
        tokio::spawn(
            async move {
                let mut id_store = id_store.write().await;
                let len = id_store.len();
                id_remove.values().for_each(|k| {
                    id_store.remove(k);
                });
                let decrease = len - id_store.len();
                event!(
                    Level::TRACE,
                    event = "squic:send_context_ids_removed",
                    "AssociateSendSession dropped, session id size:{}, {} ids cleaned",
                    id_remove.len(),
                    decrease
                );
            }
            .in_current_span(),
        );
    }
}
/// AssociateRecvSession is a session for receiving UDP ctrl stream.
/// It is created for each association task
/// There are two usages for id_map
/// First, it works as local cache avoiding using global store repeatedly which is more expensive
/// Second. it records ids created by this session and clean those ids when session ended.
struct AssociateRecvSession {
    id_store: IDStore<(AnyUdpSend, SocksAddr)>,
    id_map: HashMap<u16, SocksAddr>,
}
impl AssociateRecvSession {
    pub async fn store_socket(
        &mut self,
        id: u16,
        dst: SocksAddr,
        socks: AnyUdpSend,
    ) -> SResult<()> {
        if let hash_map::Entry::Vacant(e) = self.id_map.entry(id) {
            self.id_store
                .store_socket_with_prelude(id, (socks, dst.clone()))
                .await?;
            debug!(event = "squic:receive_context_id_created", context_id = id, dst = %dst, "recv session insert");
            e.insert(dst);
        }
        Ok(())
    }
}

impl Drop for AssociateRecvSession {
    fn drop(&mut self) {
        let id_store = self.id_store.inner.clone();
        let id_remove = self.id_map.clone();
        tokio::spawn(
            async move {
                let mut id_store = id_store.write().await;
                let len = id_store.len();

                id_remove.keys().for_each(|k| {
                    id_store.remove(k);
                });
                let decrease = len - id_store.len();
                event!(
                    Level::TRACE,
                    event = "squic:receive_context_ids_removed",
                    "AssociateRecvSession dropped, session id size:{}, {} ids cleaned",
                    id_remove.len(),
                    decrease
                );
            }
            .in_current_span(),
        );
    }
}

/// Handle udp packets send
/// It watches the udp socket and sends the packets to the quic connection.
/// This function is symetrical for both clients and servers.
pub async fn handle_udp_send<C: QuicConnection>(
    mut send: C::SendStream,
    udp_recv: AnyUdpRecv,
    conn: SQConn<C>,
    over_stream: bool,
) -> Result<(), SError> {
    let mut down_stream = udp_recv;
    let mut session = AssociateSendSession {
        id_store: conn.send_id_store.clone(),
        dst_map: Default::default(),
        unistream_map: Default::default(),
    };
    let quic_conn = conn.conn.clone();
    let mut trace_seq = 0_u64;
    loop {
        let (bytes, dst) = down_stream.recv_from().await?;
        let should_trace = tracing::enabled!(target: "shadowquic::squic::udp", Level::TRACE) && {
            let n = trace_seq;
            trace_seq = trace_seq.wrapping_add(1);
            n & 1023 == 0 // Trace the first packet, then every 1,024 packets.
        };
        if should_trace {
            trace!(target: "shadowquic::squic::udp", event = "squic:downstream_datagram_received", dst = %dst, "udp datagram received from down_stream");
        }
        let (id, is_new) = session.get_id_or_insert(&dst).await;
        if should_trace {
            trace!(target: "shadowquic::squic::udp", event = "squic:context_id_resolved", context_id = id, dst = %dst, "session id resolved,is_new_id:{}", is_new);
        }
        //let span = trace_span!("udp", id = id);
        let ctl_header = SQUdpControlHeader {
            dst: dst.clone(),
            id,
        };
        let dg_header = SQPacketDatagramHeader { id };
        if over_stream && !session.unistream_map.contains_key(&dst) {
            let (uni, _id) = conn.open_uni().await?;
            session.unistream_map.insert(dst.clone(), uni);
        }

        if is_new {
            // Need to be sent first to make it cancel safe
            // A lonely datagram without sending the control header will causing
            // memoryleak in the peer.
            ctl_header.encode(&mut send).await?;
            tracing::trace!(event = "squic:control_header_sent", context_id = id, dst = %dst, "udp control header sent");
        }
        {
            let mut head = Vec::<u8>::new();
            dg_header.encode(&mut head).await?;

            if over_stream {
                // Must be opened and inserted.
                let conn = session.unistream_map.get_mut(&dst).unwrap();
                let mut head = Vec::<u8>::new();
                if is_new {
                    dg_header.encode(&mut head).await?
                }
                (bytes.len() as u16).encode(&mut head).await?;
                conn.write_all(&head).await?;
                conn.write_all(&bytes).await?;
            } else {
                let mut content = BytesMut::with_capacity(2000);
                content.put(Bytes::from(head));
                content.put(bytes);
                let content = content.freeze();
                quic_conn.send_datagram(content).await?;
                if should_trace {
                    trace!(target: "shadowquic::squic::udp", event = "squic:datagram_sent", context_id = id, dst = %dst, "quic unreliable datagram sent to upstream");
                }
            }
        };
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// Handle udp ctrl stream receive task
/// it retrieves the dst id pair from the bistream and records related socket and address
/// This function is symetrical for both clients and servers.
pub async fn handle_udp_recv_ctrl<C: QuicConnection>(
    mut recv: C::RecvStream,
    udp_socket: AnyUdpSend,
    conn: SQConn<C>,
) -> Result<(), SError> {
    let mut session = AssociateRecvSession {
        id_store: conn.recv_id_store.clone(),
        id_map: Default::default(),
    };
    loop {
        let SQUdpControlHeader { id, dst } = SQUdpControlHeader::decode(&mut recv).await?;
        info!(event = "squic:control_header_received", context_id = id, dst = %dst, "udp control header received");
        let _ = session
            .store_socket(id, dst, udp_socket.clone())
            .await
            .map_err(|e| {
                error!(
                    event = "squic:datagram_write_failed",
                    "failed to writing data to udp socket:{e}"
                )
            });
    }
    #[allow(unreachable_code)]
    Ok(())
}

/// Handle udp packet receive task
/// It watches udp packets from quic connection and sends them to the udp socket.
/// The udp socket could be downstream(inbound) or upstream(outbound)
/// This function is symetrical for both clients and servers.
pub async fn handle_udp_packet_recv<C: QuicConnection>(conn: SQConn<C>) -> Result<(), SError> {
    let id_store = conn.recv_id_store.clone();
    wait_sunny_auth(&conn).await?;
    let mut trace_seq = 0_u64;
    loop {
        tokio::select! {
            b = conn.read_datagram() => {
                let b = b?;
                let b = BytesMut::from(b);
                let mut cur = Cursor::new(b);
                let SQPacketDatagramHeader{id} = SQPacketDatagramHeader::decode(&mut cur).await?;

                let should_trace = tracing::enabled!(target: "shadowquic::squic::udp", Level::TRACE) && {
                    let n = trace_seq;
                    trace_seq = trace_seq.wrapping_add(1);
                    n & 1023 == 0 // Trace the first packet, then every 1,024 packets.
                };
                if should_trace {
                    trace!(target: "shadowquic::squic::udp", event = "squic:datagram_received", context_id = id, "quic unreliable datagram received");
                }

                let pos = cur.position() as usize;
                match id_store.feed_datagram(id, cur.into_inner().split_off(pos).freeze()).await {
                    Ok(()) => {}
                    // A failed association must not stop UDP reception for the
                    // other associations sharing this QUIC connection.
                    Err(error @ SError::UdpSenderBusy(_)) => {
                        tracing::warn!(event = "squic:datagram_dropped", context_id = id, %error, "dropping UDP datagram due to sender busy");
                        continue;
                    }
                    Err(error) => {
                        tracing::warn!(event = "squic:datagram_delivery_failed", context_id = id, %error, "dropping UDP datagram after delivery failure");
                        continue;
                    }
                }
                if should_trace {
                    trace!(target: "shadowquic::squic::udp", event = "squic:datagram_forwarded", context_id = id, "quic unreliable datagram received sent to upstream");
                }
            }

            r = async {
                let (mut uni_stream, _id) = conn.accept_uni().await?;
                trace!(event = "squic:unidirectional_stream_accepted", "unistream accepted");
                let SQPacketDatagramHeader{id} = SQPacketDatagramHeader::decode(&mut uni_stream).await?;
                trace!(event = "squic:context_resolution_started", context_id = id, "resolving datagram id");

                let (udp,addr) = id_store.get_socket_or_wait(id).await?;

                info!(event = "squic:udp_stream_started", context_id = id, peer_addr = %conn.remote_address(), dst = %addr, "udp over stream");
                Ok((uni_stream,udp.clone(),addr.clone())) as Result<(C::RecvStream,AnyUdpSend,SocksAddr),SError>
            } => {

                let  (mut uni_stream,udp,addr) = match r {
                    Ok(r) => r,
                    Err(SError::UDPSessionClosed(_)) => {
                        continue;
                    }
                    Err(e) => {
                        return Err(e);
                    }
                };

                tokio::spawn(async move {
                    loop {
                        let l: usize = u16::decode(&mut uni_stream).await? as usize;
                        let mut b = BytesMut::with_capacity(l);
                        b.resize(l,0);
                        uni_stream.read_exact(&mut b).await?;
                        udp.send_to(b.freeze(), addr.clone()).await?;
                    }
                    #[allow(unreachable_code)]
                    (Ok(()) as Result<(), SError>)
                }.in_current_span());
            }
        }
    }
    #[allow(unreachable_code)]
    Ok(())
}
