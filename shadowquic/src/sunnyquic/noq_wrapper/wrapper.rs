use std::{
    io,
    net::{IpAddr, SocketAddr},
    ops::Deref,
    sync::Arc,
    time::Duration,
};
use tracing::Instrument;

use super::{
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
        CipherSuitePreference, CongestionControl, QuicPath, SunnyQuicClientCfg, SunnyQuicServerCfg,
        maybe_warn_cipher_suite_on_weak_arch, normalize_cipher_suite_preference,
    },
    error::{SError, SResult},
    quic::{MAX_DATAGRAM_WINDOW, QuicClient, QuicConnection, QuicErrorRepr, QuicServer},
    sunnyquic::dynamic_cert::DynamicCertResolver,
    utils::socket_opt::SocketFactory,
};

pub type Connection = noq::Connection;

const ACCEPT_QUEUE_CAPACITY: usize = 256;

#[derive(Clone)]
pub struct EndClient {
    inner: noq::Endpoint,
    zero_rtt: bool,
    paths: Arc<[ExtraPath]>,
    primary_family: SocketFamily,
}

#[derive(Clone)]
struct ExtraPath {
    remote: Option<String>,
    local_alias: Option<IpAddr>,
    family: SocketFamily,
}

#[derive(Clone, Copy)]
enum SocketFamily {
    V4,
    V6,
    Dual,
}

impl SocketFamily {
    fn of(socket: &socket2::Socket) -> io::Result<Self> {
        let addr = socket
            .local_addr()?
            .as_socket()
            .ok_or_else(|| io::Error::other("expected an IP socket"))?;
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
    accepted: Arc<Mutex<mpsc::Receiver<Result<Connection, QuicErrorRepr>>>>,
    _accept_task: Arc<JoinSet<()>>,
    bound_addrs: Arc<[SocketAddr]>,
}

impl EndServer {
    /// Actual UDP listening addresses, including ports assigned by the OS.
    pub fn bound_addrs(&self) -> &[SocketAddr] {
        &self.bound_addrs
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
        let (send, recv) = self.open_bi().await?;

        let id = send.id().index();
        Ok((send, recv, id))
    }

    async fn accept_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        let (send, recv) = self.accept_bi().await?;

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
        let send = self.open_uni().await?;
        let id = send.id().index();
        Ok((send, id))
    }

    async fn accept_uni(&self) -> Result<(Self::RecvStream, u64), QuicErrorRepr> {
        let recv = self.accept_uni().await?;
        let id = recv.id().index();
        Ok((recv, id))
    }

    async fn read_datagram(&self) -> Result<Bytes, QuicErrorRepr> {
        let bytes = self.read_datagram().await?;
        Ok(bytes)
    }

    async fn send_datagram(&self, bytes: Bytes) -> Result<(), QuicErrorRepr> {
        let len = bytes.len();
        match self.send_datagram(bytes) {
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

    fn close_reason(&self) -> Option<QuicErrorRepr> {
        self.close_reason().map(|x| x.into())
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
        self.close(VarInt::from_u64(error_code).unwrap(), reason);
    }
}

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
        Self::new_with_socket_factory(
            cfg,
            Arc::new(crate::utils::socket_opt::UdpSocketFactory {
                addr: cfg.addr.clone(),
                interface: cfg.socket_opt.bind_interface.clone(),
                fw_mark: cfg.socket_opt.fw_mark,
                protect_path: cfg.protect_path.clone(),
                try_dual_stack: true,
                resolver,
            }),
        )
        .await
    }
    async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Self::C, QuicErrorRepr> {
        if !self.primary_family.supports(addr) {
            return Err(QuicErrorRepr::QuicConnect(format!(
                "primary UDP socket cannot reach address family of {addr}"
            )));
        }
        let conn = self.inner.connect(addr, server_name)?;
        let mut accepted_0rtt = None;
        let conn = if self.zero_rtt {
            match conn.into_0rtt() {
                Ok((x, accepted)) => {
                    let _conn_clone = x.clone();
                    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
                    accepted_0rtt = Some(rx);
                    tokio::spawn(
                        async move {
                            let accepted = accepted.await;
                            debug!(
                                event = "quic:zero_rtt_result",
                                accepted = %accepted,
                                "zero rtt result"
                            );
                            tx.send(()).unwrap_or(());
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
        tokio::spawn(
            add_extra_paths(conn.clone(), addr, self.paths.clone(), accepted_0rtt)
                .in_current_span(),
        );
        Ok(conn)
    }

    async fn new_with_socket_factory(
        cfg: &Self::SC,
        socket_factory: Arc<dyn SocketFactory>,
    ) -> SResult<Self> {
        let primary = socket_factory.create_socket().await?;
        let primary_family = SocketFamily::of(&primary)?;
        let mut sockets = vec![UdpSocket::from(primary)];
        let multiple_sockets = cfg
            .extra_paths
            .iter()
            .any(|p| matches!(p, QuicPath::Bound { .. }));
        let mut paths = Vec::with_capacity(cfg.extra_paths.len());
        for path in &cfg.extra_paths {
            let path = match path {
                QuicPath::Remote(remote) => ExtraPath {
                    remote: Some(remote.clone()),
                    local_alias: multiple_sockets.then(|| socket_alias(0)),
                    family: primary_family,
                },
                QuicPath::Bound { addr, bind_addr } => {
                    let local_alias = socket_alias(sockets.len());
                    let socket = socket_factory
                        .create_bound_udp_socket(*bind_addr, addr.as_deref().unwrap_or(&cfg.addr))
                        .await?;
                    let family = SocketFamily::of(&socket)?;
                    sockets.push(socket.into());
                    ExtraPath {
                        remote: addr.clone(),
                        local_alias: Some(local_alias),
                        family,
                    }
                }
            };
            paths.push(path);
        }
        let end = endpoint_with_sockets(sockets, None)?;
        end.set_default_client_config(gen_client_cfg(cfg));
        Ok(EndClient {
            inner: end,
            paths: paths.into(),
            primary_family,
            zero_rtt: cfg.zero_rtt,
        })
    }

    type C = Connection;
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

async fn add_extra_paths(
    conn: Connection,
    primary: SocketAddr,
    extra_paths: Arc<[ExtraPath]>,
    accepted_0rtt: Option<tokio::sync::oneshot::Receiver<()>>,
) {
    if extra_paths.is_empty() {
        return;
    }
    if let Some(accepted) = accepted_0rtt {
        let _ = accepted.await;
    }
    if !conn.is_multipath_enabled() {
        warn!(
            event = "quic:multipath_unavailable",
            "peer did not negotiate multipath"
        );
        return;
    }

    for extra in extra_paths.iter().cloned() {
        let conn = conn.clone();
        let fut = async move {
            let remote = if let Some(name) = &extra.remote {
                match tokio::net::lookup_host(name).await {
                    Ok(mut addrs) => addrs.find(|addr| extra.family.supports(*addr)),
                    Err(err) => {
                        warn!(event = "quic:path_add_failed", %name, %err, "resolving extra path failed");
                        return;
                    }
                }
            } else {
                extra.family.supports(primary).then_some(primary)
            };
            let Some(path) = remote else {
                warn!(event = "quic:path_add_failed", remote = ?extra.remote, "no compatible address for extra path");
                return;
            };
            if path == primary
                && extra
                    .local_alias
                    .is_none_or(|alias| alias == socket_alias(0))
            {
                return;
            }
            let tuple = noq::FourTuple::new(path, extra.local_alias);
            for ii in 0..5 {
                let to_open = conn.open_path_ensure(tuple, Default::default()).await;
                match to_open {
                    Ok(p) => {
                        debug!(
                            event = "quic:path_added",
                            "added multipath path to {path}: {:?}",
                            p.id()
                        );
                        break;
                    }
                    Err(e) => {
                        if ii == 4 {
                            warn!(
                                event = "quic:path_add_failed",
                                "failed to add multipath path {}: {e}", path
                            );
                            break;
                        }
                        debug!(
                            event = "quic:path_add_retried",
                            "failed to add multipath path {path}: {e}, try again"
                        );

                        tokio::time::sleep(Duration::from_millis(2000)).await;
                    }
                }
            }
        };
        tokio::spawn(fut.in_current_span());
    }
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
    let interval: u64 = cfg.keep_alive_interval.clone().into();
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
            warn!(
                event = "recovery:controller_fallback",
                "BBR is not implemented, fallback to BBR3"
            );
            tp_cfg.congestion_controller_factory(Arc::new(Bbr3Config::default()))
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
        let mut crypto = gen_server_crypto(cfg)?;
        let config = gen_server_config(cfg, &mut crypto);

        let (endpoint, bound_addrs) = if cfg.extra_bind_addrs.is_empty() {
            let endpoint = noq::Endpoint::server(config, cfg.bind_addr)?;
            let addr = endpoint.local_addr()?;
            (endpoint, vec![addr])
        } else {
            let mut sockets = Vec::new();
            let mut addrs = Vec::new();
            for addr in std::iter::once(&cfg.bind_addr).chain(&cfg.extra_bind_addrs) {
                let socket = socket2::Socket::new(
                    socket2::Domain::for_address(*addr),
                    socket2::Type::DGRAM,
                    Some(socket2::Protocol::UDP),
                )?;
                if addr.is_ipv6() {
                    let _ = socket.set_only_v6(false);
                }
                socket.bind(&(*addr).into())?;
                let socket = UdpSocket::from(socket);
                addrs.push(socket.local_addr()?);
                sockets.push(socket);
            }
            (endpoint_with_sockets(sockets, Some(config))?, addrs)
        };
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
            bound_addrs: bound_addrs.into(),
            crypto: Arc::new(ArcSwap::new(crypto.into())),
            accepted: Arc::new(Mutex::new(receiver)),
            _accept_task: Arc::new(accept_task),
        })
    }

    async fn update_config(&self, cfg: &Self::SC) -> SResult<()> {
        let mut crypto: RustlsServerConfig = (**self.crypto.load()).clone();
        let config = gen_server_config(cfg, &mut crypto);
        self.inner.set_server_config(Some(config));
        self.crypto.store(crypto.into());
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
    }
}

async fn accept_incoming(
    incoming: noq::Incoming,
    zero_rtt: bool,
) -> Result<Connection, QuicErrorRepr> {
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

fn gen_server_crypto(cfg: &SunnyQuicServerCfg) -> SResult<RustlsServerConfig> {
    let resolver = DynamicCertResolver::new(&cfg.key_path.clone(), &cfg.cert_path.clone())?;

    tokio::spawn(
        resolver
            .clone()
            .watch_cert_and_update(cfg.key_path.clone(), cfg.cert_path.clone())
            .in_current_span(),
    );
    Ok(
        RustlsServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(resolver.clone())),
    )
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
            warn!(
                event = "recovery:controller_fallback",
                "BBR is not implemented, fallback to BBR3"
            );
            tp_cfg.congestion_controller_factory(Arc::new(Bbr3Config::default()))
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
        let mut crypto = gen_server_crypto(&cfg).unwrap();
        let sockets = vec![
            UdpSocket::bind("127.0.0.1:0").unwrap(),
            UdpSocket::bind("127.0.0.1:0").unwrap(),
        ];
        let addr = sockets[1].local_addr().unwrap();
        let endpoint =
            endpoint_with_sockets(sockets, Some(gen_server_config(&cfg, &mut crypto))).unwrap();
        let client = EndClient::new(&SunnyQuicClientCfg {
            addr: addr.to_string(),
            cert_path: Some("../assets/certs/MyCA.pem".into()),
            ..Default::default()
        })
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
