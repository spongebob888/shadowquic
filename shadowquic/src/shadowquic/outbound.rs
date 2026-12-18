use async_trait::async_trait;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{Mutex, OnceCell, SetOnce};
use tracing::{Instrument, instrument};

use super::quinn_wrapper::EndClient;
use tracing::{error, info};

use crate::{
    Outbound,
    config::{AuthUser, ShadowQuicClientCfg},
    dns::ResolverManager,
    error::SError,
    msgs::squic::{SQExtError, UserStats},
    quic::QuicClient,
    squic::{
        inbound::UserManager,
        outbound::{self, SQClientConn},
    },
    utils::socket_opt::{SocketFactory, UdpSocketFactory},
};

use crate::squic::{SQConn, handle_udp_packet_recv};

pub type ShadowQuicConn = SQClientConn<<EndClient as QuicClient>::C>;

/// Samples a port hopping interval in milliseconds uniformly from
/// `[interval, interval + jitter]`. The upper bound saturates so a large
/// `interval` or `jitter` can never overflow.
fn port_hopping_interval(interval: u64, jitter: u64) -> u64 {
    rand::random_range(interval..=interval.saturating_add(jitter))
}

pub struct ShadowQuicClient {
    pub quic_conn: Mutex<Option<ShadowQuicConn>>,
    pub config: ShadowQuicClientCfg,
    /// Endpoint used for IPv4 remote addresses.
    pub quic_end_v4: OnceCell<EndClient>,
    /// Endpoint used for IPv6 remote addresses.
    /// An endpoint bound to an IPv4 socket cannot connect to an IPv6 address,
    /// so each address family keeps its own endpoint.
    pub quic_end_v6: OnceCell<EndClient>,
    pub addr_resolver: Arc<dyn crate::dns::DnsService>,
    pub socket_factory: Arc<dyn SocketFactory>,
}
impl ShadowQuicClient {
    pub fn new(cfg: ShadowQuicClientCfg, resolver_manager: Arc<ResolverManager>) -> Self {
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
        Self {
            quic_conn: Mutex::new(None),
            quic_end_v4: OnceCell::new(),
            quic_end_v6: OnceCell::new(),
            socket_factory: Arc::new(UdpSocketFactory {
                addr: cfg.addr.clone(),
                interface: cfg.socket_opt.bind_interface.clone(),
                fw_mark: cfg.socket_opt.fw_mark,
                protect_path: cfg.protect_path.clone(),
                try_dual_stack: true,
                resolver: addr_resolver.clone(),
            }),
            addr_resolver,
            config: cfg,
        }
    }
    pub async fn init_endpoint(&self) -> Result<EndClient, SError> {
        EndClient::new_with_socket_factory(&self.config, self.socket_factory.clone()).await
    }

    /// Build a socket factory bound to the address family of the resolved remote
    /// address. Creating the socket from the configured hostname can pick the other
    /// family when DNS returns A and AAAA records in a different order.
    fn socket_factory_for(&self, addr: SocketAddr) -> Arc<dyn SocketFactory> {
        Arc::new(UdpSocketFactory {
            addr: addr.to_string(),
            interface: self.config.socket_opt.bind_interface.clone(),
            fw_mark: self.config.socket_opt.fw_mark,
            protect_path: self.config.protect_path.clone(),
            try_dual_stack: false,
            resolver: self.addr_resolver.clone(),
        })
    }

    async fn init_endpoint_for(&self, addr: SocketAddr) -> Result<EndClient, SError> {
        EndClient::new_with_socket_factory(&self.config, self.socket_factory_for(addr)).await
    }

    async fn endpoint_for(&self, addr: SocketAddr) -> Result<EndClient, SError> {
        let cell = if addr.is_ipv6() {
            &self.quic_end_v6
        } else {
            &self.quic_end_v4
        };
        let end = cell
            .get_or_try_init(|| self.init_endpoint_for(addr))
            .await?;
        Ok(end.clone())
    }

    pub async fn get_conn(&self) -> Result<ShadowQuicConn, SError> {
        let addr =
            crate::dns::resolve_destination(&*self.addr_resolver, &self.config.addr.parse()?, None)
                .await?;
        let end = self.endpoint_for(addr).await?;
        let conn = end.connect(addr, &self.config.server_name).await?;

        let conn = SQConn::new(
            conn,
            SetOnce::new_with(Some(Ok(self.config.username.clone()))),
        );

        let conn_clone = conn.clone();
        let mut task = tokio::task::JoinSet::new();
        task.spawn(
            async move {
                let _ = handle_udp_packet_recv(conn_clone).await.map_err(|x| {
                    error!(
                        event = "shadowquic:datagram_receive_failed",
                        "handle udp packet recv error: {}", x
                    )
                });
                Ok(())
            }
            .in_current_span(),
        );
        let port_hopping = &self.config.port_hopping;
        let _conn_clone = conn.clone();
        if port_hopping.enable {
            let interval = *port_hopping.interval;
            let jitter = *port_hopping.interval_jitter;
            let socket_factory = self.socket_factory_for(addr);

            task.spawn(
                async move {
                    loop {
                        let interval_ms = port_hopping_interval(interval, jitter);
                        tokio::time::sleep(Duration::from_millis(interval_ms)).await;
                        end.rebind(socket_factory.create_socket().await?.into())?;
                        tracing::trace!(event = "shadowquic:rebind", "shadowquic rebind")
                    }
                }
                .in_current_span(),
            );
        }
        Ok(SQClientConn {
            sq_conn: conn,
            bg_task: task.into(),
        })
    }
    #[hotpath::measure(impl_type = "ShadowQuicClient")]
    async fn prepare_conn(&self) -> Result<ShadowQuicConn, SError> {
        // Serialize cache refreshes so concurrent requests reuse one connection.
        let mut quic_conn = self.quic_conn.lock().await;
        // delete connection if closed.
        quic_conn.take_if(|x| {
            x.close_reason().is_some_and(|x| {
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

#[async_trait]
impl UserManager for ShadowQuicClient {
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
impl Outbound for ShadowQuicClient {
    #[instrument(name = "outbound", skip_all, fields(tag = %self.config.tag))]
    async fn handle(&self, req: crate::ProxyRequest) -> Result<(), crate::error::SError> {
        let conn = tokio::time::timeout(std::time::Duration::from_secs(10), self.prepare_conn())
            .await
            .map_err(std::io::Error::from)??;

        let over_stream = self.config.over_stream;
        outbound::handle_request(
            req,
            conn.sq_conn,
            over_stream,
            self.config.half_close_timeout,
        )
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_hopping_interval_samples_within_jitter_range() {
        for _ in 0..1000 {
            let ms = port_hopping_interval(1000, 500);
            assert!((1000..=1500).contains(&ms), "sampled {ms} out of range");
        }
    }

    #[tokio::test]
    async fn endpoint_cache_is_keyed_by_remote_address_family() {
        let cfg = ShadowQuicClientCfg {
            addr: "127.0.0.1:9".into(),
            server_name: "localhost".into(),
            username: "u".into(),
            password: "p".into(),
            ..Default::default()
        };
        let client = ShadowQuicClient::new(cfg, Arc::new(ResolverManager::new()));
        let v4_addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let v6_addr: SocketAddr = "[::1]:9".parse().unwrap();

        let v4 = client.endpoint_for(v4_addr).await.unwrap();
        let v6 = client.endpoint_for(v6_addr).await.unwrap();
        let v4_local = v4.local_addr().unwrap();
        let v6_local = v6.local_addr().unwrap();

        // The configured server address is IPv4, but an IPv6 remote still needs an
        // IPv6-capable endpoint, otherwise quinn rejects the connect with
        // InvalidRemoteAddress.
        assert!(v4_local.is_ipv4(), "IPv4 endpoint bound to {v4_local}");
        assert!(v6_local.is_ipv6(), "IPv6 endpoint bound to {v6_local}");
        assert_ne!(v4_local, v6_local);

        // Same family reuses the cached endpoint.
        assert_eq!(
            client
                .endpoint_for(v4_addr)
                .await
                .unwrap()
                .local_addr()
                .unwrap(),
            v4_local
        );
        assert_eq!(
            client
                .endpoint_for(v6_addr)
                .await
                .unwrap()
                .local_addr()
                .unwrap(),
            v6_local
        );
    }

    #[test]
    fn port_hopping_interval_without_jitter_is_fixed() {
        assert_eq!(port_hopping_interval(1000, 0), 1000);
    }

    #[test]
    fn port_hopping_interval_saturates_instead_of_overflowing() {
        assert_eq!(port_hopping_interval(u64::MAX, 0), u64::MAX);
        assert_eq!(port_hopping_interval(u64::MAX, u64::MAX), u64::MAX);
        assert!(port_hopping_interval(u64::MAX - 10, u64::MAX) >= u64::MAX - 10);
    }
}
