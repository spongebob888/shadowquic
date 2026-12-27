use std::{
    net::{SocketAddr, UdpSocket},
    sync::Arc,
    time::Duration,
};

use crate::{
    Stoppable,
    error::{SError, SResult},
    msgs::squic::{ConnStats, FECStats, SQExtError},
    utils::socket_opt::SocketFactory,
};
use async_trait::async_trait;
use bytes::Bytes;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};

// 4 times larger than quinn default value
// Better decrease the size for portable device
pub const MAX_WINDOW_BASE: u64 = 4 * 12_500_000 * 100 / 1000; // 100ms RTT
pub const MAX_STREAM_WINDOW: u64 = MAX_WINDOW_BASE;
pub const MAX_SEND_WINDOW: u64 = MAX_WINDOW_BASE * 8;
pub const MAX_DATAGRAM_WINDOW: u64 = MAX_WINDOW_BASE * 2;

// #[cfg(feature = "gm-quic")]
// mod gm_quic_wrapper;
// #[cfg(feature = "gm-quic")]
// pub use gm_quic_wrapper::{Connection, EndClient, EndServer, QuicErrorRepr};

#[async_trait]
pub trait QuicClient: Send + Sync {
    type C: QuicConnection;
    type SC: Clone + Send + Sync + 'static;
    #[deprecated = "use new_with_socket_factory or new_with_socket_factories instead"]
    async fn new(cfg: &Self::SC) -> SResult<Self>
    where
        Self: Sized;
    async fn new_with_socket_factories(
        cfg: &Self::SC,
        socket_factories: &[Arc<dyn SocketFactory>],
    ) -> SResult<Self>
    where
        Self: Sized,
    {
        let primary = socket_factories
            .first()
            .ok_or_else(|| SError::InvalidConfig("missing primary socket factory".into()))?;
        Self::new_with_socket_factory(cfg, primary.clone()).await
    }
    async fn new_with_socket_factory(
        cfg: &Self::SC,
        socket_factory: Arc<dyn SocketFactory>,
    ) -> SResult<Self>
    where
        Self: Sized,
    {
        Self::new_with_socket_factories(cfg, &[socket_factory]).await
    }
    async fn connect(&self, addr: SocketAddr, server_name: &str) -> Result<Self::C, QuicErrorRepr>;
    fn rebind(&self, _socket: UdpSocket) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}
#[async_trait]
pub trait QuicServer: Send + Sync {
    type C: QuicConnection;
    type SC: Clone + Send + Sync + 'static;
    async fn new(cfg: &Self::SC) -> SResult<Self>
    where
        Self: Sized;
    async fn accept(&self) -> Result<Self::C, QuicErrorRepr>;
    async fn update_config(&self, cfg: &Self::SC) -> SResult<()>;
}

#[async_trait]
pub trait QuicConnection: Send + Sync + Clone + 'static {
    type SendStream: AsyncWrite + Unpin + Send + Sync + 'static;
    type RecvStream: AsyncRead + Unpin + Send + Sync + 'static;
    async fn open_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr>;
    async fn accept_bi(&self) -> Result<(Self::SendStream, Self::RecvStream, u64), QuicErrorRepr>;
    async fn open_uni(&self) -> Result<(Self::SendStream, u64), QuicErrorRepr>;
    async fn accept_uni(&self) -> Result<(Self::RecvStream, u64), QuicErrorRepr>;
    async fn read_datagram(&self) -> Result<Bytes, QuicErrorRepr>;
    async fn send_datagram(&self, bytes: Bytes) -> Result<(), QuicErrorRepr>;
    /// Open and validate a path through an existing local UDP socket.
    async fn add_path(
        &self,
        _local_addr: SocketAddr,
        _dst_addr: SocketAddr,
    ) -> Result<(), QuicErrorRepr> {
        Err(QuicErrorRepr::QuicIoError(
            "this QUIC backend does not support adding paths".into(),
        ))
    }
    fn close(&self, error_code: u64, reason: &[u8]);
    fn close_reason(&self) -> Option<QuicErrorRepr>;
    fn remote_address(&self) -> SocketAddr;
    fn peer_id(&self) -> u64;
    fn get_conn_stats(&self) -> Option<ConnStats> {
        None
    }
}

impl<T: QuicConnection> Stoppable for T {
    fn stop(&self) {
        self.close(0, b"stopped by user");
    }
}

pub trait AuthedConn {
    fn authed_user(&self) -> Option<String>;
}

#[async_trait::async_trait]
pub trait FecConn {
    /// Return local FEC counters, or `None` if the backend doesn't expose them.
    fn get_fec_stats(&self) -> Option<FECStats> {
        None
    }
    fn supports_fec(&self) -> bool {
        false
    }
    async fn wait_fec_ready(&self) -> Result<(), QuicErrorRepr> {
        Ok(())
    }
    fn arm_fec_receive(&self, _n: u8, _k: u8, _flush_timeout: Duration) -> Result<(), SQExtError> {
        Err(SQExtError::NotAvailable)
    }
    fn enable_fec_transmit(
        &self,
        _n: u8,
        _k: u8,
        _flush_timeout: Duration,
        _repair_symbols: Option<u8>,
    ) -> Result<(), SQExtError> {
        Err(SQExtError::NotAvailable)
    }
}

pub trait SQConnTrait: QuicConnection + FecConn {}

impl<T: QuicConnection + FecConn> SQConnTrait for T {}

#[derive(Error, Debug)]
#[error(transparent)]
pub enum QuicErrorRepr {
    // gm-quic errors
    #[error("QUIC IO Error:{0}")]
    QuicIoError(String),
    #[error("QUIC Error:{0}")]
    QuicBaseError(String),
    #[error("Failed to build Quic Listener:{0}")]
    QuicListenerBuilderError(String),

    // quinn errors
    #[error("QUIC Connect Error:{0}")]
    QuicConnect(String),
    #[error("QUIC Connection Error:{0}")]
    QuicConnection(String),
    #[error("QUIC Write Error:{0}")]
    QuicWrite(String),
    #[error("QUIC ReadExact Error:{0}")]
    QuicReadExactError(String),
    #[error("QUIC SendDatagramError:{0}")]
    QuicSendDatagramError(String),
    #[error("JLS Authentication failed")]
    JlsAuthFailed,

    #[error("Quic Endpoint Closed")]
    QuicEndpointClosed,
}
