#![cfg(feature = "sunnyquic-noq")]

use std::{
    io,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use noq::{
    PathError, PathId,
    udp::{Transmit, UdpSocketState},
};
use shadowquic::{
    config::{Interface, QuicPath, SunnyQuicClientCfg, SunnyQuicServerCfg},
    dns::ResolverManager,
    quic::{QuicClient, QuicConnection, QuicErrorRepr, QuicServer},
    sunnyquic::{EndClient, EndServer, outbound::SunnyQuicClient},
    utils::socket_opt::SocketFactory,
};
use tokio::time::{Instant, sleep, timeout};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn server(bind: &str, extra: &[&str]) -> Result<EndServer> {
    Ok(EndServer::new(&SunnyQuicServerCfg {
        bind_addr: bind.parse()?,
        extra_bind_addrs: extra
            .iter()
            .map(|a| a.parse())
            .collect::<std::result::Result<_, _>>()?,
        server_name: "localhost".into(),
        cert_path: "../assets/certs/localhost.crt".into(),
        key_path: "../assets/certs/localhost.key".into(),
        ..Default::default()
    })
    .await?)
}

async fn client(primary: SocketAddr, extra_paths: Vec<QuicPath>) -> Result<EndClient> {
    let mut cfg = SunnyQuicClientCfg {
        addr: primary.into(),
        server_name: "localhost".into(),
        cert_path: Some("../assets/certs/MyCA.pem".into()),
        extra_paths,
        ..Default::default()
    };
    cfg.socket_opt.bind_interface = Some(Interface::Address("127.0.0.1:0".parse()?));
    Ok(SunnyQuicClient::new(cfg, Arc::new(ResolverManager::new()))
        .init_endpoint()
        .await?)
}

async fn exercise(
    server: EndServer,
    primary: SocketAddr,
    secondary: SocketAddr,
    local: Option<&str>,
) -> Result<()> {
    let extra = QuicPath {
        bind_addr: local.map(str::parse).transpose()?.map(Interface::Address),
        addr: secondary.into(),
    };
    let client = client(primary, vec![extra]).await?;
    let (c, s) = tokio::try_join!(
        client.connect(primary, "localhost"),
        QuicServer::accept(&server)
    )?;
    assert_eq!(c.bound_addrs().len(), 2);
    let local = c.bound_addrs()[1];
    c.handshake_confirmed().await?;
    assert!(c.path(1u32.into()).is_none());
    let cid_exhausted = PathError::RemoteCidsExhausted.to_string();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match c.add_path(local, secondary).await {
            Err(QuicErrorRepr::QuicConnection(message))
                if message == cid_exhausted && Instant::now() < deadline =>
            {
                sleep(Duration::from_millis(50)).await;
            }
            result => break result,
        }
    }?;
    let second = c.path(1u32.into()).expect("extra path validated");
    let first = c.path(PathId::ZERO).unwrap();
    let server_primary = s.path(PathId::ZERO).unwrap().remote_address()?;
    let server_extra = s.path(second.id()).unwrap().remote_address()?;
    let primary_ip = server_primary.ip().to_canonical();
    let extra_ip = server_extra.ip().to_canonical();
    if primary_ip == extra_ip {
        assert_ne!(server_primary.port(), server_extra.port());
    } else {
        assert!(primary_ip.is_loopback() && extra_ip.is_loopback());
    }
    assert_eq!(first.remote_address()?.port(), primary.port());
    assert_eq!(second.remote_address()?.port(), secondary.port());

    // Keep the same application stream open while abandoning the initial path.
    let (mut tx, mut rx, _) = c.open_bi().await?;
    tx.write_all(b"first").await?;
    let (mut reply, mut request, _) = s.accept_bi().await?;
    let mut buf = [0; 5];
    request.read_exact(&mut buf).await?;
    assert_eq!(&buf, b"first");

    first.close()?;
    let before = second.stats().frame_tx.stream;
    let payload = vec![0xab; 128 * 1024];
    tx.write_all(&payload).await?;
    tx.finish()?;
    assert_eq!(request.read_to_end(payload.len()).await?, payload);
    reply.write_all(&payload).await?;
    reply.finish()?;
    assert_eq!(rx.read_to_end(payload.len()).await?, payload);
    assert!(second.stats().frame_tx.stream > before);
    assert!(second.stats().frame_rx.stream > 0);
    Ok(())
}

#[tokio::test]
async fn two_client_ports_to_one_server_port() -> Result<()> {
    let server = server("127.0.0.1:0", &[]).await?;
    let addr = server.bound_addrs()[0];
    timeout(
        Duration::from_secs(15),
        exercise(server, addr, addr, Some("0.0.0.0:0")),
    )
    .await?
}

#[tokio::test]
async fn separate_client_sockets_to_two_wildcard_listeners() -> Result<()> {
    let server = server("0.0.0.0:0", &["0.0.0.0:0"]).await?;
    // Start the handshake on the second listener. Send the extra path to the
    // first listener. Both must reply from the IP and port originally addressed.
    let alternate = Ipv4Addr::new(127, 0, 0, 2);
    let primary_ip = if can_reply_from(alternate)? {
        alternate
    } else {
        Ipv4Addr::LOCALHOST
    };
    let addr = SocketAddr::from((primary_ip, server.bound_addrs()[1].port()));
    let extra = SocketAddr::from((Ipv4Addr::LOCALHOST, server.bound_addrs()[0].port()));
    timeout(Duration::from_secs(15), exercise(server, addr, extra, None)).await?
}

fn can_reply_from(ip: Ipv4Addr) -> io::Result<bool> {
    // Winsock can bind 127.0.0.2 but reject it as an explicit source on a wildcard socket.
    let sender = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    let receiver = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
    receiver.set_read_timeout(Some(Duration::from_millis(200)))?;
    let state = UdpSocketState::new((&sender).into())?;
    let transmit = Transmit {
        destination: receiver.local_addr()?,
        contents: b"probe",
        src_ip: Some(ip.into()),
        ecn: None,
        segment_size: None,
    };
    if state.try_send((&sender).into(), &transmit).is_err() {
        return Ok(false);
    }
    Ok(receiver
        .recv_from(&mut [0; 5])
        .is_ok_and(|(_, source)| source.ip() == ip))
}

#[tokio::test]
async fn two_client_ports_to_two_server_ports() -> Result<()> {
    let server = server("127.0.0.1:0", &["127.0.0.1:0"]).await?;
    let addr = server.bound_addrs()[0];
    let extra = server.bound_addrs()[1];
    timeout(
        Duration::from_secs(15),
        exercise(server, addr, extra, Some("127.0.0.1:0")),
    )
    .await?
}

#[tokio::test]
async fn ipv4_primary_and_ipv6_extra_socket() -> Result<()> {
    if std::net::UdpSocket::bind("[::1]:0").is_err() {
        return Ok(());
    }
    let server = server("127.0.0.1:0", &["[::1]:0"]).await?;
    let primary = server.bound_addrs()[0];
    let extra = server.bound_addrs()[1];
    timeout(
        Duration::from_secs(15),
        exercise(server, primary, extra, Some("[::1]:0")),
    )
    .await?
}

#[test]
fn extra_paths_accept_remote_strings_and_explicit_socket_bindings() {
    let yaml = r#"
- "localhost:443"
- addr: "[::1]:443"
- bind-addr: "127.0.0.1:50001"
  addr: "localhost:8443"
- bind-addr: eth0
  addr: "192.0.2.1:443"
"#;
    let paths: Vec<QuicPath> = serde_saphyr::from_str(yaml).unwrap();
    let expected = [
        ("localhost:443", None),
        ("[::1]:443", None),
        (
            "localhost:8443",
            Some(Interface::Address("127.0.0.1:50001".parse().unwrap())),
        ),
        ("192.0.2.1:443", Some(Interface::Device("eth0".into()))),
    ];
    assert_eq!(paths.len(), expected.len());
    for (path, (addr, bind_addr)) in paths.iter().zip(expected) {
        assert_eq!(path.addr, addr.parse().unwrap());
        assert_eq!(path.bind_addr, bind_addr);
    }

    for invalid in [
        "localhost",
        "addr: 'localhost:abc'",
        "bind-addr: '127.0.0.1:0'",
        "addr: 'localhost:443'\nunknown: true",
    ] {
        assert!(serde_saphyr::from_str::<QuicPath>(invalid).is_err());
    }
}

struct CountingSocketFactory {
    calls: AtomicUsize,
    inner: Arc<dyn SocketFactory>,
}

impl CountingSocketFactory {
    fn wrap(inner: Arc<dyn SocketFactory>) -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            inner,
        })
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SocketFactory for CountingSocketFactory {
    async fn create_socket(&self) -> io::Result<socket2::Socket> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.create_socket().await
    }
}

fn outbound_client_with_counters(
    primary: SocketAddr,
    extra_paths: Vec<QuicPath>,
) -> Result<(SunnyQuicClient, Vec<Arc<CountingSocketFactory>>)> {
    let mut cfg = SunnyQuicClientCfg {
        addr: primary.into(),
        server_name: "localhost".into(),
        cert_path: Some("../assets/certs/MyCA.pem".into()),
        zero_rtt: false,
        extra_paths,
        ..Default::default()
    };
    cfg.socket_opt.bind_interface = Some(Interface::Address("127.0.0.1:0".parse()?));
    let mut client = SunnyQuicClient::new(cfg, Arc::new(ResolverManager::new()));
    let counters: Vec<_> = client
        .socket_factory
        .iter()
        .cloned()
        .map(CountingSocketFactory::wrap)
        .collect();
    client.socket_factory = counters
        .iter()
        .map(|factory| factory.clone() as Arc<dyn SocketFactory>)
        .collect();
    Ok((client, counters))
}

async fn accept_matching_bi(
    server_conn: &shadowquic::sunnyquic::Connection,
    expected_id: u64,
) -> Result<(noq::SendStream, noq::RecvStream)> {
    loop {
        let (reply, request, id) = QuicConnection::accept_bi(server_conn).await?;
        if id == expected_id {
            return Ok((reply, request));
        }
    }
}

#[tokio::test]
async fn outbound_rebinds_single_socket_for_subsequent_connections() -> Result<()> {
    let server = server("127.0.0.1:0", &[]).await?;
    let primary = server.bound_addrs()[0];
    let (client, counters) = outbound_client_with_counters(primary, vec![])?;

    timeout(Duration::from_secs(15), async {
        let (c1, s1) = tokio::try_join!(
            async { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(client.get_conn().await?) },
            async { Ok(QuicServer::accept(&server).await?) },
        )?;
        assert_eq!(counters[0].count(), 1);
        let addr1 = c1.bound_addrs()[0];
        assert_eq!(QuicConnection::remote_address(&s1).port(), addr1.port());

        QuicConnection::close(&***c1, 0, b"reconnect");
        QuicConnection::close(&s1, 0, b"reconnect");

        let (c2, s2) = tokio::try_join!(
            async { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(client.get_conn().await?) },
            async { Ok(QuicServer::accept(&server).await?) },
        )?;
        assert_eq!(counters[0].count(), 2);
        let addr2 = c2.bound_addrs()[0];
        assert_ne!(addr2.port(), addr1.port());
        assert_eq!(QuicConnection::remote_address(&s2).port(), addr2.port());

        let (mut tx, mut rx, stream_id) = QuicConnection::open_bi(&***c2).await?;
        tx.write_all(b"rebound").await?;
        tx.finish()?;
        let (mut reply, mut request) = accept_matching_bi(&s2, stream_id).await?;
        assert_eq!(request.read_to_end(16).await?, b"rebound");
        reply.write_all(b"ok").await?;
        reply.finish()?;
        assert_eq!(rx.read_to_end(16).await?, b"ok");
        Ok(())
    })
    .await?
}

#[tokio::test]
async fn outbound_rebinds_all_multipath_sockets_for_subsequent_connections() -> Result<()> {
    let server = server("127.0.0.1:0", &["127.0.0.1:0"]).await?;
    let primary = server.bound_addrs()[0];
    let secondary = server.bound_addrs()[1];
    let extra = QuicPath {
        bind_addr: Some(Interface::Address("127.0.0.1:0".parse()?)),
        addr: secondary.into(),
    };
    let (client, counters) = outbound_client_with_counters(primary, vec![extra])?;

    timeout(Duration::from_secs(15), async {
        let (c1, s1) = tokio::try_join!(
            async { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(client.get_conn().await?) },
            async { Ok(QuicServer::accept(&server).await?) },
        )?;
        assert_eq!(counters[0].count(), 1);
        assert_eq!(counters[1].count(), 1);
        let addrs1 = c1.bound_addrs().to_vec();
        assert_eq!(addrs1.len(), 2);
        let second1 = loop {
            if let Some(path) = c1.path(1u32.into()) {
                break path;
            }
            sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            s1.path(PathId::ZERO).unwrap().remote_address()?.port(),
            addrs1[0].port()
        );
        assert_eq!(
            s1.path(second1.id()).unwrap().remote_address()?.port(),
            addrs1[1].port()
        );

        QuicConnection::close(&***c1, 0, b"reconnect");
        QuicConnection::close(&s1, 0, b"reconnect");

        let (c2, s2) = tokio::try_join!(
            async { Ok::<_, Box<dyn std::error::Error + Send + Sync>>(client.get_conn().await?) },
            async { Ok(QuicServer::accept(&server).await?) },
        )?;
        assert_eq!(counters[0].count(), 2);
        assert_eq!(counters[1].count(), 2);
        let addrs2 = c2.bound_addrs().to_vec();
        assert_eq!(addrs2.len(), 2);
        assert_ne!(addrs2[0].port(), addrs1[0].port());
        assert_ne!(addrs2[1].port(), addrs1[1].port());

        let second2 = loop {
            if let Some(path) = c2.path(1u32.into()) {
                break path;
            }
            sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(
            s2.path(PathId::ZERO).unwrap().remote_address()?.port(),
            addrs2[0].port()
        );
        assert_eq!(
            s2.path(second2.id()).unwrap().remote_address()?.port(),
            addrs2[1].port()
        );

        let (mut tx, mut rx, stream_id) = QuicConnection::open_bi(&***c2).await?;
        tx.write_all(b"first").await?;
        let (mut reply, mut request) = accept_matching_bi(&s2, stream_id).await?;
        let mut buf = [0; 5];
        request.read_exact(&mut buf).await?;
        assert_eq!(&buf, b"first");

        c2.path(PathId::ZERO).unwrap().close()?;
        let payload = vec![0xcd; 64 * 1024];
        tx.write_all(&payload).await?;
        tx.finish()?;
        assert_eq!(request.read_to_end(payload.len()).await?, payload);
        reply.write_all(&payload).await?;
        reply.finish()?;
        assert_eq!(rx.read_to_end(payload.len()).await?, payload);
        assert!(second2.stats().frame_tx.stream > 0);
        assert!(second2.stats().frame_rx.stream > 0);
        Ok(())
    })
    .await?
}
