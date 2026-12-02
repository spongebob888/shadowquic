#![cfg(feature = "sunnyport-noq")]

use std::{
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use fast_socks5::client::{Config, Socks5Datagram, Socks5Stream};
use shadowquic::{
    Manager,
    config::{
        AuthUser, CongestionControl, SocksServerCfg, SunnyPortClientCfg, SunnyPortServerCfg,
        default_initial_mtu,
    },
    direct::outbound::DirectOut,
    dns::ResolverManager,
    socks::inbound::SocksServer,
    sunnyport::{inbound::SunnyPortServer, outbound::SunnyPortClient},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::Notify,
};

const SERVER_NAME: &str = "localhost";
const USERNAME: &str = "sunnyport-user";
const PASSWORD: &str = "sunnyport-pass";

struct CertFiles {
    _dir: TempDir,
    cert_path: PathBuf,
    key_path: PathBuf,
}

fn generate_test_certs() -> CertFiles {
    let dir = tempfile::tempdir().unwrap();
    let cert = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).unwrap();
    let cert_path = dir.path().join("server.cert.pem");
    let key_path = dir.path().join("server.key.pem");
    let certificate = STANDARD.encode(cert.cert.der());
    let key = STANDARD.encode(cert.signing_key.serialize_der());
    fs::write(
        &cert_path,
        format!("-----BEGIN CERTIFICATE-----\n{certificate}\n-----END CERTIFICATE-----\n"),
    )
    .unwrap();
    fs::write(
        &key_path,
        format!("-----BEGIN PRIVATE KEY-----\n{key}\n-----END PRIVATE KEY-----\n"),
    )
    .unwrap();
    CertFiles {
        _dir: dir,
        cert_path,
        key_path,
    }
}

fn reserve_local_tcp_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

struct ProxyHarness {
    _certs: CertFiles,
    socks_addr: SocketAddr,
    shutdown: Arc<Notify>,
    server_task: tokio::task::JoinHandle<()>,
    client_task: tokio::task::JoinHandle<()>,
}

impl ProxyHarness {
    async fn start(over_stream: bool) -> Self {
        let certs = generate_test_certs();
        let socks_addr = reserve_local_tcp_addr();

        let sp_server = SunnyPortServer::new(SunnyPortServerCfg {
            tag: "inbound".into(),
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            users: vec![AuthUser {
                username: USERNAME.into(),
                password: PASSWORD.into(),
            }],
            alpn: vec!["h3".into()],
            zero_rtt: true,
            initial_mtu: default_initial_mtu(),
            congestion_control: CongestionControl::Bbr,
            server_name: SERVER_NAME.into(),
            cert_path: certs.cert_path.clone(),
            key_path: certs.key_path.clone(),
            ..Default::default()
        })
        .await
        .unwrap();
        let server_addr = sp_server.endpoint.local_addr().unwrap();

        let socks_server = SocksServer::new(SocksServerCfg {
            tag: "inbound".into(),
            default_outbound: None,
            bind_addr: socks_addr,
            users: vec![],
        })
        .await
        .unwrap();
        let sp_client = SunnyPortClient::new(
            SunnyPortClientCfg {
                tag: "outbound".into(),
                username: USERNAME.into(),
                password: PASSWORD.into(),
                addr: server_addr.into(),
                server_name: SERVER_NAME.into(),
                alpn: vec!["h3".into()],
                initial_mtu: 1200,
                congestion_control: CongestionControl::Bbr,
                zero_rtt: true,
                over_stream,
                cert_path: Some(certs.cert_path.clone()),
                ..Default::default()
            },
            Arc::new(ResolverManager::new()),
        );

        let server = Manager::single(Box::new(sp_server), Arc::new(DirectOut::default()));
        let client = Manager::single(Box::new(socks_server), Arc::new(sp_client));

        let shutdown = Arc::new(Notify::new());
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            server.run_until(server_shutdown.notified()).await.unwrap();
        });
        let client_shutdown = shutdown.clone();
        let client_task = tokio::spawn(async move {
            client.run_until(client_shutdown.notified()).await.unwrap();
        });

        // Wait until the SOCKS5 listener is accepting connections.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if TcpStream::connect(socks_addr).await.is_ok() {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for SOCKS5 listener at {socks_addr}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        Self {
            _certs: certs,
            socks_addr,
            shutdown,
            server_task,
            client_task,
        }
    }

    async fn stop(self) {
        self.shutdown.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.client_task).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), self.server_task).await;
    }
}

async fn spawn_udp_echo(chunk_len: usize) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let mut buf = vec![0u8; chunk_len];
        while let Ok((len, peer)) = socket.recv_from(&mut buf).await {
            if socket.send_to(&buf[..len], peer).await.is_err() {
                break;
            }
        }
    });
    (addr, handle)
}

#[tokio::test]
async fn udp_over_datagram_echo_sunnyport() {
    const CHUNK_LEN: usize = 1000;
    const ROUNDS: usize = 3;
    const SESSIONS: usize = 5;

    let harness = ProxyHarness::start(false).await;
    let (target_addr, echo_task) = spawn_udp_echo(CHUNK_LEN).await;

    for _ in 0..SESSIONS {
        let backing_socket = TcpStream::connect(harness.socks_addr).await.unwrap();
        let socks = Socks5Datagram::bind(
            backing_socket,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
        )
        .await
        .unwrap();

        let mut sent: Vec<Vec<u8>> = (0..ROUNDS)
            .map(|_| (0..CHUNK_LEN).map(|_| rand::random()).collect())
            .collect();
        let mut received: Vec<Vec<u8>> = Vec::with_capacity(ROUNDS);

        let fut = async {
            let mut next_send = 0;
            while received.len() < ROUNDS {
                let mut local_buf = vec![0u8; CHUNK_LEN];
                tokio::select! {
                    res = async { socks.send_to(&sent[next_send], target_addr).await }, if next_send < ROUNDS => {
                        res.unwrap();
                        next_send += 1;
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    res = socks.recv_from(&mut local_buf) => {
                        let (len, _addr) = res.unwrap();
                        assert_eq!(len, CHUNK_LEN);
                        received.push(local_buf);
                    }
                }
            }
        };

        tokio::time::timeout(Duration::from_secs(30), fut)
            .await
            .unwrap();

        sent.sort();
        received.sort();
        assert_eq!(sent, received);
    }

    echo_task.abort();
    harness.stop().await;
}

#[tokio::test]
async fn udp_over_stream_echo_sunnyport() {
    const CHUNK_LEN: usize = 1000;
    const ROUNDS: usize = 50;

    let harness = ProxyHarness::start(true).await;
    let (target_addr, echo_task) = spawn_udp_echo(CHUNK_LEN).await;

    let backing_socket = TcpStream::connect(harness.socks_addr).await.unwrap();
    let socks = Socks5Datagram::bind(
        backing_socket,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
    )
    .await
    .unwrap();

    let send_buf: Vec<u8> = (0..(CHUNK_LEN * ROUNDS)).map(|_| rand::random()).collect();
    let mut recv_buf = vec![0u8; CHUNK_LEN * ROUNDS];

    let fut = async {
        for (sent, received) in send_buf
            .as_chunks::<CHUNK_LEN>()
            .0
            .iter()
            .zip(recv_buf.as_chunks_mut::<CHUNK_LEN>().0)
        {
            socks.send_to(sent, target_addr).await.unwrap();
            let (len, _addr) = socks.recv_from(received).await.unwrap();
            assert_eq!(len, CHUNK_LEN);
            assert_eq!(sent, received);
        }
    };

    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .unwrap();
    assert_eq!(send_buf, recv_buf);

    echo_task.abort();
    harness.stop().await;
}

#[tokio::test]
async fn tcp_echo_sunnyport() {
    const CHUNK_LEN: usize = 1024;
    const ROUNDS: usize = 100;

    let harness = ProxyHarness::start(false).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = listener.local_addr().unwrap();
    let echo_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (mut r, mut w) = stream.split();
        let _ = tokio::io::copy(&mut r, &mut w).await;
    });

    let mut config = Config::default();
    config.set_skip_auth(false);
    let mut stream = Socks5Stream::connect(
        harness.socks_addr,
        target_addr.ip().to_string(),
        target_addr.port(),
        config,
    )
    .await
    .unwrap();

    let send_buf: Vec<u8> = (0..(CHUNK_LEN * ROUNDS)).map(|_| rand::random()).collect();
    let mut recv_buf = vec![0u8; CHUNK_LEN * ROUNDS];
    let (mut reader, mut writer) = stream.get_socket_mut().split();

    let read_fut = async {
        for chunk in recv_buf.chunks_mut(CHUNK_LEN) {
            reader.read_exact(chunk).await.unwrap();
        }
    };
    let write_fut = async {
        for chunk in send_buf.chunks(CHUNK_LEN) {
            writer.write_all(chunk).await.unwrap();
        }
        writer.flush().await.unwrap();
    };

    tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(read_fut, write_fut);
    })
    .await
    .unwrap();
    assert_eq!(send_buf, recv_buf);

    echo_task.abort();
    harness.stop().await;
}
