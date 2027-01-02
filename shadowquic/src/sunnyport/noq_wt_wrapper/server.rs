use std::{
    io,
    net::SocketAddr,
    sync::{Arc, Mutex as StdMutex},
};

use async_trait::async_trait;
use noq::{Endpoint, PathId, ServerConfig, TransportConfig, crypto::rustls::QuicServerConfig};
use notify::RecommendedWatcher;
use rustls::crypto::CryptoProvider;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::Mutex;
use web_transport_noq::Server;

use crate::{
    config::SunnyPortServerCfg,
    error::{SError, SResult},
    quic::{MAX_DATAGRAM_WINDOW, QuicErrorRepr, QuicServer},
    utils::{dual_socket::ToCanonical, dynamic_cert::DynamicCertResolver},
};

use super::{
    Connection, crypto_provider,
    transport::{configure_congestion_control, mtu_discovery, var_int},
    webtransport_alpn,
};

#[derive(Clone)]
pub struct EndServer {
    pub(super) endpoint: Endpoint,
    bind_addr: SocketAddr,
    server: Arc<Mutex<Server>>,
    cert_watcher: Arc<StdMutex<RecommendedWatcher>>,
}

impl EndServer {
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }
}

#[async_trait]
impl QuicServer for EndServer {
    type C = Connection;
    type SC = SunnyPortServerCfg;

    async fn new(cfg: &Self::SC) -> SResult<Self> {
        let (config, watcher) = gen_server_config(cfg)?;
        let runtime =
            noq::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
        let socket = Socket::new(
            Domain::for_address(cfg.bind_addr),
            Type::DGRAM,
            Some(Protocol::UDP),
        )?;
        if let SocketAddr::V6(addr) = cfg.bind_addr {
            if addr.ip().is_unspecified() || addr.ip().to_ipv4_mapped().is_some() {
                let _ = socket.set_only_v6(false);
            } else {
                // Winsock rejects IPv4 options on a socket bound to a specific IPv6 address.
                socket.set_only_v6(true)?;
            }
        }
        socket.bind(&cfg.bind_addr.into())?;
        socket.set_nonblocking(true)?;
        let endpoint = Endpoint::new(Default::default(), Some(config), socket.into(), runtime)?;
        Ok(Self {
            server: Arc::new(Mutex::new(Server::new(endpoint.clone()))),
            endpoint,
            bind_addr: cfg.bind_addr,
            cert_watcher: Arc::new(StdMutex::new(watcher)),
        })
    }

    async fn accept(&self) -> Result<Self::C, QuicErrorRepr> {
        let request = self
            .server
            .lock()
            .await
            .accept()
            .await
            .ok_or(QuicErrorRepr::QuicEndpointClosed)?;
        let addr = request
            .conn()
            .path(PathId::ZERO)
            .and_then(|path| path.remote_address().ok())
            .ok_or_else(|| QuicErrorRepr::QuicConnection("peer address unavailable".into()))?;
        let session = request
            .ok()
            .await
            .map_err(|err| QuicErrorRepr::QuicConnection(err.to_string()))?;
        Ok(Connection(session, addr.to_canonical()))
    }

    async fn update_config(&self, cfg: &Self::SC) -> SResult<()> {
        if cfg.bind_addr != self.bind_addr {
            return Err(SError::InvalidConfig(
                "changing SunnyPort's bind address requires restarting the listener".into(),
            ));
        }
        let (config, watcher) = gen_server_config(cfg)?;
        self.endpoint.set_server_config(Some(config));
        *self
            .cert_watcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = watcher;
        Ok(())
    }
}

fn gen_server_config(cfg: &SunnyPortServerCfg) -> SResult<(ServerConfig, RecommendedWatcher)> {
    let alpn = webtransport_alpn(&cfg.alpn)?;
    let provider = CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(crypto_provider::default_provider()));
    let (resolver, watcher) =
        DynamicCertResolver::new(&cfg.key_path, &cfg.cert_path, provider.clone())?;
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SError::RustlsError(err.to_string()))?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(resolver));
    tls.alpn_protocols = alpn;
    tls.max_early_data_size = if cfg.zero_rtt { u32::MAX } else { 0 };
    let crypto =
        QuicServerConfig::try_from(tls).map_err(|err| SError::RustlsError(err.to_string()))?;

    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(cfg.max_concurrent_bidi_streams.into())
        .max_concurrent_uni_streams(cfg.max_concurrent_uni_streams.into())
        .mtu_discovery_config(mtu_discovery(cfg.mtu_discovery))
        .min_mtu(cfg.min_mtu)
        .enable_segmentation_offload(cfg.gso)
        .initial_mtu(cfg.initial_mtu)
        .stream_receive_window(var_int(cfg.stream_receive_window))
        .datagram_receive_buffer_size(Some(MAX_DATAGRAM_WINDOW as usize))
        .datagram_send_buffer_size(MAX_DATAGRAM_WINDOW as usize)
        .max_concurrent_multipath_paths(0);
    if let Some(window) = cfg.receive_window {
        transport.receive_window(var_int(window));
    }
    if let Some(window) = cfg.send_window {
        transport.send_window(window);
    }
    configure_congestion_control(&mut transport, &cfg.congestion_control);

    let mut config = ServerConfig::with_crypto(Arc::new(crypto));
    config.transport_config(Arc::new(transport));
    Ok((config, watcher))
}
