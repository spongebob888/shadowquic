use std::{
    io,
    net::{SocketAddr, UdpSocket},
    ops::Deref,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, mpsc::Receiver},
    task::JoinSet,
};
use tracing::Instrument;

use super::brutal::BrutalConfig;
use async_trait::async_trait;
use bytes::Bytes;
use quinn::rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};
use quinn::{
    ClientConfig, MtuDiscoveryConfig, SendDatagramError, TransportConfig, VarInt,
    congestion::{BbrConfig, CubicConfig, NewRenoConfig},
};
use socket2::{Domain, Protocol, Socket, Type};
use tracing::{debug, error, info, trace, warn};

use quinn::rustls::ServerConfig as RustlsServerConfig;

use arc_swap::ArcSwap;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};

#[cfg(feature = "aws-lc-rs")]
use quinn::rustls::crypto::aws_lc_rs as crypto_provider;
#[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
use quinn::rustls::crypto::ring as crypto_provider;

use crate::{
    config::{
        CipherSuitePreference, CongestionControl, FecDirectionCfg, ShadowQuicClientCfg,
        ShadowQuicServerCfg, maybe_warn_cipher_suite_on_weak_arch,
        normalize_cipher_suite_preference,
    },
    error::SResult,
    msgs::squic::{ConnStats, FECStats, SQExtError},
    quic::{
        AuthedConn, FecConn, MAX_DATAGRAM_WINDOW, QuicClient, QuicConnection,
        QuicErrorRepr::{self, QuicEndpointClosed},
        QuicServer,
    },
    utils::socket_opt::{SocketFactory, UdpSocketFactory},
};
const ACCEPT_QUEUE_CAPACITY: usize = 256;
pub type Connection = quinn::Connection;

#[derive(Clone)]
pub struct EndServer {
    inner: quinn::Endpoint,
    crypto: Arc<ArcSwap<RustlsServerConfig>>, // Include zero-rtt session ticket
    zero_rtt: Arc<AtomicBool>,
    conn_recv: Arc<Mutex<Receiver<Result<Connection, QuicErrorRepr>>>>,
    _bg_tasks: Arc<JoinSet<()>>,
}

#[derive(Clone)]
pub struct EndClient {
    inner: quinn::Endpoint,
    zero_rtt: bool,
    runtime: Arc<dyn quinn::Runtime>,
    socket_hook: Option<SocketHook>,
}

/// Wraps the UDP socket of a client endpoint, e.g. to move sends to another
/// thread. Applied to the initial socket and to every rebound one.
pub type SocketHook = Arc<
    dyn Fn(Box<dyn quinn::AsyncUdpSocket>) -> io::Result<Box<dyn quinn::AsyncUdpSocket>>
        + Send
        + Sync,
>;

/// Wraps the client crypto config built from [`ShadowQuicClientCfg`].
pub type CryptoHook = Arc<
    dyn Fn(Arc<dyn quinn::crypto::ClientConfig>) -> Arc<dyn quinn::crypto::ClientConfig>
        + Send
        + Sync,
>;

/// Adjusts the transport config built from [`ShadowQuicClientCfg`] before
/// it is used, e.g. to tune the congestion controller.
pub type TransportHook = Arc<dyn Fn(&mut TransportConfig) + Send + Sync>;

/// Optional customizations of a client endpoint, for embedders that need
/// control beyond [`ShadowQuicClientCfg`]. The default changes nothing.
#[derive(Clone, Default)]
pub struct ClientHooks {
    pub socket: Option<SocketHook>,
    pub crypto: Option<CryptoHook>,
    pub transport: Option<TransportHook>,
}

impl std::fmt::Debug for ClientHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientHooks")
            .field("socket", &self.socket.is_some())
            .field("crypto", &self.crypto.is_some())
            .field("transport", &self.transport.is_some())
            .finish()
    }
}

impl EndClient {
    /// Like [`QuicClient::new_with_socket_factory`], with `hooks` applied.
    pub async fn new_with_hooks(
        cfg: &ShadowQuicClientCfg,
        socket_factory: Arc<dyn SocketFactory>,
        hooks: &ClientHooks,
    ) -> SResult<Self> {
        let runtime =
            quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
        let socket = std::net::UdpSocket::from(socket_factory.create_socket().await?);
        let end = match &hooks.socket {
            Some(hook) => quinn::Endpoint::new_with_abstract_socket(
                quinn::EndpointConfig::default(),
                None,
                hook(runtime.wrap_udp_socket(socket)?)?,
                runtime.clone(),
            )?,
            None => quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                None,
                socket,
                runtime.clone(),
            )?,
        };
        end.set_default_client_config(gen_client_cfg(cfg, hooks));
        Ok(EndClient {
            inner: end,
            zero_rtt: cfg.zero_rtt,
            runtime,
            socket_hook: hooks.socket.clone(),
        })
    }
}

impl Deref for EndServer {
    type Target = quinn::Endpoint;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

#[async_trait]
impl QuicConnection for Connection {
    type RecvStream = quinn::RecvStream;
    type SendStream = quinn::SendStream;
    async fn open_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        let (send, recv) = self.open_bi().await?;

        let id = send.id().index();
        Ok((send, recv, id))
    }

    async fn accept_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        let (send, recv) = self.accept_bi().await?;

        let rate: f32 =
            (self.stats().path.lost_packets as f32) / ((self.stats().path.sent_packets + 1) as f32);

        info!(event = "recovery:metrics_updated",
            packet_loss_rate=%format!("{:.2}%", rate*100.0),
            rtt = %format!("{:.1}ms", self.rtt().as_secs_f32()*1000.0),
            mtu = self.stats().path.current_mtu,
            "uplink stats",
        );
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
        match self.send_datagram_wait(bytes).await {
            Ok(_) => (),
            Err(SendDatagramError::TooLarge) => warn!(
                event = "shadowquic:datagram_dropped",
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
        self.remote_address()
    }
    fn peer_id(&self) -> u64 {
        self.stable_id() as u64
    }
    fn close(&self, error_code: u64, reason: &[u8]) {
        self.close(VarInt::from_u64(error_code).unwrap(), reason);
    }
    fn get_conn_stats(&self) -> Option<ConnStats> {
        let stats = self.stats();
        Some(ConnStats {
            lost_packets: stats.path.lost_packets,
            sent_packets: stats.path.sent_packets,
            rtt: self.rtt().as_secs_f64() * 1000.0,
            current_mtu: stats.path.current_mtu,
        })
    }
}

#[async_trait]
impl FecConn for Connection {
    fn get_fec_stats(&self) -> Option<FECStats> {
        let stats = self.stats().fec;
        Some(FECStats {
            rx_source_symbols: stats.sources_rx,
            rx_recovered_symbols: stats.recovered,
            rx_repair_symbols: stats.repairs_rx,
            tx_source_symbols: stats.sources_tx,
            tx_repair_symbols: stats.repairs_tx,
        })
    }
    fn supports_fec(&self) -> bool {
        true
    }
    async fn wait_fec_ready(&self) -> Result<(), QuicErrorRepr> {
        self.authenticated().await?;
        if self.is_jls() == Some(false) {
            return Err(QuicErrorRepr::JlsAuthFailed);
        }
        Ok(())
    }
    fn arm_fec_receive(&self, n: u8, k: u8, flush_timeout: Duration) -> Result<(), SQExtError> {
        let cfg = quinn::FecConfig::new(n, k, flush_timeout)
            .map_err(|e| SQExtError::Other(e.to_string()))?;
        Connection::arm_fec_receive(self, cfg).map_err(|e| SQExtError::Other(e.to_string()))
    }
    fn enable_fec_transmit(
        &self,
        n: u8,
        k: u8,
        flush_timeout: Duration,
        repair_symbols: Option<u8>,
    ) -> Result<(), SQExtError> {
        let cfg = quinn::FecConfig::new(n, k, flush_timeout)
            .and_then(|cfg| cfg.with_repair_symbols(repair_symbols))
            .map_err(|e| SQExtError::Other(e.to_string()))?;
        Connection::enable_fec_transmit(self, cfg).map_err(|e| SQExtError::Other(e.to_string()))
    }
}

impl AuthedConn for Connection {
    fn authed_user(&self) -> Option<String> {
        self.jls_chosen_user()
    }
}

#[async_trait]
impl QuicClient for EndClient {
    type SC = ShadowQuicClientCfg;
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
            Arc::new(UdpSocketFactory {
                addr: cfg.addr.clone(),
                interface: cfg.socket_opt.bind_interface.clone(),
                fw_mark: cfg.socket_opt.fw_mark,
                protect_path: cfg.protect_path.clone(),
                try_dual_stack: true,
                resolver,
                addr_dns_strategy: Some(cfg.addr_dns_strategy),
            }),
        )
        .await
    }
    async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Self::C, QuicErrorRepr> {
        let conn = self.inner.connect(addr, server_name)?;
        let conn = if self.zero_rtt {
            match conn.into_0rtt() {
                Ok(x) => {
                    let conn_clone = x.clone();
                    tokio::spawn(
                        async move {
                            if let Err(error) = conn_clone.authenticated().await {
                                debug!(event = "quic:zero_rtt_handshake_failed", %error, "0-RTT handshake failed");
                                return;
                            }
                            debug!(event = "quic:zero_rtt_handshake_completed", "0-RTT handshake completed");
                            if conn_clone.is_jls() == Some(false) {
                                error!(event = "jls:jls_authentication_failed", "JLS hijacked or wrong pwd/iv");
                                conn_clone.close(0u8.into(), b"");
                            }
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
                    debug!(
                        event = "quic:connection_established",
                        "1-rtt quic connection established"
                    );
                    x
                }
            }
        } else {
            let x = conn.await?;
            debug!(
                event = "quic:connection_established",
                "1-rtt quic connection established"
            );
            x
        };
        if conn.is_jls() == Some(false) {
            error!(
                event = "jls:jls_authentication_failed",
                "JLS hijacked or wrong pwd/iv"
            );
            conn.close(0u8.into(), b"");
            return Err(QuicErrorRepr::JlsAuthFailed);
        }
        Ok(conn)
    }

    async fn new_with_socket_factory(
        cfg: &Self::SC,
        socket_factory: Arc<dyn SocketFactory>,
    ) -> SResult<Self> {
        Self::new_with_hooks(cfg, socket_factory, &ClientHooks::default()).await
    }
    fn rebind(&self, socket: UdpSocket) -> std::io::Result<()> {
        match &self.socket_hook {
            Some(hook) => self
                .inner
                .rebind_abstract(hook(self.runtime.wrap_udp_socket(socket)?)?),
            None => self.inner.rebind(socket),
        }
    }

    type C = Connection;
}

fn to_quinn_cipher_suite(suite: &CipherSuitePreference) -> quinn::rustls::SupportedCipherSuite {
    match suite {
        CipherSuitePreference::Chacha20Poly1305 => {
            crypto_provider::cipher_suite::TLS13_CHACHA20_POLY1305_SHA256
        }
        CipherSuitePreference::Aes128Gcm => crypto_provider::cipher_suite::TLS13_AES_128_GCM_SHA256,
        CipherSuitePreference::Aes256Gcm => crypto_provider::cipher_suite::TLS13_AES_256_GCM_SHA384,
    }
}

fn to_quinn_initial_fec_config(dir: Option<FecDirectionCfg>) -> Option<quinn::FecConfig> {
    let dir = dir.filter(|d| d.is_initial())?;
    let (n, k) = dir.resolved_dimensions()?;
    quinn::FecConfig::new(n, k, Duration::from_millis(*dir.effective_flush_timeout())).ok()
}

/// Clamp a configured byte count into the range a QUIC varint can carry.
fn var_int(value: u64) -> quinn::VarInt {
    quinn::VarInt::from_u64(value).unwrap_or(quinn::VarInt::MAX)
}

pub fn gen_client_cfg(cfg: &ShadowQuicClientCfg, hooks: &ClientHooks) -> quinn::ClientConfig {
    maybe_warn_cipher_suite_on_weak_arch(cfg);

    let root_store = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.into(),
    };

    let builder = if let Some(cipher_suite_preference) = &cfg.cipher_suite_preference {
        let normalized = normalize_cipher_suite_preference(cipher_suite_preference);

        let mut provider = crypto_provider::default_provider();
        provider.cipher_suites = normalized.iter().map(to_quinn_cipher_suite).collect();

        quinn::rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&quinn::rustls::version::TLS13])
            .unwrap()
    } else {
        quinn::rustls::ClientConfig::builder()
    };

    let mut crypto = builder
        .with_root_certificates(root_store)
        .with_no_client_auth();

    crypto.alpn_protocols = cfg.alpn.iter().map(|x| x.to_owned().into_bytes()).collect();
    crypto.enable_early_data = cfg.zero_rtt;
    crypto.jls_config = quinn::rustls::jls::JlsClientConfig::new(&cfg.password, &cfg.username);
    let mut tp_cfg = TransportConfig::default();

    let mtudis = if cfg.mtu_discovery {
        let mut mtudis = MtuDiscoveryConfig::default();
        mtudis.black_hole_cooldown(Duration::from_secs(120));
        mtudis.interval(Duration::from_secs(90));
        mtudis.blackhole_reset_mtu(cfg.blackhole_detection);
        mtudis.black_hole_threshold(cfg.blackhole_threshold);
        Some(mtudis)
    } else {
        None
    };

    tp_cfg
        .max_concurrent_bidi_streams(cfg.max_concurrent_bidi_streams.into())
        .max_concurrent_uni_streams(cfg.max_concurrent_uni_streams.into())
        .mtu_discovery_config(mtudis)
        .min_mtu(cfg.min_mtu)
        .initial_mtu(cfg.initial_mtu)
        .enable_segmentation_offload(cfg.gso);

    if !cfg.gso {
        tracing::warn!(
            event = "quic:gso_disabled",
            "disabling QUIC segmentation offload (GSO)"
        );
    }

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
            warn!(
                event = "recovery:controller_fallback",
                "BBR3 is not implemented yet in client, fallback to BBR"
            );
            tp_cfg.congestion_controller_factory(Arc::new(BbrConfig::default()))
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
    let mut crypto: Arc<dyn quinn::crypto::ClientConfig> =
        Arc::new(QuicClientConfig::try_from(crypto).expect("rustls config can't created"));
    if let Some(hook) = &hooks.crypto {
        crypto = hook(crypto);
    }
    if let Some(hook) = &hooks.transport {
        hook(&mut tp_cfg);
    }
    let mut config = ClientConfig::new(crypto);

    config.transport_config(Arc::new(tp_cfg));
    if let Some(fec) = &cfg.fec {
        config
            .initial_fec_transmit(to_quinn_initial_fec_config(fec.tx))
            .initial_fec_receive(to_quinn_initial_fec_config(fec.rx));
    }
    config
}

fn bind_server_udp_socket(bind_addr: SocketAddr) -> io::Result<UdpSocket> {
    if bind_addr.is_ipv6() && bind_addr.ip().is_unspecified() {
        let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
        let _ = socket.set_only_v6(false).map_err(|e| {
            warn!(
                event = "connectivity:dual_stack_failed",
                "failed to enable dual-stack UDP socket: {}", e
            )
        });
        socket.bind(&bind_addr.into())?;
        Ok(socket.into())
    } else {
        UdpSocket::bind(bind_addr)
    }
}

#[async_trait]
impl QuicServer for EndServer {
    type C = Connection;
    type SC = ShadowQuicServerCfg;
    async fn new(cfg: &Self::SC) -> SResult<Self> {
        let mut crypto: RustlsServerConfig;
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cert_der = CertificateDer::from(cert.cert);
        let priv_key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
        crypto =
            RustlsServerConfig::builder_with_protocol_versions(&[&quinn::rustls::version::TLS13])
                .with_no_client_auth()
                .with_single_cert(vec![cert_der], PrivateKeyDer::Pkcs8(priv_key))
                .expect("invalid cert or key when create shadowquic server");

        let config = gen_server_config(cfg, &mut crypto);
        let socket = bind_server_udp_socket(cfg.bind_addr)?;
        socket.set_nonblocking(true)?;
        let endpoint = quinn::Endpoint::new(
            quinn::EndpointConfig::default(),
            Some(config.clone()),
            socket,
            quinn::default_runtime().expect("no runtime found for quinn"),
        )?;

        let (sd, rv) = tokio::sync::mpsc::channel(ACCEPT_QUEUE_CAPACITY);
        let mut bg_tasks = tokio::task::JoinSet::new();
        let ep_clone = endpoint.clone();
        let zero_rtt = Arc::new(AtomicBool::new(cfg.zero_rtt));
        let zero_rtt_clone = zero_rtt.clone();
        bg_tasks.spawn(
            async move {
                let mut tasks = tokio::task::JoinSet::new();
                while let Some(conn) = ep_clone.accept().await
                    && let Ok(permit) = sd.clone().reserve_owned().await
                {
                    let zero_rtt = zero_rtt_clone.load(Relaxed);
                    while tasks.try_join_next().is_some() {}
                    tasks.spawn(async move {
                        let conn = accept_handshaked(conn, zero_rtt).await;

                        permit.send(conn);
                    });
                }
            }
            .in_current_span(),
        );

        Ok(EndServer {
            crypto: Arc::new(ArcSwap::new(crypto.into())),
            inner: endpoint,
            zero_rtt,
            _bg_tasks: (bg_tasks).into(),
            conn_recv: Arc::new(Mutex::new(rv)),
        })
    }
    async fn update_config(&self, cfg: &Self::SC) -> SResult<()> {
        let mut crypto: RustlsServerConfig = (**self.crypto.load()).clone();
        let config = gen_server_config(cfg, &mut crypto);
        self.inner.set_server_config(Some(config));
        self.zero_rtt.store(cfg.zero_rtt, Relaxed);
        self.crypto.store(crypto.into());
        Ok(())
    }
    async fn accept(&self) -> Result<Self::C, QuicErrorRepr> {
        self.conn_recv
            .lock()
            .await
            .recv()
            .await
            .ok_or(QuicEndpointClosed)
            .and_then(|x| x)
    }
}

async fn accept_handshaked(
    conn: quinn::Incoming,
    zero_rtt: bool,
) -> Result<Connection, QuicErrorRepr> {
    let mut conn = conn.accept()?;
    let _ = conn.handshake_data().await?;
    let connection = if zero_rtt {
        match conn.into_0rtt() {
            Ok(conn) => {
                let conn_clone = conn.clone();

                tokio::spawn(
                                async move {
                                    if let Err(error) = conn_clone.authenticated().await {
                                        debug!(event = "quic:zero_rtt_handshake_failed", %error, "0-RTT handshake failed");
                                        return;
                                    }
                                    debug!(event = "quic:zero_rtt_handshake_completed", "0-RTT handshake completed");
                                    if conn_clone.is_jls() == Some(false) {
                                        error!(event = "jls:jls_authentication_failed", "JLS hijacked or wrong pwd/iv");
                                        conn_clone.close(0u8.into(), b"");
                                    }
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
    if connection.is_jls() == Some(false) {
        error!(
            event = "jls:jls_authentication_failed",
            "JLS hijacked or wrong pwd/iv"
        );
        return Err(QuicErrorRepr::JlsAuthFailed);
    }
    Ok(connection)
}

fn gen_server_config(
    cfg: &ShadowQuicServerCfg,
    crypto: &mut RustlsServerConfig,
) -> quinn::ServerConfig {
    crypto.alpn_protocols = cfg
        .alpn
        .iter()
        .cloned()
        .map(|alpn| alpn.into_bytes())
        .collect();
    crypto.max_early_data_size = if cfg.zero_rtt { u32::MAX } else { 0 };
    crypto.send_half_rtt_data = cfg.zero_rtt;

    let mut jls_config = quinn::rustls::jls::JlsServerConfig::default();
    for user in &cfg.users {
        jls_config = jls_config.add_user(user.password.clone(), user.username.clone());
    }
    if let Some(sni) = &cfg.server_name {
        jls_config = jls_config.with_server_name(sni.clone());
    }
    jls_config = jls_config
        .with_rate_limit(cfg.jls_upstream.rate_limit)
        .with_upstream_addr(cfg.jls_upstream.addr.clone())
        .enable(true);
    crypto.jls_config = jls_config.into();

    let mut tp_cfg = TransportConfig::default();

    let mtudis = if cfg.mtu_discovery {
        let mut mtudis = MtuDiscoveryConfig::default();
        mtudis.black_hole_cooldown(Duration::from_secs(120));
        mtudis.interval(Duration::from_secs(90));
        mtudis.blackhole_reset_mtu(cfg.blackhole_detection);
        mtudis.black_hole_threshold(cfg.blackhole_threshold);
        Some(mtudis)
    } else {
        None
    };

    tp_cfg
        .max_concurrent_bidi_streams(cfg.max_concurrent_bidi_streams.into())
        .max_concurrent_uni_streams(cfg.max_concurrent_uni_streams.into())
        .mtu_discovery_config(mtudis)
        .min_mtu(cfg.min_mtu)
        .initial_mtu(cfg.initial_mtu)
        .enable_segmentation_offload(cfg.gso);

    if !cfg.gso {
        tracing::warn!(
            event = "quic:gso_disabled",
            "disabling QUIC segmentation offload (GSO)"
        );
    }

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
            warn!(
                event = "recovery:controller_fallback",
                "BBR3 is not implemented yet in client, fallback to BBR"
            );
            tp_cfg.congestion_controller_factory(Arc::new(BbrConfig::default()))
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
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(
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

    config.transport_config(Arc::new(tp_cfg));
    if let Some(fec) = &cfg.fec {
        config
            .initial_fec_transmit(to_quinn_initial_fec_config(fec.tx))
            .initial_fec_receive(to_quinn_initial_fec_config(fec.rx));
    }
    config
}

impl From<quinn::ConnectionError> for QuicErrorRepr {
    fn from(value: quinn::ConnectionError) -> Self {
        QuicErrorRepr::QuicConnection(format!("{}", value))
    }
}

impl From<quinn::ConnectError> for QuicErrorRepr {
    fn from(value: quinn::ConnectError) -> Self {
        QuicErrorRepr::QuicConnect(format!("{}", value))
    }
}

impl From<quinn::SendDatagramError> for QuicErrorRepr {
    fn from(value: quinn::SendDatagramError) -> Self {
        QuicErrorRepr::QuicSendDatagramError(format!("{}", value))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    struct LoopbackFactory;

    #[async_trait]
    impl SocketFactory for LoopbackFactory {
        async fn create_socket(&self) -> io::Result<Socket> {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            socket.bind(&SocketAddr::from(([127, 0, 0, 1], 0)).into())?;
            Ok(socket)
        }
    }

    #[tokio::test]
    async fn client_hooks_are_applied() {
        let sockets = Arc::new(AtomicUsize::new(0));
        let cryptos = Arc::new(AtomicUsize::new(0));
        let transports = Arc::new(AtomicUsize::new(0));
        let hooks = ClientHooks {
            socket: Some({
                let sockets = sockets.clone();
                Arc::new(move |socket| {
                    sockets.fetch_add(1, Relaxed);
                    Ok(socket)
                })
            }),
            crypto: Some({
                let cryptos = cryptos.clone();
                Arc::new(move |crypto| {
                    cryptos.fetch_add(1, Relaxed);
                    crypto
                })
            }),
            transport: Some({
                let transports = transports.clone();
                Arc::new(move |_: &mut TransportConfig| {
                    transports.fetch_add(1, Relaxed);
                })
            }),
        };

        let end = EndClient::new_with_hooks(
            &ShadowQuicClientCfg::default(),
            Arc::new(LoopbackFactory),
            &hooks,
        )
        .await
        .unwrap();
        assert_eq!(sockets.load(Relaxed), 1);
        assert_eq!(cryptos.load(Relaxed), 1);
        assert_eq!(transports.load(Relaxed), 1);

        // Port hopping rebinds through the same socket hook.
        end.rebind(UdpSocket::bind("127.0.0.1:0").unwrap()).unwrap();
        assert_eq!(sockets.load(Relaxed), 2);
    }
}
