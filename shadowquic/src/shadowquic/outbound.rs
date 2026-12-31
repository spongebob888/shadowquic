use async_trait::async_trait;
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, OnceCell, SetOnce};
use tracing::{Instrument, instrument};

use super::quinn_wrapper::{ClientHooks, EndClient};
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
    pub quic_end: OnceCell<EndClient>,
    pub addr_resolver: Arc<dyn crate::dns::DnsService>,
    pub socket_factory: Arc<dyn SocketFactory>,
    /// Customizations of the QUIC endpoint, applied when it is created.
    pub quic_hooks: ClientHooks,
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
            quic_end: OnceCell::new(),
            socket_factory: Arc::new(UdpSocketFactory {
                addr: cfg.addr.clone(),
                interface: cfg.socket_opt.bind_interface.clone(),
                fw_mark: cfg.socket_opt.fw_mark,
                protect_path: cfg.protect_path.clone(),
                try_dual_stack: true,
                resolver: addr_resolver.clone(),
                addr_dns_strategy: Some(cfg.addr_dns_strategy),
            }),
            addr_resolver,
            config: cfg,
            quic_hooks: ClientHooks::default(),
        }
    }
    pub async fn init_endpoint(&self) -> Result<EndClient, SError> {
        EndClient::new_with_hooks(&self.config, self.socket_factory.clone(), &self.quic_hooks).await
    }

    pub async fn get_conn(&self) -> Result<ShadowQuicConn, SError> {
        let server = &self.config.addr;
        let addr = crate::dns::resolve_destination(
            &*self.addr_resolver,
            server,
            server.is_domain().then_some(&self.config.addr_dns_strategy),
        )
        .await?;
        let initialized = self.quic_end.initialized();
        let end = self
            .quic_end
            .get_or_try_init(|| self.init_endpoint())
            .await?
            .clone();
        if !initialized {
            end.rebind(self.socket_factory.create_socket().await?.into())?;
        }
        let quic_conn = end.connect(addr, &self.config.server_name).await?;
        let is_1rtt_ready = quic_conn.is_jls() == Some(true);

        let conn = SQConn::new(
            quic_conn,
            SetOnce::new_with(Some(Ok(self.config.username.clone()))),
        );
        conn.start_initial_adaptive_fec(self.config.fec.as_ref().and_then(|fec| fec.tx));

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
        if let Some(fec) = self
            .config
            .fec
            .as_ref()
            .filter(|f| f.needs_client_negotiation())
        {
            if is_1rtt_ready {
                outbound::apply_client_fec_negotiation(&conn, fec).await?;
            } else {
                let conn_fec = conn.clone();
                let fec_clone = fec.clone();
                task.spawn(
                    async move {
                        if let Err(error) =
                            outbound::apply_client_fec_negotiation(&conn_fec, &fec_clone).await
                        {
                            tracing::warn!(
                                event = "fec:negotiation_failed",
                                %error,
                                "background 0-RTT FEC negotiation failed"
                            );
                        }
                        Ok(())
                    }
                    .in_current_span(),
                );
            }
        }
        let port_hopping = &self.config.port_hopping;
        let _conn_clone = conn.clone();
        if port_hopping.enable {
            let interval = *port_hopping.interval;
            let jitter = *port_hopping.interval_jitter;
            let socket_factory = self.socket_factory.clone();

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
    use super::port_hopping_interval;

    #[test]
    fn port_hopping_interval_samples_within_jitter_range() {
        for _ in 0..1000 {
            let ms = port_hopping_interval(1000, 500);
            assert!((1000..=1500).contains(&ms), "sampled {ms} out of range");
        }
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
