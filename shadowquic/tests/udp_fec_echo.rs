use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use fast_socks5::client::Socks5Datagram;
use shadowquic::{
    Manager,
    config::{
        AuthUser, CongestionControl, ExperimentalCfg, FecCfg, JlsUpstream, ReedSolomonCfg,
        ShadowQuicClientCfg, ShadowQuicServerCfg, SocksServerCfg,
    },
    direct::outbound::DirectOut,
    shadowquic::{inbound::ShadowQuicServer, outbound::ShadowQuicClient},
    socks::inbound::SocksServer,
};
use tokio::net::{TcpStream, UdpSocket};

fn free_tcp_addr() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn free_udp_addr() -> SocketAddr {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn spawn_udp_echo() -> SocketAddr {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        while let Ok((len, peer)) = sock.recv_from(&mut buf).await {
            let _ = sock.send_to(&buf[..len], peer).await;
        }
    });
    addr
}

struct LossyRelayStats {
    drop_enabled: AtomicBool,
    dropped_uplink: AtomicUsize,
    dropped_downlink: AtomicUsize,
}

/// Bidirectional UDP proxy between `ShadowQuicClient` and `ShadowQuicServer` that
/// deterministically drops every 5th datagram-carrying QUIC packet in both directions
/// once `drop_enabled` is armed.
async fn spawn_lossy_quic_relay(server_addr: SocketAddr) -> (SocketAddr, Arc<LossyRelayStats>) {
    let client_facing = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let relay_addr = client_facing.local_addr().unwrap();
    let server_facing = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    server_facing.connect(server_addr).await.unwrap();

    let stats = Arc::new(LossyRelayStats {
        drop_enabled: AtomicBool::new(false),
        dropped_uplink: AtomicUsize::new(0),
        dropped_downlink: AtomicUsize::new(0),
    });

    let last_client = Arc::new(tokio::sync::RwLock::new(None::<SocketAddr>));

    // Uplink: client -> server
    {
        let client_facing = client_facing.clone();
        let server_facing = server_facing.clone();
        let last_client = last_client.clone();
        let stats = stats.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut seq = 0usize;
            while let Ok((len, peer)) = client_facing.recv_from(&mut buf).await {
                *last_client.write().await = Some(peer);
                if stats.drop_enabled.load(Ordering::Relaxed) && len > 500 {
                    seq += 1;
                    if seq % 10 == 2 {
                        stats.dropped_uplink.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                let _ = server_facing.send(&buf[..len]).await;
            }
        });
    }

    // Downlink: server -> client
    {
        let client_facing = client_facing.clone();
        let server_facing = server_facing.clone();
        let last_client = last_client.clone();
        let stats = stats.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let mut seq = 0usize;
            while let Ok(len) = server_facing.recv(&mut buf).await {
                if stats.drop_enabled.load(Ordering::Relaxed) && len > 500 {
                    seq += 1;
                    if seq % 10 == 5 {
                        stats.dropped_downlink.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
                if let Some(client_addr) = *last_client.read().await {
                    let _ = client_facing.send_to(&buf[..len], client_addr).await;
                }
            }
        });
    }

    (relay_addr, stats)
}

#[tokio::test]
async fn udp_over_datagram_with_fec_recovers_from_bidirectional_packet_loss() {
    let echo_addr_a = spawn_udp_echo().await;
    let echo_addr_b = spawn_udp_echo().await;

    let socks_addr = free_tcp_addr();
    let server_addr = free_udp_addr();
    let (relay_addr, relay_stats) = spawn_lossy_quic_relay(server_addr).await;

    // RS(12, 8) tolerates up to 4 lost symbols out of 12 per block; 20% periodic loss drops at most 3.
    let fec_cfg = ExperimentalCfg {
        fec: Some(FecCfg::ReedSolomon(ReedSolomonCfg {
            n: 12,
            k: 8,
            flush_timeout: 10.into(),
        })),
    };

    let sq_server = ShadowQuicServer::new(ShadowQuicServerCfg {
        tag: "inbound".into(),
        bind_addr: server_addr,
        users: vec![AuthUser {
            username: "fec-user".into(),
            password: "fec-pass".into(),
        }],
        jls_upstream: JlsUpstream {
            addr: "localhost:443".into(),
            ..Default::default()
        },
        alpn: vec!["h3".into()],
        zero_rtt: true,
        initial_mtu: 1350,
        min_mtu: 1200,
        mtu_discovery: false,
        gso: false,
        congestion_control: CongestionControl::Bbr,
        experimental: Some(fec_cfg.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let server_fec = sq_server.fec_counter().cloned().unwrap();
    let server = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
    tokio::spawn(server.run());

    let socks_server = SocksServer::new(SocksServerCfg {
        tag: "inbound".into(),
        default_outbound: None,
        bind_addr: socks_addr,
        users: vec![],
    })
    .await
    .unwrap();
    let sq_client = ShadowQuicClient::new(
        ShadowQuicClientCfg {
            tag: "outbound".into(),
            username: "fec-user".into(),
            password: "fec-pass".into(),
            addr: relay_addr.to_string(),
            server_name: "localhost".into(),
            alpn: vec!["h3".into()],
            initial_mtu: 1350,
            min_mtu: 1200,
            mtu_discovery: false,
            gso: false,
            congestion_control: CongestionControl::Bbr,
            zero_rtt: true,
            over_stream: false,
            experimental: Some(fec_cfg),
            ..Default::default()
        },
        Arc::new(shadowquic::dns::ResolverManager::new()),
    );
    let client_fec = sq_client.fec_counter().cloned().unwrap();
    let client = Manager::single(Box::new(socks_server), Arc::new(sq_client));
    tokio::spawn(client.run());

    tokio::time::sleep(Duration::from_millis(100)).await;

    let backing_tcp = TcpStream::connect(socks_addr).await.unwrap();
    let socks_udp = Socks5Datagram::bind(
        backing_tcp,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
    )
    .await
    .unwrap();

    // Warm up the QUIC handshake & association with 1 packet before enabling 20% packet loss.
    let warmup = b"warmup-handshake-packet".to_vec();
    socks_udp.send_to(&warmup, echo_addr_a).await.unwrap();
    let mut recv_buf = vec![0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(5), socks_udp.recv_from(&mut recv_buf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&recv_buf[..n], &warmup[..]);
    // Wait for warmup flush-timeout parity to clear block 0.
    tokio::time::sleep(Duration::from_millis(30)).await;

    // Enable 20% packet loss on both uplink and downlink!
    relay_stats.drop_enabled.store(true, Ordering::Relaxed);

    // Send 19 variable-length packets to target A (2 full blocks of 8 + 1 partial tail block of 3)
    // interleaved with 11 variable-length packets to target B (1 full block of 8 + 1 partial tail block of 3).
    let mut expected_a: Vec<Vec<u8>> = Vec::new();
    let mut expected_b: Vec<Vec<u8>> = Vec::new();

    for i in 0..19usize {
        let len = 700 + (i * 19) % 350;
        let mut payload = vec![0u8; len];
        payload[0] = 0xA0;
        payload[1] = i as u8;
        for (j, byte) in payload.iter_mut().enumerate().skip(2) {
            *byte = ((i * 53 + j * 19) & 0xFF) as u8;
        }
        expected_a.push(payload);
    }
    for i in 0..11usize {
        let len = 720 + (i * 29) % 320;
        let mut payload = vec![0u8; len];
        payload[0] = 0xB0;
        payload[1] = i as u8;
        for (j, byte) in payload.iter_mut().enumerate().skip(2) {
            *byte = ((i * 71 + j * 29) & 0xFF) as u8;
        }
        expected_b.push(payload);
    }

    let total_packets = expected_a.len() + expected_b.len();
    let mut got_a: Vec<Vec<u8>> = Vec::new();
    let mut got_b: Vec<Vec<u8>> = Vec::new();

    let send_a = expected_a.clone();
    let send_b = expected_b.clone();

    tokio::time::timeout(Duration::from_secs(15), async {
        let mut idx_a = 0;
        let mut idx_b = 0;
        let mut sending_done = false;
        loop {
            let mut buf = vec![0u8; 2048];
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(1)), if !sending_done => {
                    if idx_a < send_a.len() {
                        socks_udp.send_to(&send_a[idx_a], echo_addr_a).await.unwrap();
                        idx_a += 1;
                    }
                    if idx_b < send_b.len() {
                        socks_udp.send_to(&send_b[idx_b], echo_addr_b).await.unwrap();
                        idx_b += 1;
                    }
                    if idx_a == send_a.len() && idx_b == send_b.len() {
                        sending_done = true;
                    }
                }
                res = socks_udp.recv_from(&mut buf) => {
                    let (len, from_addr) = res.unwrap();
                    buf.truncate(len);
                    let from_sock = match from_addr {
                        fast_socks5::util::target_addr::TargetAddr::Ip(sa) => sa,
                        _ => panic!("expected IP target addr"),
                    };
                    if from_sock == echo_addr_a {
                        got_a.push(buf);
                    } else if from_sock == echo_addr_b {
                        got_b.push(buf);
                    } else {
                        panic!("unexpected source addr {from_sock}");
                    }
                    if got_a.len() + got_b.len() == total_packets {
                        break;
                    }
                }
            }
        }
    })
    .await
    .expect("timed out waiting for FEC-recovered UDP echo packets");

    // Verify packets really were dropped on the QUIC link in both directions, and FEC recovered all of them!
    assert!(
        relay_stats.dropped_uplink.load(Ordering::Relaxed) > 0,
        "expected uplink packet drops"
    );
    assert!(
        relay_stats.dropped_downlink.load(Ordering::Relaxed) > 0,
        "expected downlink packet drops"
    );

    expected_a.sort();
    got_a.sort();
    assert_eq!(got_a, expected_a);

    expected_b.sort();
    got_b.sort();
    assert_eq!(got_b, expected_b);

    let expected_total = (1 + total_packets) as u64; // warmup + A + B
    let client_stats = client_fec.snapshot();
    let server_stats = server_fec.snapshot();
    assert_eq!(client_stats.source_sent, expected_total);
    assert!(client_stats.parity_sent > 0);
    assert_eq!(
        client_stats.source_received + client_stats.source_recovered,
        expected_total
    );
    assert!(client_stats.source_recovered > 0);

    assert_eq!(server_stats.source_sent, expected_total);
    assert!(server_stats.parity_sent > 0);
    assert_eq!(
        server_stats.source_received + server_stats.source_recovered,
        expected_total
    );
    assert!(server_stats.source_recovered > 0);
}
