use crate::msgs::squic::ConnStats;
use std::{io, net::SocketAddr, ops::Deref, sync::Arc, time::Duration};
use tracing::Instrument;

use super::{
    bbr::BbrConfig,
    brutal::BrutalConfig,
    multi_socket::{MultiSocket, socket_alias},
};
use arc_swap::ArcSwap;
use async_trait::async_trait;
use bytes::Bytes;
use noq::{
    ClientConfig, MtuDiscoveryConfig, SendDatagramError, TransportConfig, VarInt,
    congestion::{Bbr3Config, CubicConfig, NewRenoConfig},
};
#[cfg(feature = "aws-lc-rs")]
use rustls::crypto::aws_lc_rs as crypto_provider;
#[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
use rustls::crypto::ring as crypto_provider;
use rustls::{
    RootCertStore,
    pki_types::{CertificateDer, pem::PemObject},
};
use std::net::UdpSocket;
use tokio::{
    sync::{Mutex, mpsc},
    task::JoinSet,
};
use tracing::{debug, trace, warn};

use rustls::ServerConfig as RustlsServerConfig;

use noq::crypto::rustls::{QuicClientConfig, QuicServerConfig};

use crate::{
    config::{
        CipherSuitePreference, CongestionControl, DnsStrategy, SunnyQuicClientCfg,
        SunnyQuicServerCfg, maybe_warn_cipher_suite_on_weak_arch,
        normalize_cipher_suite_preference,
    },
    error::{SError, SResult},
    quic::{FecConn, MAX_DATAGRAM_WINDOW, QuicClient, QuicConnection, QuicErrorRepr, QuicServer},
    sunnyquic::outbound::client_socket_factories,
    utils::{dynamic_cert::DynamicCertResolver, socket_opt::SocketFactory},
};

#[derive(Clone, Debug)]
pub struct Connection {
    inner: noq::Connection,
    sockets: Arc<LocalSockets>,
}

impl Deref for Connection {
    type Target = noq::Connection;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Connection {
    /// Actual UDP socket addresses, in the order supplied to the endpoint.
    pub fn bound_addrs(&self) -> &[SocketAddr] {
        &self.sockets.addrs
    }

    pub(in crate::sunnyquic) fn path_dns_strategy(
        &self,
        socket_index: usize,
    ) -> Option<DnsStrategy> {
        match self.sockets.families[socket_index] {
            SocketFamily::V4 => Some(DnsStrategy::Ipv4Only),
            SocketFamily::V6 => Some(DnsStrategy::Ipv6Only),
            SocketFamily::Dual => None,
        }
    }
}

const ACCEPT_QUEUE_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct EndClient {
    inner: noq::Endpoint,
    zero_rtt: bool,
    sockets: Arc<ArcSwap<LocalSockets>>,
    socket_factories: Arc<[Arc<dyn SocketFactory>]>,
    has_connected: Arc<Mutex<bool>>,
}

#[derive(Debug, Default)]
struct LocalSockets {
    addrs: Vec<SocketAddr>,
    families: Vec<SocketFamily>,
}

impl LocalSockets {
    fn register(&mut self, socket: socket2::Socket) -> io::Result<UdpSocket> {
        let addr = socket
            .local_addr()?
            .as_socket()
            .ok_or_else(|| io::Error::other("expected an IP socket"))?;
        self.families.push(SocketFamily::of(&socket, addr)?);
        self.addrs.push(addr);
        Ok(socket.into())
    }
}

#[derive(Clone, Copy, Debug)]
enum SocketFamily {
    V4,
    V6,
    Dual,
}

impl SocketFamily {
    fn of(socket: &socket2::Socket, addr: SocketAddr) -> io::Result<Self> {
        Ok(if addr.ip().to_canonical().is_ipv4() {
            Self::V4
        } else if addr.ip().is_unspecified() && !socket.only_v6()? {
            Self::Dual
        } else {
            Self::V6
        })
    }

    fn supports(self, addr: SocketAddr) -> bool {
        match self {
            Self::V4 => addr.ip().to_canonical().is_ipv4(),
            Self::V6 => addr.ip().to_canonical().is_ipv6(),
            Self::Dual => true,
        }
    }
}

#[derive(Clone)]
pub struct EndServer {
    inner: noq::Endpoint,
    cfg: Arc<ArcSwap<SunnyQuicServerCfg>>,
    crypto: Arc<ArcSwap<RustlsServerConfig>>,
    cert_watcher: Arc<std::sync::Mutex<notify::RecommendedWatcher>>,
    accepted: Arc<Mutex<mpsc::Receiver<Result<noq::Connection, QuicErrorRepr>>>>,
    _accept_task: Arc<JoinSet<()>>,
    sockets: Arc<LocalSockets>,
}

impl EndServer {
    /// Actual UDP listening addresses, including ports assigned by the OS.
    pub fn bound_addrs(&self) -> &[SocketAddr] {
        &self.sockets.addrs
    }
}

impl Deref for EndServer {
    type Target = noq::Endpoint;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
#[async_trait]
impl QuicConnection for Connection {
    type RecvStream = noq::RecvStream;
    type SendStream = noq::SendStream;
    async fn open_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        // let rate: f32 =
        //     (self.stats().path.lost_packets as f32) / ((self.stats().path.sent_packets + 1) as f32);
        // info!(
        //     "packet_loss_rate:{:.2}%, rtt:{:?}, mtu:{}",
        //     rate * 100.0,
        //     self.rtt(),
        //     self.stats().path.current_mtu,
        // );
        let (send, recv) = self.inner.open_bi().await?;

        let id = send.id().index();
        Ok((send, recv, id))
    }

    async fn accept_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        let (send, recv) = self.inner.accept_bi().await?;

        // let rate: f32 =
        //     (self.stats().path.lost_packets as f32) / ((self.stats().path.sent_packets + 1) as f32);
        // info!(
        //     "packet_loss_rate:{:.2}%, rtt:{:?}, mtu:{}",
        //     rate * 100.0,
        //     self.rtt(),
        //     self.stats().path.current_mtu,
        // );

        let id = send.id().index();
        Ok((send, recv, id))
    }

    async fn open_uni(&self) -> Result<(Self::SendStream, u64), QuicErrorRepr> {
        let send = self.inner.open_uni().await?;
        let id = send.id().index();
        Ok((send, id))
    }

    async fn accept_uni(&self) -> Result<(Self::RecvStream, u64), QuicErrorRepr> {
        let recv = self.inner.accept_uni().await?;
        let id = recv.id().index();
        Ok((recv, id))
    }

    async fn read_datagram(&self) -> Result<Bytes, QuicErrorRepr> {
        let bytes = self.inner.read_datagram().await?;
        Ok(bytes)
    }

    async fn send_datagram(&self, bytes: Bytes) -> Result<(), QuicErrorRepr> {
        let len = bytes.len();
        match self.inner.send_datagram(bytes) {
            Ok(_) => (),
            Err(SendDatagramError::TooLarge) => warn!(
                event = "sunnyquic:datagram_dropped",
                "datagram too large:{}>{}",
                len,
                self.max_datagram_size().unwrap()
            ),
            e => e?,
        }
        Ok(())
    }

    async fn add_path(
        &self,
        local_addr: SocketAddr,
        dst_addr: SocketAddr,
    ) -> Result<(), QuicErrorRepr> {
        let socket_index = self
            .sockets
            .addrs
            .iter()
            .position(|addr| *addr == local_addr)
            .ok_or_else(|| {
                QuicErrorRepr::QuicIoError(format!("no UDP socket bound to {local_addr}"))
            })?;
        if !self.sockets.families[socket_index].supports(dst_addr) {
            return Err(QuicErrorRepr::QuicIoError(format!(
                "UDP socket bound to {local_addr} cannot reach {dst_addr}"
            )));
        }

        self.inner.authenticated().await?;
        let alias = (self.sockets.addrs.len() > 1).then(|| socket_alias(socket_index));
        let tuple = noq::FourTuple::new(dst_addr, alias);
        self.inner
            .open_path_ensure(tuple, Default::default())
            .await
            .map_err(|err| QuicErrorRepr::QuicConnection(err.to_string()))?;
        Ok(())
    }

    fn close_reason(&self) -> Option<QuicErrorRepr> {
        self.inner.close_reason().map(|x| x.into())
    }
    fn remote_address(&self) -> SocketAddr {
        // It may fail here if this path closed
        // TODO: fix me
        self.path(noq::PathId::ZERO)
            .and_then(|p| p.remote_address().ok())
            .unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)))
    }
    fn peer_id(&self) -> u64 {
        self.stable_id() as u64
    }
    fn close(&self, error_code: u64, reason: &[u8]) {
        self.inner
            .close(VarInt::from_u64(error_code).unwrap(), reason);
    }
    fn get_conn_stats(&self) -> Option<ConnStats> {
        let path_stats = self.path_stats(0u32.into())?;
        let stats = self.stats();
        Some(ConnStats {
            lost_packets: stats.lost_packets,
            sent_packets: stats.sent_packets,
            rtt: path_stats.rtt.as_secs_f64() * 1000.0,
            current_mtu: path_stats.current_mtu,
        })
    }
}

impl FecConn for Connection {}

#[async_trait]
impl QuicClient for EndClient {
    type SC = SunnyQuicClientCfg;
    async fn new(cfg: &Self::SC) -> SResult<Self> {
        #[cfg(not(feature = "dns-server"))]
        let resolver = Arc::new(crate::dns::Resolver {});
        #[cfg(feature = "dns-server")]
        let resolver = Arc::new(crate::dns::Resolver {
            bypass_cache: false,
            tag: "".to_string(),
            backend: crate::dns::Backend::System,
            requests: tokio::sync::mpsc::channel(1).0,
            fake_ip: None,
            cache: Arc::new(crate::dns::DnsCache::default()),
        });

        let factories = client_socket_factories(cfg, resolver, false);
        Self::new_with_socket_factories(cfg, &factories).await
    }
    async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Self::C, QuicErrorRepr> {
        let sockets = self.prepare_sockets_for_connect().await?;
        if !sockets.families[0].supports(addr) {
            return Err(QuicErrorRepr::QuicConnect(format!(
                "primary UDP socket cannot reach address family of {addr}"
            )));
        }
        let conn = self.inner.connect(addr, server_name)?;
        let conn = if self.zero_rtt {
            match conn.into_0rtt() {
                Ok((x, accepted)) => {
                    tokio::spawn(
                        async move {
                            let accepted = accepted.await;
                            debug!(
                                event = "quic:zero_rtt_result",
                                accepted = %accepted,
                                "zero rtt result"
                            );
                        }
                        .in_current_span(),
                    );
                    trace!(
                        event = "quic:zero_rtt_attempted",
                        "trying 0-rtt quic connection"
                    );
                    x
                }
                Err(e) => {
                    let x = e.await?;
                    trace!(
                        event = "quic:connection_established",
                        "1-rtt quic connection established"
                    );
                    x
                }
            }
        } else {
            let x = conn.await?;
            trace!(
                event = "quic:connection_established",
                "1-rtt quic connection established"
            );
            x
        };
        Ok(Connection {
            inner: conn,
            sockets,
        })
    }

    async fn new_with_socket_factories(
        cfg: &Self::SC,
        socket_factories: &[Arc<dyn SocketFactory>],
    ) -> SResult<Self> {
        let expected = cfg.extra_paths.len() + 1;
        if socket_factories.len() != expected {
            return Err(SError::InvalidConfig(format!(
                "SunnyQUIC needs {expected} socket factories, got {}",
                socket_factories.len(),
            )));
        }
        let mut sockets = Vec::with_capacity(expected);
        for factory in socket_factories {
            sockets.push(factory.create_socket().await?);
        }
        Self::from_sockets(cfg, sockets, socket_factories.into())
    }

    fn rebind(&self, socket: UdpSocket) -> io::Result<()> {
        self.rebind_sockets(vec![socket.into()]).map(|_| ())
    }

    type C = Connection;
}

impl EndClient {
    fn from_sockets(
        cfg: &SunnyQuicClientCfg,
        sockets: Vec<socket2::Socket>,
        socket_factories: Arc<[Arc<dyn SocketFactory>]>,
    ) -> SResult<Self> {
        let (bindings, sockets) = register_sockets(sockets)?;
        let end = endpoint_with_sockets(sockets, None)?;
        end.set_default_client_config(gen_client_cfg(cfg));
        Ok(EndClient {
            inner: end,
            sockets: Arc::new(ArcSwap::from_pointee(bindings)),
            socket_factories,
            has_connected: Arc::new(Mutex::new(false)),
            zero_rtt: cfg.zero_rtt,
        })
    }

    async fn prepare_sockets_for_connect(&self) -> Result<Arc<LocalSockets>, QuicErrorRepr> {
        let mut has_connected = self.has_connected.lock().await;
        if !*has_connected {
            *has_connected = true;
            return Ok(self.sockets.load_full());
        }
        let mut sockets = Vec::with_capacity(self.socket_factories.len());
        for factory in self.socket_factories.iter() {
            sockets.push(
                factory
                    .create_socket()
                    .await
                    .map_err(|err| QuicErrorRepr::QuicIoError(err.to_string()))?,
            );
        }
        self.rebind_sockets(sockets)
            .map_err(|err| QuicErrorRepr::QuicIoError(err.to_string()))
    }

    fn rebind_sockets(&self, sockets: Vec<socket2::Socket>) -> io::Result<Arc<LocalSockets>> {
        let expected = self.sockets.load().addrs.len();
        if sockets.len() != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "SunnyQUIC needs {expected} UDP sockets, got {}",
                    sockets.len(),
                ),
            ));
        }
        let (bindings, sockets) = register_sockets(sockets)?;
        rebind_endpoint_sockets(&self.inner, sockets)?;
        let bindings = Arc::new(bindings);
        self.sockets.store(bindings.clone());
        Ok(bindings)
    }
}

fn register_sockets(sockets: Vec<socket2::Socket>) -> io::Result<(LocalSockets, Vec<UdpSocket>)> {
    let mut bindings = LocalSockets::default();
    let sockets = sockets
        .into_iter()
        .map(|socket| bindings.register(socket))
        .collect::<io::Result<Vec<_>>>()?;
    Ok((bindings, sockets))
}

fn endpoint_with_sockets(
    mut sockets: Vec<UdpSocket>,
    config: Option<noq::ServerConfig>,
) -> io::Result<noq::Endpoint> {
    let runtime =
        noq::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    if sockets.len() == 1 {
        return noq::Endpoint::new(Default::default(), config, sockets.pop().unwrap(), runtime);
    }
    let socket = MultiSocket::new(sockets, runtime.as_ref())?;
    noq::Endpoint::new_with_abstract_socket(Default::default(), config, Box::new(socket), runtime)
}

fn rebind_endpoint_sockets(
    endpoint: &noq::Endpoint,
    mut sockets: Vec<UdpSocket>,
) -> io::Result<()> {
    if sockets.len() == 1 {
        return endpoint.rebind(sockets.pop().unwrap());
    }
    let runtime =
        noq::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let socket = MultiSocket::new(sockets, runtime.as_ref())?;
    endpoint.rebind_abstract(Box::new(socket))
}

fn to_rustls_cipher_suite(suite: &CipherSuitePreference) -> rustls::SupportedCipherSuite {
    match suite {
        CipherSuitePreference::Chacha20Poly1305 => {
            crypto_provider::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256
        }
        CipherSuitePreference::Aes128Gcm => crypto_provider::cipher_suite::TLS13_AES_128_GCM_SHA256,
        CipherSuitePreference::Aes256Gcm => crypto_provider::cipher_suite::TLS13_AES_256_GCM_SHA384,
    }
}

/// Clamp a configured byte count into the range a QUIC varint can carry.
fn var_int(value: u64) -> noq::VarInt {
    noq::VarInt::from_u64(value).unwrap_or(noq::VarInt::MAX)
}

pub fn gen_client_cfg(cfg: &SunnyQuicClientCfg) -> noq::ClientConfig {
    maybe_warn_cipher_suite_on_weak_arch(cfg);

    let mut root_store = RootCertStore::empty();
    for cert in
        rustls_native_certs::load_native_certs().expect("failed to load OS root certificates")
    {
        root_store.add(cert).unwrap();
    }

    if let Some(path) = &cfg.cert_path {
        let der_cert = CertificateDer::pem_file_iter(path)
            .unwrap_or_else(|_| panic!("certificate not found:{:?}", path))
            .filter_map(|x| x.ok());
        root_store.add_parsable_certificates(der_cert);
    }

    let builder = if let Some(cipher_suite_preference) = &cfg.cipher_suite_preference {
        let normalized = normalize_cipher_suite_preference(cipher_suite_preference);
        let mut provider = crypto_provider::default_provider();
        provider.cipher_suites = normalized.iter().map(to_rustls_cipher_suite).collect();

        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
    } else {
        rustls::ClientConfig::builder()
    };

    let mut crypto = builder
        .with_root_certificates(root_store)
        .with_no_client_auth();

    crypto.alpn_protocols = cfg.alpn.iter().map(|x| x.to_owned().into_bytes()).collect();
    crypto.enable_early_data = cfg.zero_rtt;
    let mut tp_cfg = TransportConfig::default();

    let mtudis = if cfg.mtu_discovery {
        let mut mtudis = MtuDiscoveryConfig::default();
        mtudis.black_hole_cooldown(Duration::from_secs(120));
        mtudis.interval(Duration::from_secs(90));
        Some(mtudis)
    } else {
        None
    };

    tp_cfg
        .max_concurrent_bidi_streams(cfg.max_concurrent_bidi_streams.into())
        .max_concurrent_uni_streams(cfg.max_concurrent_uni_streams.into())
        .mtu_discovery_config(mtudis)
        .min_mtu(cfg.min_mtu)
        .enable_segmentation_offload(cfg.gso)
        .initial_mtu(cfg.initial_mtu);

    // Only increase receive window to maximize download speed
    tp_cfg.stream_receive_window(var_int(cfg.stream_receive_window));
    if let Some(window) = cfg.receive_window {
        tp_cfg.receive_window(var_int(window));
    }
    if let Some(window) = cfg.send_window {
        tp_cfg.send_window(window);
    }
    tp_cfg.datagram_receive_buffer_size(Some(MAX_DATAGRAM_WINDOW as usize));
    let interval: u64 = cfg.keep_alive_interval.into();
    tp_cfg.keep_alive_interval(if interval > 0 {
        Some(Duration::from_millis(interval))
    } else {
        None
    });
    tp_cfg.max_concurrent_multipath_paths(cfg.max_path_num);

    match cfg.congestion_control {
        CongestionControl::Cubic => {
            tp_cfg.congestion_controller_factory(Arc::new(CubicConfig::default()))
        }
        CongestionControl::NewReno => {
            tp_cfg.congestion_controller_factory(Arc::new(NewRenoConfig::default()))
        }
        CongestionControl::Bbr => {
            tp_cfg.congestion_controller_factory(Arc::new(BbrConfig::default()))
        }
        CongestionControl::Bbr3 => {
            tp_cfg.congestion_controller_factory(Arc::new(Bbr3Config::default()))
        }
        CongestionControl::Brutal(ref brutal) => {
            tracing::info!(
                event = "recovery:controller_selected",
                ?brutal,
                "using brutal congestion control"
            );
            let brutal_config = BrutalConfig::new(
                brutal.bandwidth,
                brutal.min_window,
                brutal.cwnd_gain,
                brutal.min_ack_rate,
                brutal.min_sample_count,
                brutal.ack_compensate,
            );
            tp_cfg.congestion_controller_factory(Arc::new(brutal_config))
        }
    };
    let mut config = ClientConfig::new(Arc::new(
        QuicClientConfig::try_from(crypto).expect("rustls config can't created"),
    ));

    config.transport_config(Arc::new(tp_cfg));
    config
}

#[async_trait]
impl QuicServer for EndServer {
    type C = Connection;
    type SC = SunnyQuicServerCfg;
    async fn new(cfg: &Self::SC) -> SResult<Self> {
        let (mut crypto, cert_watcher) = gen_server_crypto(cfg)?;
        let config = gen_server_config(cfg, &mut crypto);

        let mut sockets = Vec::new();
        let mut bindings = LocalSockets::default();
        for &addr in std::iter::once(&cfg.bind_addr).chain(&cfg.extra_bind_addrs) {
            let socket = socket2::Socket::new(
                socket2::Domain::for_address(addr),
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            if let SocketAddr::V6(addr) = addr {
                if addr.ip().is_unspecified() || addr.ip().to_ipv4_mapped().is_some() {
                    let _ = socket.set_only_v6(false);
                } else {
                    // Winsock rejects IPv4 options on a socket bound to a specific IPv6 IP.
                    socket.set_only_v6(true)?;
                }
            }
            socket.bind(&addr.into())?;
            sockets.push(bindings.register(socket)?);
        }
        let endpoint = endpoint_with_sockets(sockets, Some(config))?;
        let cfg = Arc::new(ArcSwap::from_pointee(cfg.clone()));
        let (sender, receiver) = mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let accept_endpoint = endpoint.clone();
        let accept_cfg = cfg.clone();
        let mut accept_task = JoinSet::new();
        accept_task.spawn(
            async move {
                let mut handshakes = JoinSet::new();
                while let Some(incoming) = accept_endpoint.accept().await
                    && let Ok(permit) = sender.clone().reserve_owned().await
                {
                    while handshakes.try_join_next().is_some() {}
                    let zero_rtt = accept_cfg.load().zero_rtt;
                    handshakes.spawn(async move {
                        permit.send(accept_incoming(incoming, zero_rtt).await);
                    });
                }
            }
            .in_current_span(),
        );

        Ok(EndServer {
            inner: endpoint,
            cfg,
            sockets: Arc::new(bindings),
            crypto: Arc::new(ArcSwap::new(crypto.into())),
            cert_watcher: Arc::new(std::sync::Mutex::new(cert_watcher)),
            accepted: Arc::new(Mutex::new(receiver)),
            _accept_task: Arc::new(accept_task),
        })
    }

    async fn update_config(&self, cfg: &Self::SC) -> SResult<()> {
        let current_cfg = self.cfg.load();
        let (mut crypto, new_watcher) =
            if cfg.cert_path != current_cfg.cert_path || cfg.key_path != current_cfg.key_path {
                let (crypto, watcher) = gen_server_crypto(cfg)?;
                (crypto, Some(watcher))
            } else {
                ((**self.crypto.load()).clone(), None)
            };
        let config = gen_server_config(cfg, &mut crypto);
        self.inner.set_server_config(Some(config));
        self.crypto.store(crypto.into());
        if let Some(watcher) = new_watcher {
            *self
                .cert_watcher
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = watcher;
        }
        self.cfg.store(Arc::new(cfg.to_owned()));
        Ok(())
    }

    async fn accept(&self) -> Result<Self::C, QuicErrorRepr> {
        self.accepted
            .lock()
            .await
            .recv()
            .await
            .ok_or(QuicErrorRepr::QuicEndpointClosed)?
            .map(|inner| Connection {
                inner,
                sockets: self.sockets.clone(),
            })
    }
}

async fn accept_incoming(
    incoming: noq::Incoming,
    zero_rtt: bool,
) -> Result<noq::Connection, QuicErrorRepr> {
    let conn = incoming.accept()?;
    let connection = if zero_rtt {
        match conn.into_0rtt() {
            Ok((conn, accepted)) => {
                tokio::spawn(
                    async move {
                        let accepted = accepted.await;
                        debug!(
                            event = "quic:zero_rtt_result",
                            accepted = %accepted,
                            "zero rtt accept result",
                        );
                    }
                    .in_current_span(),
                );
                conn
            }
            Err(conn) => conn.await?,
        }
    } else {
        conn.await?
    };
    Ok(connection)
}

fn gen_server_crypto(
    cfg: &SunnyQuicServerCfg,
) -> SResult<(RustlsServerConfig, notify::RecommendedWatcher)> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(crypto_provider::default_provider()));
    let (resolver, watcher) =
        DynamicCertResolver::new(&cfg.key_path, &cfg.cert_path, provider.clone())?;
    let tls = RustlsServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SError::RustlsError(err.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    Ok((tls, watcher))
}

fn gen_server_config(
    cfg: &SunnyQuicServerCfg,
    crypto: &mut RustlsServerConfig,
) -> noq::ServerConfig {
    crypto.alpn_protocols = cfg
        .alpn
        .iter()
        .cloned()
        .map(|alpn| alpn.into_bytes())
        .collect();
    crypto.max_early_data_size = if cfg.zero_rtt { u32::MAX } else { 0 };
    crypto.send_half_rtt_data = cfg.zero_rtt;

    for _user in &cfg.users {}

    let mut tp_cfg = TransportConfig::default();

    let mtudis = if cfg.mtu_discovery {
        let mut mtudis = MtuDiscoveryConfig::default();
        mtudis.black_hole_cooldown(Duration::from_secs(120));
        mtudis.interval(Duration::from_secs(90));
        Some(mtudis)
    } else {
        None
    };

    tp_cfg
        .max_concurrent_bidi_streams(cfg.max_concurrent_bidi_streams.into())
        .max_concurrent_uni_streams(cfg.max_concurrent_uni_streams.into())
        .mtu_discovery_config(mtudis)
        .min_mtu(cfg.min_mtu)
        .enable_segmentation_offload(cfg.gso)
        .initial_mtu(cfg.initial_mtu);
    match cfg.congestion_control {
        CongestionControl::Brutal(ref brutal) => {
            tracing::info!(
                event = "recovery:controller_selected",
                ?brutal,
                "using brutal congestion control"
            );
            let brutal_config = BrutalConfig::new(
                brutal.bandwidth,
                brutal.min_window,
                brutal.cwnd_gain,
                brutal.min_ack_rate,
                brutal.min_sample_count,
                brutal.ack_compensate,
            );
            tp_cfg.congestion_controller_factory(Arc::new(brutal_config))
        }
        CongestionControl::Bbr => {
            tp_cfg.congestion_controller_factory(Arc::new(BbrConfig::default()))
        }
        CongestionControl::Bbr3 => {
            tp_cfg.congestion_controller_factory(Arc::new(Bbr3Config::default()))
        }
        CongestionControl::Cubic => {
            let cubic_config = CubicConfig::default();
            tp_cfg.congestion_controller_factory(Arc::new(cubic_config))
        }
        CongestionControl::NewReno => {
            let new_reno = NewRenoConfig::default();
            tp_cfg.congestion_controller_factory(Arc::new(new_reno))
        }
    };
    let mut config = noq::ServerConfig::with_crypto(Arc::new(
        QuicServerConfig::try_from(crypto.clone()).expect("rustls config can't created"),
    ));
    if let Some(window) = cfg.send_window {
        tp_cfg.send_window(window);
    }
    tp_cfg.stream_receive_window(var_int(cfg.stream_receive_window));
    if let Some(window) = cfg.receive_window {
        tp_cfg.receive_window(var_int(window));
    }
    tp_cfg.datagram_send_buffer_size(MAX_DATAGRAM_WINDOW.try_into().unwrap());
    tp_cfg.datagram_receive_buffer_size(Some(MAX_DATAGRAM_WINDOW as usize));
    tp_cfg.max_concurrent_multipath_paths(cfg.max_path_num);

    config.transport_config(Arc::new(tp_cfg));
    config
}

impl From<noq::ConnectionError> for QuicErrorRepr {
    fn from(value: noq::ConnectionError) -> Self {
        QuicErrorRepr::QuicConnection(format!("{}", value))
    }
}

impl From<noq::ConnectError> for QuicErrorRepr {
    fn from(value: noq::ConnectError) -> Self {
        QuicErrorRepr::QuicConnect(format!("{}", value))
    }
}

impl From<noq::SendDatagramError> for QuicErrorRepr {
    fn from(value: noq::SendDatagramError) -> Self {
        QuicErrorRepr::QuicSendDatagramError(format!("{}", value))
    }
}

impl From<rustls::Error> for SError {
    fn from(value: rustls::Error) -> Self {
        SError::RustlsError(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retry_uses_the_receiving_listener() {
        let cfg = SunnyQuicServerCfg {
            cert_path: "../assets/certs/localhost.crt".into(),
            key_path: "../assets/certs/localhost.key".into(),
            ..Default::default()
        };
        let (mut crypto, _cert_watcher) = gen_server_crypto(&cfg).unwrap();
        let sockets = vec![
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        ];
        let addr = sockets[1].local_addr().unwrap();
        let endpoint =
            endpoint_with_sockets(sockets, Some(gen_server_config(&cfg, &mut crypto))).unwrap();
        let client = crate::sunnyquic::outbound::SunnyQuicClient::new(
            SunnyQuicClientCfg {
                addr: addr.into(),
                cert_path: Some("../assets/certs/MyCA.pem".into()),
                ..Default::default()
            },
            Arc::new(crate::dns::ResolverManager::new()),
        )
        .init_endpoint()
        .await
        .unwrap();
        let accept = async {
            endpoint.accept().await.unwrap().retry().unwrap();
            let retried = endpoint.accept().await.unwrap();
            assert!(retried.remote_address_validated());
            retried.await.unwrap()
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            let (client, _server) = tokio::join!(client.connect(addr, "localhost"), accept);
            client.unwrap()
        })
        .await
        .unwrap();
    }
}
