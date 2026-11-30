use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::{Mutex, OnceCell, SetOnce};
use tracing::{Instrument, instrument};

use super::EndClient;
#[cfg(feature = "sunnyquic-noq")]
use tracing::{debug, warn};
use tracing::{error, info};

use crate::{
    Outbound,
    config::{AuthUser, Interface, SunnyQuicClientCfg},
    dns::{DnsService, ResolverManager},
    error::SError,
    msgs::squic::{SQExtError, UserStats},
    quic::{QuicClient, QuicConnection},
    squic::{
        auth_sunny,
        inbound::UserManager,
        outbound::{self, SQClientConn},
    },
    sunnyquic::gen_sunny_user_hash,
    utils::socket_opt::{SocketFactory, UdpSocketFactory},
};

use crate::squic::{SQConn, handle_udp_packet_recv};

pub type SunnyQuicConn = SQClientConn<<EndClient as QuicClient>::C>;

pub(super) fn client_socket_factories(
    cfg: &SunnyQuicClientCfg,
    resolver: Arc<dyn DnsService>,
    try_dual_stack: bool,
) -> Vec<Arc<dyn SocketFactory>> {
    let primary = UdpSocketFactory {
        addr: cfg.addr.clone(),
        interface: cfg.socket_opt.bind_interface.clone(),
        fw_mark: cfg.socket_opt.fw_mark,
        protect_path: cfg.protect_path.clone(),
        try_dual_stack,
        resolver,
    };
    let mut factories: Vec<Arc<dyn SocketFactory>> = vec![Arc::new(primary.clone())];
    let default_binding = primary.interface.clone().map(|binding| match binding {
        Interface::Address(mut addr) => {
            addr.set_port(0);
            Interface::Address(addr)
        }
        binding => binding,
    });
    for path in &cfg.extra_paths {
        factories.push(Arc::new(UdpSocketFactory {
            addr: path.addr.to_string(),
            interface: path.bind_addr.clone().or_else(|| default_binding.clone()),
            ..primary.clone()
        }));
    }
    factories
}

pub struct SunnyQuicClient {
    pub quic_conn: Mutex<Option<SunnyQuicConn>>,
    pub config: SunnyQuicClientCfg,
    pub quic_end: OnceCell<EndClient>,
    pub addr_resolver: Arc<dyn crate::dns::DnsService>,
    // Each path has one SocketFactory
    pub socket_factory: Vec<Arc<dyn SocketFactory>>,
}
impl SunnyQuicClient {
    pub fn new(cfg: SunnyQuicClientCfg, resolver_manager: Arc<ResolverManager>) -> Self {
        #[cfg(feature = "dns-server")]
        let tag = cfg
            .addr_resolver
            .clone()
            .unwrap_or(crate::dns::DEFAULT_SYSTEM_DNS_TAG.to_string());
        #[cfg(not(feature = "dns-server"))]
        let tag = String::new();
        let addr_resolver = resolver_manager
            .resolver(&tag)
            .unwrap_or_else(|| panic!("dns resolver not found: {}", tag));
        let factories = client_socket_factories(&cfg, addr_resolver.clone(), false);
        Self {
            quic_conn: Mutex::new(None),
            quic_end: OnceCell::new(),
            socket_factory: factories,
            addr_resolver,
            config: cfg,
        }
    }
    pub async fn init_endpoint(&self) -> Result<EndClient, SError> {
        EndClient::new_with_socket_factories(&self.config, &self.socket_factory).await
    }

    pub async fn get_conn(&self) -> Result<SunnyQuicConn, SError> {
        let addr =
            crate::dns::resolve_destination(&*self.addr_resolver, &self.config.addr.parse()?, None)
                .await?;
        let end = self
            .quic_end
            .get_or_try_init(|| self.init_endpoint())
            .await?;
        let conn = QuicClient::connect(end, addr, &self.config.server_name).await?;

        #[cfg(feature = "sunnyquic-noq")]
        if !self.config.extra_paths.is_empty() {
            tokio::spawn(
                add_extra_paths(
                    conn.clone(),
                    self.config.extra_paths.clone(),
                    self.addr_resolver.clone(),
                )
                .in_current_span(),
            );
        }

        let conn = SQConn::new(conn, SetOnce::new());

        let username = self.config.username.clone();
        let password = self.config.password.clone();
        let conn_clone = conn.clone();
        tokio::spawn(
            async move {
                let _ = auth_sunny(
                    &conn_clone,
                    &username,
                    gen_sunny_user_hash(&username, &password),
                )
                .await
                .map_err(|x| {
                    error!(
                        event = "sunnyquic:authentication_failed",
                        "authentication failed: {}", x
                    )
                });
                let _ = handle_udp_packet_recv(conn_clone).await.map_err(|x| {
                    error!(
                        event = "sunnyquic:datagram_receive_failed",
                        "handle udp packet recv error: {}", x
                    )
                });
            }
            .in_current_span(),
        );
        Ok(SQClientConn {
            sq_conn: conn,
            bg_task: Default::default(),
        })
    }
    async fn prepare_conn(&self) -> Result<SunnyQuicConn, SError> {
        // Serialize cache refreshes so concurrent requests reuse one connection.
        let mut quic_conn = self.quic_conn.lock().await;
        // delete connection if closed.
        quic_conn.take_if(|x| {
            QuicConnection::close_reason(&x.conn).is_some_and(|x| {
                info!(
                    event = "quic:connection_closed",
                    "quic connection closed due to {}", x
                );
                true
            })
        });
        if quic_conn.is_none() {
            *quic_conn = Some(self.get_conn().await?);
        }
        Ok(quic_conn.as_ref().unwrap().clone())
    }
}

#[cfg(feature = "sunnyquic-noq")]
async fn add_extra_paths(
    conn: super::Connection,
    paths: Vec<crate::config::QuicPath>,
    resolver: Arc<dyn DnsService>,
) {
    if let Err(err) = conn.authenticated().await {
        debug!(event = "quic:path_add_failed", %err, "handshake failed");
        return;
    }
    if !conn.is_multipath_enabled() {
        warn!(
            event = "quic:multipath_unavailable",
            "peer did not negotiate multipath"
        );
        return;
    }

    for ((index, &local), path) in conn.bound_addrs().iter().enumerate().skip(1).zip(paths) {
        let strategy = conn.path_dns_strategy(index);
        let conn = conn.clone();
        let resolver = resolver.clone();
        tokio::spawn(
            async move {
                let remote =
                    match crate::dns::resolve_destination(&*resolver, &path.addr, strategy.as_ref())
                        .await
                    {
                        Ok(remote) => remote,
                        Err(err) => {
                            warn!(event = "quic:path_add_failed", remote = %path.addr, %err, "resolving extra path failed");
                            return;
                        }
                    };
                for attempt in 1..=5 {
                    match conn.add_path(local, remote).await {
                        Ok(()) => {
                            debug!(event = "quic:path_added", %local, %remote, "added multipath path");
                            break;
                        }
                        Err(err) if attempt == 5 => {
                            warn!(event = "quic:path_add_failed", %local, %remote, %err, "failed to add multipath path");
                        }
                        Err(err) => {
                            debug!(event = "quic:path_add_retried", %local, %remote, %err, "retrying multipath path");
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        }
                    }
                }
            }
            .in_current_span(),
        );
    }
}

#[async_trait]
impl UserManager for SunnyQuicClient {
    async fn add_user(&self, user: AuthUser) -> Result<(), SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::add_user(&conn, &user.username, &user.password)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn remove_user(&self, username: &str) -> Result<(), SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::remove_user(&conn, username)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn list_users(&self) -> Result<Vec<String>, SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::list_users(&conn)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn get_user_stats(&self, username: &str) -> Result<UserStats, SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::get_user_stats(&conn, username)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn get_all_stats(&self) -> Result<Vec<UserStats>, SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::get_all_stats(&conn)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn kill_user_conns(&self, username: &str) -> Result<(), SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::kill_user_conns(&conn, username)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn clear_user_stats(&self, username: &str) -> Result<(), SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::clear_user_stats(&conn, username)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }

    async fn clear_all_stats(&self) -> Result<(), SQExtError> {
        let conn = self
            .get_conn()
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?;
        outbound::clear_all_stats(&conn)
            .await
            .map_err(|error| SQExtError::Other(error.to_string()))?
    }
}

#[async_trait]
impl Outbound for SunnyQuicClient {
    #[instrument(name = "outbound", skip_all, fields(tag = %self.config.tag))]
    async fn handle(&self, req: crate::ProxyRequest) -> Result<(), crate::error::SError> {
        let conn = tokio::time::timeout(std::time::Duration::from_secs(10), self.prepare_conn())
            .await
            .map_err(std::io::Error::from)??;

        let over_stream = self.config.over_stream;
        let sq_conn = conn.sq_conn.clone();
        match outbound::dispatch(
            req,
            sq_conn.clone(),
            over_stream,
            self.config.half_close_timeout,
        )
        .await?
        {
            // The relay runs here, in the task that accepted the request, so the
            // session ends when this task is aborted with its inbound.
            outbound::Dispatch::Sent(relay) => relay.await,
            outbound::Dispatch::Wedged => {
                // Drop the connection this dispatch gave up on, so the next
                // request dials a new one.
                outbound::evict_if_same(&mut *self.quic_conn.lock().await, &sq_conn, |c| {
                    &c.sq_conn
                });
                Err(SError::OutboundUnavailable)
            }
            outbound::Dispatch::StillActive => Err(SError::OutboundUnavailable),
        }
    }
}
