use std::{
    io,
    net::{Ipv6Addr, SocketAddr, UdpSocket},
    sync::Arc,
};

use async_trait::async_trait;
use bytes::Bytes;
#[cfg(feature = "aws-lc-rs")]
use rustls::crypto::aws_lc_rs as crypto_provider;
#[cfg(all(feature = "ring", not(feature = "aws-lc-rs")))]
use rustls::crypto::ring as crypto_provider;
use url::Url;
use web_transport_noq::{ALPN, RecvStream, SendStream, Session, SessionError};

use crate::{
    config::SunnyPortClientCfg,
    dns::ResolverManager,
    error::{SError, SResult},
    quic::{FecConn, QuicClient, QuicConnection, QuicErrorRepr},
    utils::{dual_socket::ToCanonical, socket_opt::SocketFactory},
};

use super::outbound::client_socket_factories;
use client_config::gen_client_config;

mod brutal;
mod client_config;
mod server;
mod transport;

pub use server::EndServer;

fn webtransport_alpn(configured: &[String]) -> SResult<Vec<Vec<u8>>> {
    if !configured.is_empty() && !configured.iter().any(|alpn| alpn == ALPN) {
        return Err(SError::InvalidConfig(format!(
            "SunnyPort requires the {ALPN} ALPN"
        )));
    }
    Ok(vec![ALPN.as_bytes().to_vec()])
}

#[derive(Clone)]
pub struct Connection(Session, SocketAddr);

#[derive(Clone)]
pub struct EndClient(noq::Endpoint);

#[async_trait]
impl QuicClient for EndClient {
    type SC = SunnyPortClientCfg;
    type C = Connection;

    async fn new(cfg: &Self::SC) -> SResult<Self> {
        #[cfg(feature = "dns-server")]
        let tag = crate::dns::DEFAULT_SYSTEM_DNS_TAG;
        #[cfg(not(feature = "dns-server"))]
        let tag = "";
        let resolver = ResolverManager::new()
            .resolver(tag)
            .expect("resolver manager provides a system resolver");
        let factories = client_socket_factories(cfg, resolver, false);
        Self::new_with_socket_factories(cfg, &factories).await
    }

    async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Self::C, QuicErrorRepr> {
        let connecting = self
            .0
            .connect(addr, server_name)
            .map_err(|err| QuicErrorRepr::QuicConnect(err.to_string()))?;
        let host = match server_name.parse::<Ipv6Addr>() {
            Ok(ip) => format!("[{ip}]"),
            Err(_) => server_name.to_owned(),
        };
        let url = Url::parse(&format!("https://{host}:{}/", addr.port()))
            .map_err(|err| QuicErrorRepr::QuicConnect(err.to_string()))?;
        let conn = connecting
            .await
            .map_err(|err| QuicErrorRepr::QuicConnection(err.to_string()))?;
        let session = Session::connect(conn, url)
            .await
            .map_err(|err| QuicErrorRepr::QuicConnect(err.to_string()))?;
        Ok(Connection(session, addr.to_canonical()))
    }

    async fn new_with_socket_factories(
        cfg: &Self::SC,
        socket_factories: &[Arc<dyn SocketFactory>],
    ) -> SResult<Self> {
        let [factory] = socket_factories else {
            return Err(SError::InvalidConfig(format!(
                "SunnyPort requires one socket factory, got {}",
                socket_factories.len()
            )));
        };
        let config = gen_client_config(cfg)?;
        let runtime =
            noq::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
        let socket = factory.create_socket().await?.into();
        let endpoint = noq::Endpoint::new(Default::default(), None, socket, runtime)?;
        endpoint.set_default_client_config(config);
        Ok(Self(endpoint))
    }

    fn rebind(&self, socket: UdpSocket) -> io::Result<()> {
        self.0.rebind(socket)
    }
}
#[async_trait]
impl QuicConnection for Connection {
    type RecvStream = RecvStream;
    type SendStream = SendStream;

    async fn open_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        let (send, recv) = self.0.open_bi().await?;
        let id = send.quic_id().into();
        Ok((send, recv, id))
    }

    async fn accept_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr> {
        let (send, recv) = self.0.accept_bi().await?;
        let id = send.quic_id().into();
        Ok((send, recv, id))
    }

    async fn open_uni(&self) -> Result<(Self::SendStream, u64), QuicErrorRepr> {
        let send = self.0.open_uni().await?;
        let id = send.quic_id().into();
        Ok((send, id))
    }

    async fn accept_uni(&self) -> Result<(Self::RecvStream, u64), QuicErrorRepr> {
        let recv = self.0.accept_uni().await?;
        let id = recv.quic_id().into();
        Ok((recv, id))
    }

    async fn read_datagram(&self) -> Result<Bytes, QuicErrorRepr> {
        Ok(self.0.read_datagram().await?)
    }

    async fn send_datagram(&self, bytes: Bytes) -> Result<(), QuicErrorRepr> {
        Ok(self.0.send_datagram(bytes)?)
    }

    fn close_reason(&self) -> Option<QuicErrorRepr> {
        self.0.close_reason().map(Into::into)
    }

    fn remote_address(&self) -> SocketAddr {
        self.0
            .path(noq::PathId::ZERO)
            .and_then(|path| path.remote_address().ok())
            .map(|addr| addr.to_canonical())
            .unwrap_or(self.1)
    }

    fn peer_id(&self) -> u64 {
        self.0.stable_id() as u64
    }
    fn close(&self, code: u64, reason: &[u8]) {
        self.0.close(code as u32, reason);
    }
}

impl FecConn for Connection {}

impl From<SessionError> for QuicErrorRepr {
    fn from(value: SessionError) -> QuicErrorRepr {
        match value {
            SessionError::SendDatagramError(err) => Self::QuicSendDatagramError(err.to_string()),
            err => Self::QuicConnection(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests;
