use std::{net::ToSocketAddrs, sync::Arc};

use crate::{
    TcpSession, UdpRecv, UdpSend, UdpSession,
    msgs::socks5::{
        CmdReply, PasswordAuthReply, PasswordAuthReq, SOCKS5_AUTH_METHOD_PASSWORD,
        SOCKS5_CMD_TCP_CONNECT, SOCKS5_CMD_UDP_ASSOCIATE, SOCKS5_REPLY_SUCCEEDED, SOCKS5_RESERVE,
        SOCKS5_VERSION, SocksAddr,
    },
    socks::UdpSocksWrap,
    utils::socket_opt::{SocketFactory, TcpSocketFactory, UdpSocketFactory},
};
use tokio::{
    io::AsyncReadExt,
    net::{TcpStream, UdpSocket},
    sync::OnceCell,
};

use async_trait::async_trait;
use tracing::{error, instrument};

use crate::{
    Outbound, ProxyRequest,
    config::SocksClientCfg,
    dns::{ResolverManager, resolve_destination},
    error::SError,
    msgs::socks5::{AuthReply, AuthReq, CmdReq, SOCKS5_AUTH_METHOD_NONE, VarVec},
    msgs::{SDecode, SEncode},
};

#[derive(Clone)]
pub struct SocksClient {
    pub cfg: SocksClientCfg,
    pub(crate) tcp_socket_factory: Arc<TcpSocketFactory>,
    pub(crate) addr_resolver: Arc<dyn crate::dns::DnsService>,
}

impl std::fmt::Debug for SocksClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocksClient")
            .field("cfg", &self.cfg)
            .finish()
    }
}

#[async_trait]
impl Outbound for SocksClient {
    #[instrument(name = "outbound", skip_all, fields(tag = %self.cfg.tag))]
    async fn handle(&self, req: ProxyRequest) -> Result<(), SError> {
        let client = self.clone();
        let fut = async move {
            match req {
                ProxyRequest::Tcp(tcp_session) => client.handle_tcp(tcp_session).await,
                ProxyRequest::Udp(udp_session) => client.handle_udp(udp_session).await,
            }
        };
        fut.await?;
        Ok(())
    }
}

impl SocksClient {
    pub fn new(cfg: SocksClientCfg, resolver_manager: Arc<ResolverManager>) -> Self {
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
        let tcp_socket_factory = Arc::new(TcpSocketFactory {
            addr: cfg.addr.clone(),
            keep_alive: false,
            interface: cfg.socket_opt.bind_interface.clone(),
            fw_mark: cfg.socket_opt.fw_mark,
            protect_path: None,
            resolver: addr_resolver.clone(),
        });
        Self {
            cfg,
            tcp_socket_factory,
            addr_resolver,
        }
    }
    async fn authenticate(&self, mut tcp: TcpStream) -> Result<TcpStream, SError> {
        let method = if self.cfg.username.is_some() {
            SOCKS5_AUTH_METHOD_PASSWORD
        } else {
            SOCKS5_AUTH_METHOD_NONE
        };
        let auth = AuthReq {
            version: SOCKS5_VERSION,
            methods: VarVec {
                len: 1,
                contents: vec![method],
            },
        };

        auth.encode(&mut tcp).await?;
        let rep = AuthReply::decode(&mut tcp).await?;
        if rep.version != SOCKS5_VERSION {
            return Err(SError::SocksError("version not supported".into()));
        }
        if rep.method != method {
            return Err(SError::SocksError(
                "authenticate method not supported".into(),
            ));
        }
        if let Some(username) = &self.cfg.username {
            let auth = PasswordAuthReq {
                version: 0x01, // This is password auth version not socks version
                username: VarVec {
                    len: username.len() as u8,
                    contents: username.as_bytes().to_vec(),
                },
                password: VarVec {
                    len: self.cfg.password.as_ref().unwrap().len() as u8,
                    contents: self
                        .cfg
                        .password
                        .as_ref()
                        .ok_or(SError::SocksError("password not provided".into()))?
                        .as_bytes()
                        .to_vec(),
                },
            };
            auth.encode(&mut tcp).await?;
            let rep = PasswordAuthReply::decode(&mut tcp).await?;
            if rep.status != SOCKS5_REPLY_SUCCEEDED {
                return Err(SError::SocksError("authenticate failed".into()));
            }
        }
        Ok(tcp)
    }

    async fn connect_server(&self) -> Result<TcpStream, SError> {
        let server = &self.cfg.addr;
        let addr = resolve_destination(
            self.addr_resolver.as_ref(),
            server,
            server.is_domain().then_some(&self.cfg.addr_dns_strategy),
        )
        .await?;
        let socket = self.tcp_socket_factory.create_socket_for(addr).await?;
        let tcp = tokio::net::TcpSocket::from_std_stream(socket.into())
            .connect(addr)
            .await?;
        tcp.set_nodelay(true)?;
        self.authenticate(tcp).await
    }

    async fn connect_destination(&self, dst: SocksAddr) -> Result<TcpStream, SError> {
        tracing::info!(event = "socks:connection_started", server = %self.cfg.addr, "connect to socks server");
        let mut tcp = self.connect_server().await?;
        let socksreq = CmdReq {
            version: SOCKS5_VERSION,
            cmd: SOCKS5_CMD_TCP_CONNECT,
            rsv: SOCKS5_RESERVE,
            dst,
        };
        socksreq.encode(&mut tcp).await?;
        let rep = CmdReply::decode(&mut tcp).await?;
        if rep.rep != SOCKS5_REPLY_SUCCEEDED {
            return Err(SError::SocksError(format!("CONNECT failed: {}", rep.rep)));
        }
        tracing::trace!(
            event = "socks:connection_established",
            "socks tcp connection established"
        );
        Ok(tcp)
    }

    async fn handle_tcp(&self, mut tcp_session: TcpSession) -> Result<(), SError> {
        let mut tcp = self.connect_destination(tcp_session.dst).await?;
        crate::utils::copy::copy_bidirectional(
            &mut tcp,
            &mut tcp_session.stream,
            16 * 1024,
            16 * 1024,
            self.cfg.half_close_timeout,
        )
        .await?;
        Ok(())
    }

    async fn handle_udp(&self, mut udp_session: UdpSession) -> Result<(), SError> {
        tracing::info!(
            event = "socks:udp_connection_started",
            server_addr = %self.cfg.addr,
            "connect to socks server",
        );
        let mut tcp = self.connect_server().await?;

        let socksreq = CmdReq {
            version: SOCKS5_VERSION,
            cmd: SOCKS5_CMD_UDP_ASSOCIATE,
            rsv: SOCKS5_RESERVE,
            dst: udp_session.bind_addr.clone(),
        };
        socksreq.encode(&mut tcp).await?;
        let rep = CmdReply::decode(&mut tcp).await?;
        tracing::trace!(
            event = "socks:udp_association_established",
            "socks udp association established"
        );
        // The server chose this address: one that does not resolve fails the
        // association, not the process.
        let peer_addr = rep
            .bind_addr
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| SError::DomainResolveFailed(rep.bind_addr.to_string()))?;

        let udp_socket_factory = UdpSocketFactory {
            addr: peer_addr.into(),
            interface: self.cfg.socket_opt.bind_interface.clone(),
            fw_mark: self.cfg.socket_opt.fw_mark,
            protect_path: None,
            try_dual_stack: false,
            resolver: self.addr_resolver.clone(),
            addr_dns_strategy: None,
        };
        let socket = udp_socket_factory.create_socket().await?;
        socket.set_nonblocking(true)?;
        let std_socket: std::net::UdpSocket = socket.into();
        let socket = UdpSocket::from_std(std_socket)?;
        socket.connect(peer_addr).await?;
        let mut upstream = UdpSocksWrap(Arc::new(socket), OnceCell::new_with(Some(peer_addr)));

        let upstream_clone = upstream.clone();
        let fut1 = async move {
            loop {
                let (buf, dst) = upstream.recv_from().await?;

                let _ = udp_session.send.send_to(buf, dst).await?;
            }
            #[allow(unreachable_code)]
            (Ok(()) as Result<(), SError>)
        };
        let fut2 = async move {
            loop {
                let (buf, dst) = udp_session.recv.recv_from().await?;

                let _ = upstream_clone.send_to(buf, dst).await?;
            }
            #[allow(unreachable_code)]
            (Ok(()) as Result<(), SError>)
        };
        // control stream, in socks5 inbound, end of control stream
        // means end of udp association.
        let fut3 = async {
            if udp_session.stream.is_none() {
                return Ok(());
            }
            let mut buf = [0u8];
            udp_session
                .stream
                .unwrap()
                .read_exact(&mut buf)
                .await
                .map_err(|x| SError::UDPSessionClosed(x.to_string()))?;
            error!(
                event = "socks:unexpected_control_data",
                "unexpected data received from socks control stream"
            );
            Err(SError::UDPSessionClosed(
                "unexpected data received from socks control stream".into(),
            )) as Result<(), SError>
        };
        // We can use spawn, but it requirs communication to shutdown the other
        // Flatten spawn handle using try_join! doesn't work. Don't know why
        tokio::try_join!(fut1, fut2, fut3)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::msgs::socks5::AddrOrDomain;
    use bytes::Bytes;
    use tokio::{io::AsyncWriteExt, net::TcpListener, sync::mpsc};

    #[tokio::test]
    async fn socks_server_addr_dns_strategy_selects_the_socket_and_peer_family() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

        struct TestResolver;

        #[async_trait]
        impl crate::dns::DnsService for TestResolver {
            #[cfg(feature = "dns-server")]
            async fn exchange(&self, _query: &[u8]) -> Result<Vec<u8>, SError> {
                unreachable!("the test resolver supplies IP addresses directly")
            }

            async fn resolve(&self, domain: &str) -> Result<Vec<IpAddr>, SError> {
                assert_eq!(domain, "socks-server.test");
                Ok(vec![Ipv6Addr::LOCALHOST.into(), Ipv4Addr::LOCALHOST.into()])
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        let cfg = serde_saphyr::from_str(&format!(
            "tag: socks\naddr: socks-server.test:{}\naddr-dns-strategy: ipv4-only\n",
            server_addr.port()
        ))
        .unwrap();
        let mut client = SocksClient::new(cfg, Arc::new(ResolverManager::new()));
        client.addr_resolver = Arc::new(TestResolver);

        let serve = async {
            let (mut stream, _) = listener.accept().await?;
            AuthReq::decode(&mut stream).await?;
            stream
                .write_all(&[SOCKS5_VERSION, SOCKS5_AUTH_METHOD_NONE])
                .await?;
            Ok::<_, SError>(())
        };
        let (stream, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::try_join!(client.connect_server(), serve)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(stream.peer_addr().unwrap(), server_addr);
    }

    /// The SOCKS server names the relay of a UDP association, so the name may
    /// be anything: one that does not resolve must fail the association.
    #[tokio::test]
    async fn an_unresolvable_relay_address_fails_the_association() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut tcp, _) = server.accept().await.unwrap();
            AuthReq::decode(&mut tcp).await.unwrap();
            tcp.write_all(&[SOCKS5_VERSION, SOCKS5_AUTH_METHOD_NONE])
                .await
                .unwrap();
            CmdReq::decode(&mut tcp).await.unwrap();
            let reply = CmdReply {
                version: SOCKS5_VERSION,
                rep: SOCKS5_REPLY_SUCCEEDED,
                rsv: SOCKS5_RESERVE,
                // Not UTF-8.
                bind_addr: SocksAddr {
                    addr: AddrOrDomain::Domain(VarVec::from(vec![b'a', 0xff])),
                    port: 1,
                },
            };
            reply.encode(&mut tcp).await.unwrap();
            let mut rest = Vec::new();
            let _ = tcp.read_to_end(&mut rest).await;
        });

        let client = SocksClient::new(
            SocksClientCfg {
                half_close_timeout: crate::config::default_half_close_timeout(),
                #[cfg(feature = "dns-server")]
                dns: None,
                #[cfg(feature = "dns-server")]
                addr_resolver: None,
                addr_dns_strategy: Default::default(),
                tag: "socks".into(),
                addr: server_addr.into(),
                username: None,
                password: None,
                socket_opt: Default::default(),
            },
            Arc::new(ResolverManager::new()),
        );
        let (_to_proxy, from_app) = mpsc::channel::<(Bytes, SocksAddr)>(1);
        let (to_app, _from_proxy) = mpsc::channel::<(Bytes, SocksAddr)>(1);
        let unspecified: SocksAddr = "0.0.0.0:0".parse().unwrap();
        let session = UdpSession {
            recv: Box::new(from_app) as crate::AnyUdpRecv,
            send: Arc::new(to_app) as crate::AnyUdpSend,
            stream: None,
            bind_addr: unspecified.clone(),
            dst: unspecified,
            src_addr: None,
            user_context: Default::default(),
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.handle_udp(session),
        )
        .await
        .expect("the association ends");
        assert!(result.is_err());
    }
}
