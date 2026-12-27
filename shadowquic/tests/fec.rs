#![cfg(feature = "shadowquic-quinn")]

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

use bytes::Bytes;
use shadowquic::{
    Inbound, Manager,
    config::{
        AuthUser, CongestionControl, FecCfg, FecDirectionCfg, JlsUpstream, ShadowQuicClientCfg,
        ShadowQuicServerCfg, default_initial_mtu,
    },
    direct::outbound::DirectOut,
    dns::ResolverManager,
    msgs::{
        socks5::SocksAddr,
        squic::{FEC_PARAMETER_VERSION, FECParameter, SQExtError},
    },
    shadowquic::{inbound::ShadowQuicServer, outbound::ShadowQuicClient},
    squic::outbound::{advertise_fec, associate_udp, get_peer_fec_stats, negotiate_fec},
};
use tokio::net::UdpSocket;

fn unused_udp_addr() -> SocketAddr {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

async fn spawn_udp_echo() -> SocketAddr {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    tokio::spawn(async move {
        let mut buf = vec![0u8; 4096];
        while let Ok((len, peer)) = sock.recv_from(&mut buf).await {
            let _ = sock.send_to(&buf[..len], peer).await;
        }
    });
    addr
}

struct LossyRelay {
    addr: SocketAddr,
    armed: Arc<AtomicBool>,
    dropped_c2s: Arc<AtomicUsize>,
    dropped_s2c: Arc<AtomicUsize>,
}

/// Relays UDP packets between a single client and `server_addr`.
/// Once `armed` is set, drops the first `drop_per_dir` packets of size >= `min_payload_len`
/// in each direction (client->server and server->client), letting small control/ACK packets
/// and remaining source + repair symbols pass.
async fn spawn_lossy_relay(
    server_addr: SocketAddr,
    min_payload_len: usize,
    drop_per_dir: usize,
) -> LossyRelay {
    let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
    let addr = sock.local_addr().unwrap();
    let armed = Arc::new(AtomicBool::new(false));
    let dropped_c2s = Arc::new(AtomicUsize::new(0));
    let dropped_s2c = Arc::new(AtomicUsize::new(0));

    let armed_bg = armed.clone();
    let dropped_c2s_bg = dropped_c2s.clone();
    let dropped_s2c_bg = dropped_s2c.clone();

    tokio::spawn(async move {
        let mut client_addr: Option<SocketAddr> = None;
        let mut buf = vec![0u8; 4096];
        while let Ok((len, src)) = sock.recv_from(&mut buf).await {
            if src == server_addr {
                if armed_bg.load(SeqCst)
                    && len >= min_payload_len
                    && dropped_s2c_bg.load(SeqCst) < drop_per_dir
                {
                    dropped_s2c_bg.fetch_add(1, SeqCst);
                    continue;
                }
                if let Some(c) = client_addr {
                    let _ = sock.send_to(&buf[..len], c).await;
                }
            } else {
                client_addr = Some(src);
                if armed_bg.load(SeqCst)
                    && len >= min_payload_len
                    && dropped_c2s_bg.load(SeqCst) < drop_per_dir
                {
                    dropped_c2s_bg.fetch_add(1, SeqCst);
                    continue;
                }
                let _ = sock.send_to(&buf[..len], server_addr).await;
            }
        }
    });

    LossyRelay {
        addr,
        armed,
        dropped_c2s,
        dropped_s2c,
    }
}

fn server_accept_any_dir() -> FecDirectionCfg {
    FecDirectionCfg {
        enable: true,
        initial: false,
        adaptive: false,
        n: None,
        k: None,
        redundancy: None,
        flush_timeout: None,
    }
}

fn disabled_dir() -> FecDirectionCfg {
    FecDirectionCfg {
        enable: false,
        initial: false,
        adaptive: false,
        n: None,
        k: None,
        redundancy: None,
        flush_timeout: None,
    }
}

fn server_cfg(bind_addr: SocketAddr, fec: Option<FecCfg>) -> ShadowQuicServerCfg {
    ShadowQuicServerCfg {
        tag: "inbound".into(),
        bind_addr,
        users: vec![AuthUser {
            username: "user1".into(),
            password: "pass1".into(),
        }],
        jls_upstream: JlsUpstream {
            addr: "localhost:443".into(),
            ..Default::default()
        },
        alpn: vec!["h3".into()],
        zero_rtt: true,
        gso: false,
        mtu_discovery: false,
        initial_mtu: default_initial_mtu(),
        congestion_control: CongestionControl::Bbr,
        fec,
        ..Default::default()
    }
}

fn client_cfg(addr: SocketAddr, fec: Option<FecCfg>) -> ShadowQuicClientCfg {
    ShadowQuicClientCfg {
        tag: "outbound".into(),
        username: "user1".into(),
        password: "pass1".into(),
        addr: addr.into(),
        server_name: "localhost".into(),
        alpn: vec!["h3".into()],
        initial_mtu: default_initial_mtu(),
        mtu_discovery: false,
        gso: false,
        congestion_control: CongestionControl::Bbr,
        zero_rtt: false,
        over_stream: false,
        fec,
        ..Default::default()
    }
}

#[tokio::test]
async fn fec_negotiation_accepts_rejects_and_forbids_mutation() {
    // The server accepts asymmetric dimensions and opts in to adaptive client TX only.
    let srv_addr = unused_udp_addr();
    let sq_server = ShadowQuicServer::new(server_cfg(
        srv_addr,
        Some(FecCfg {
            tx: Some(server_accept_any_dir()),
            rx: Some(FecDirectionCfg {
                adaptive: true,
                ..server_accept_any_dir()
            }),
        }),
    ))
    .await
    .unwrap();
    sq_server.init().await.unwrap();

    // Connect a raw client without auto-negotiation so we can drive `negotiate_fec` / `advertise_fec`.
    let sq_client =
        ShadowQuicClient::new(client_cfg(srv_addr, None), Arc::new(ResolverManager::new()));
    let conn = sq_client.get_conn().await.unwrap();

    // Invalid version or parameters must be rejected with Err(SQExtError::Other(_)) without locking out valid negotiation.
    let bad_version = advertise_fec(
        &conn,
        FECParameter {
            version: 2,
            tx_n: 10,
            tx_k: 8,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(bad_version, Err(SQExtError::Other(_))));

    let bad = advertise_fec(
        &conn,
        FECParameter {
            tx_n: 8,
            tx_k: 8,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(bad, Err(SQExtError::Other(_))));

    // An unaccepted adaptive flag falls back to fixed-rate FEC for that direction.
    let desired = FECParameter {
        version: FEC_PARAMETER_VERSION,
        tx_n: 10,
        tx_k: 8,
        tx_adaptive: 1,
        tx_flush_timeout: 15,
        rx_n: 6,
        rx_k: 4,
        rx_adaptive: 1,
        rx_flush_timeout: 20,
    };
    let res = negotiate_fec(&conn, desired).await.unwrap();
    assert_eq!(
        res,
        Ok(FECParameter {
            rx_adaptive: 0,
            ..desired
        })
    );

    // Once negotiated, changing parameters or turning FEC off on the same connection is forbidden.
    let change = advertise_fec(
        &conn,
        FECParameter {
            tx_n: 12,
            tx_k: 8,
            tx_flush_timeout: 15,
            rx_n: 6,
            rx_k: 4,
            rx_flush_timeout: 20,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(matches!(change, Err(SQExtError::Other(_))));

    let turn_off = advertise_fec(&conn, FECParameter::default()).await.unwrap();
    assert!(matches!(turn_off, Err(SQExtError::Other(_))));

    // 2. Server with FEC disabled responds with Ok(n=0) to reject FEC, and leaves FEC inactive.
    let disabled_srv_addr = unused_udp_addr();
    let disabled_server = ShadowQuicServer::new(server_cfg(disabled_srv_addr, None))
        .await
        .unwrap();
    disabled_server.init().await.unwrap();

    let client_vs_disabled = ShadowQuicClient::new(
        client_cfg(disabled_srv_addr, None),
        Arc::new(ResolverManager::new()),
    );
    let conn_disabled = client_vs_disabled.get_conn().await.unwrap();
    let rejected = negotiate_fec(&conn_disabled, desired).await.unwrap();
    assert_eq!(rejected, Ok(FECParameter::default()));
}

#[tokio::test]
async fn adaptive_fec_uses_fewer_repairs_on_a_clean_path() {
    for initial in [false, true] {
        let echo_addr = spawn_udp_echo().await;
        let direction = FecDirectionCfg {
            initial,
            adaptive: true,
            n: Some(8),
            k: Some(4),
            flush_timeout: Some(20.into()),
            ..server_accept_any_dir()
        };
        let sq_server = ShadowQuicServer::new(server_cfg(
            "127.0.0.1:0".parse().unwrap(),
            Some(FecCfg {
                tx: Some(direction),
                rx: Some(direction),
            }),
        ))
        .await
        .unwrap();
        let srv_addr = sq_server.endpoint.local_addr().unwrap();
        let server_mgr = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
        let server_task = tokio::spawn(server_mgr.run());
        let client = ShadowQuicClient::new(
            client_cfg(
                srv_addr,
                Some(FecCfg {
                    tx: Some(direction),
                    rx: Some(direction),
                }),
            ),
            Arc::new(ResolverManager::new()),
        );

        tokio::time::timeout(Duration::from_secs(6), async {
            let conn = client.get_conn().await.unwrap();
            let bind_addr = "0.0.0.0:0".parse::<SocketAddr>().unwrap().into();
            let dst_addr = SocksAddr::from(echo_addr);
            let (send, mut recv) = associate_udp(&conn, bind_addr, false).await.unwrap();
            let payload = Bytes::from_static(&[0; 700]);
            loop {
                for _ in 0..16 {
                    send.send((payload.clone(), dst_addr.clone()))
                        .await
                        .unwrap();
                    assert_eq!(recv.recv().await.unwrap().0, payload);
                    tokio::time::sleep(Duration::from_millis(4)).await;
                }
                // A fixed RS(8,4) block always sends as many repairs as sources, even
                // when shortened. Allow for the current unsealed/unsent block.
                let local = conn.stats().fec;
                if local.repairs_tx + 8 < local.sources_tx {
                    let peer = get_peer_fec_stats(&conn).await.unwrap().unwrap();
                    if peer.tx_repair_symbols + 8 < peer.tx_source_symbols {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!("adaptive FEC did not reduce both repair rates (initial={initial})")
        });
        server_task.abort();
    }
}

#[tokio::test]
async fn negotiated_fec_recovers_lost_udp_datagrams_in_both_directions() {
    let echo_addr = spawn_udp_echo().await;
    let srv_addr = unused_udp_addr();
    let relay = spawn_lossy_relay(srv_addr, 500, 1).await;

    // RS(4, 3): one of the four symbols is a repair symbol.
    let ratio_dir = FecDirectionCfg {
        n: Some(4),
        redundancy: Some(0.25),
        ..server_accept_any_dir()
    };
    let sq_server = ShadowQuicServer::new(server_cfg(
        srv_addr,
        Some(FecCfg {
            tx: Some(ratio_dir),
            rx: Some(server_accept_any_dir()),
        }),
    ))
    .await
    .unwrap();
    let server_mgr = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
    tokio::spawn(server_mgr.run());
    tokio::time::sleep(Duration::from_millis(50)).await;

    let sq_client = ShadowQuicClient::new(
        client_cfg(
            relay.addr,
            Some(FecCfg {
                tx: Some(FecDirectionCfg {
                    flush_timeout: Some(20.into()),
                    ..ratio_dir
                }),
                rx: Some(FecDirectionCfg {
                    enable: true,
                    initial: false,
                    adaptive: false,
                    n: Some(4),
                    k: Some(3),
                    redundancy: None,
                    flush_timeout: Some(20.into()),
                }),
            }),
        ),
        Arc::new(ResolverManager::new()),
    );

    let conn = sq_client.get_conn().await.unwrap();
    let bind_addr: SocksAddr = "0.0.0.0:0".parse::<SocketAddr>().unwrap().into();
    let dst_addr: SocksAddr = echo_addr.into();
    let (udp_send, mut udp_recv) = associate_udp(&conn, bind_addr, false).await.unwrap();

    // Warm up the UDP control stream mapping with a tiny packet (< 500 bytes) before arming loss.
    let warmup = Bytes::from_static(b"warmup");
    udp_send
        .send((warmup.clone(), dst_addr.clone()))
        .await
        .unwrap();
    let (echoed_warmup, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
        .await
        .expect("warmup timed out")
        .unwrap();
    assert_eq!(echoed_warmup, warmup);

    tokio::time::sleep(Duration::from_millis(50)).await;
    relay.armed.store(true, SeqCst);

    let expected: Vec<Bytes> = (0u8..3)
        .map(|i| {
            let mut v = vec![i; 700];
            v[0] = i;
            Bytes::from(v)
        })
        .collect();

    for payload in &expected {
        udp_send
            .send((payload.clone(), dst_addr.clone()))
            .await
            .unwrap();
    }

    let mut received = Vec::new();
    for _ in 0..3 {
        let (pkt, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
            .await
            .expect("FEC recovery timed out waiting for echoed UDP datagram")
            .unwrap();
        received.push(pkt);
    }

    received.sort();
    assert_eq!(received, expected);
    assert_eq!(relay.dropped_c2s.load(SeqCst), 1);
    assert_eq!(relay.dropped_s2c.load(SeqCst), 1);

    let fec_stats = conn.stats().fec;
    assert!(
        fec_stats.sources_tx >= 4,
        "expected protected TX sources, got {fec_stats:?}"
    );
    assert!(
        fec_stats.repairs_tx >= 2,
        "expected TX repair symbols, got {fec_stats:?}"
    );
    assert!(
        fec_stats.recovered >= 1,
        "expected client RX FEC recovery of dropped server->client packet, got {fec_stats:?}"
    );

    let server_stats = tokio::time::timeout(Duration::from_secs(3), get_peer_fec_stats(&conn))
        .await
        .expect("FEC stats request timed out")
        .unwrap()
        .unwrap();
    assert!(server_stats.rx_recovered_symbols >= 1, "{server_stats:?}");
    assert!(server_stats.rx_repair_symbols >= 1, "{server_stats:?}");
    assert!(server_stats.rx_source_symbols >= 1, "{server_stats:?}");
    assert!(server_stats.tx_source_symbols >= 1, "{server_stats:?}");
    assert!(server_stats.tx_repair_symbols >= 1, "{server_stats:?}");

    #[cfg(feature = "restful-api")]
    {
        use shadowquic::api::SQStatsTrait;

        // The raw connection used by this test bypasses the outbound's connection cache.
        *sq_client.quic_conn.lock().await = Some(conn.clone());
        sq_client.refresh_sq_stats().await;
        let sample = sq_client.get_sq_stats().await.expect("connection sample");
        let local = sample.fec_local.expect("local FEC counters");
        let remote = sample.fec_remote.expect("peer FEC counters");
        assert!(local.tx_source_symbols >= fec_stats.sources_tx);
        assert!(remote.rx_recovered_symbols >= server_stats.rx_recovered_symbols);
    }
}

#[tokio::test]
async fn initial_predetermined_fec_recovers_lost_udp_datagrams_with_asymmetric_params() {
    let echo_addr = spawn_udp_echo().await;
    let srv_addr = unused_udp_addr();
    let relay = spawn_lossy_relay(srv_addr, 500, 1).await;

    let c2s = FecDirectionCfg {
        enable: true,
        initial: true,
        adaptive: false,
        n: Some(4),
        k: Some(3),
        redundancy: None,
        flush_timeout: Some(20.into()),
    };
    let s2c = FecDirectionCfg {
        enable: true,
        initial: true,
        adaptive: false,
        n: Some(5),
        k: None,
        redundancy: Some(0.4),
        flush_timeout: Some(20.into()),
    };

    let sq_server = ShadowQuicServer::new(server_cfg(
        srv_addr,
        Some(FecCfg {
            tx: Some(s2c),
            rx: Some(c2s),
        }),
    ))
    .await
    .unwrap();
    let server_mgr = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
    tokio::spawn(server_mgr.run());
    tokio::time::sleep(Duration::from_millis(50)).await;

    let sq_client = ShadowQuicClient::new(
        client_cfg(
            relay.addr,
            Some(FecCfg {
                tx: Some(c2s),
                rx: Some(s2c),
            }),
        ),
        Arc::new(ResolverManager::new()),
    );

    let conn = sq_client.get_conn().await.unwrap();
    let bind_addr: SocksAddr = "0.0.0.0:0".parse::<SocketAddr>().unwrap().into();
    let dst_addr: SocksAddr = echo_addr.into();
    let (udp_send, mut udp_recv) = associate_udp(&conn, bind_addr, false).await.unwrap();

    let warmup = Bytes::from_static(b"initial-warmup");
    udp_send
        .send((warmup.clone(), dst_addr.clone()))
        .await
        .unwrap();
    let (echoed_warmup, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
        .await
        .expect("warmup timed out")
        .unwrap();
    assert_eq!(echoed_warmup, warmup);
    tokio::time::sleep(Duration::from_millis(50)).await;

    relay.armed.store(true, SeqCst);

    let expected: Vec<Bytes> = (0u8..3).map(|i| Bytes::from(vec![0x40 + i; 700])).collect();
    for payload in &expected {
        udp_send
            .send((payload.clone(), dst_addr.clone()))
            .await
            .unwrap();
    }

    let mut received = Vec::new();
    for _ in 0..3 {
        let (pkt, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
            .await
            .expect("initial FEC recovery timed out")
            .unwrap();
        received.push(pkt);
    }

    received.sort();
    assert_eq!(received, expected);
    assert_eq!(relay.dropped_c2s.load(SeqCst), 1);
    assert_eq!(relay.dropped_s2c.load(SeqCst), 1);

    let fec_stats = conn.stats().fec;
    assert!(
        fec_stats.recovered >= 1,
        "expected client RX recovery with initial FEC, got {fec_stats:?}"
    );
}

#[tokio::test]
async fn mixed_initial_and_negotiated_directions_recover_lost_datagrams() {
    // Client->Server uses predetermined `initial: true` RS(4, 3);
    // Server->Client uses application-level negotiated `initial: false` RS(5, 3).
    let echo_addr = spawn_udp_echo().await;
    let srv_addr = unused_udp_addr();
    let relay = spawn_lossy_relay(srv_addr, 500, 1).await;

    let c2s_initial = FecDirectionCfg {
        enable: true,
        initial: true,
        adaptive: false,
        n: Some(4),
        k: Some(3),
        redundancy: None,
        flush_timeout: Some(20.into()),
    };

    let sq_server = ShadowQuicServer::new(server_cfg(
        srv_addr,
        Some(FecCfg {
            tx: Some(server_accept_any_dir()), // negotiated server->client
            rx: Some(c2s_initial),             // predetermined initial client->server
        }),
    ))
    .await
    .unwrap();
    let server_mgr = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
    tokio::spawn(server_mgr.run());
    tokio::time::sleep(Duration::from_millis(50)).await;

    let sq_client = ShadowQuicClient::new(
        client_cfg(
            relay.addr,
            Some(FecCfg {
                tx: Some(c2s_initial), // predetermined initial client->server
                rx: Some(FecDirectionCfg {
                    enable: true,
                    initial: false, // negotiated server->client
                    adaptive: false,
                    n: Some(5),
                    k: Some(3),
                    redundancy: None,
                    flush_timeout: Some(20.into()),
                }),
            }),
        ),
        Arc::new(ResolverManager::new()),
    );

    let conn = sq_client.get_conn().await.unwrap();
    let bind_addr: SocksAddr = "0.0.0.0:0".parse::<SocketAddr>().unwrap().into();
    let dst_addr: SocksAddr = echo_addr.into();
    let (udp_send, mut udp_recv) = associate_udp(&conn, bind_addr, false).await.unwrap();

    let warmup = Bytes::from_static(b"mixed-warmup");
    udp_send
        .send((warmup.clone(), dst_addr.clone()))
        .await
        .unwrap();
    let (echoed_warmup, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
        .await
        .expect("warmup timed out")
        .unwrap();
    assert_eq!(echoed_warmup, warmup);
    tokio::time::sleep(Duration::from_millis(50)).await;

    relay.armed.store(true, SeqCst);

    let expected: Vec<Bytes> = (0u8..3).map(|i| Bytes::from(vec![0x50 + i; 700])).collect();
    for payload in &expected {
        udp_send
            .send((payload.clone(), dst_addr.clone()))
            .await
            .unwrap();
    }

    let mut received = Vec::new();
    for _ in 0..3 {
        let (pkt, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
            .await
            .expect("mixed initial/negotiated FEC recovery timed out")
            .unwrap();
        received.push(pkt);
    }

    received.sort();
    assert_eq!(received, expected);
    assert_eq!(relay.dropped_c2s.load(SeqCst), 1);
    assert_eq!(relay.dropped_s2c.load(SeqCst), 1);

    let fec_stats = conn.stats().fec;
    assert!(
        fec_stats.recovered >= 1,
        "expected client RX recovery on negotiated direction while TX used initial FEC, got {fec_stats:?}"
    );
}

#[tokio::test]
async fn fec_negotiation_supports_independent_direction_disable_and_0rtt_resumption() {
    let echo_addr = spawn_udp_echo().await;
    let srv_addr = unused_udp_addr();

    // Zero redundancy disables server TX without disabling server RX.
    let sq_server = ShadowQuicServer::new(server_cfg(
        srv_addr,
        Some(FecCfg {
            tx: Some(FecDirectionCfg {
                redundancy: Some(0.0),
                ..server_accept_any_dir()
            }),
            rx: Some(server_accept_any_dir()),
        }),
    ))
    .await
    .unwrap();
    let server_mgr = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
    tokio::spawn(server_mgr.run());
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 1. Client advertises both TX and RX; server accepts TX and independently rejects RX (`rx_n = 0`).
    let raw_client =
        ShadowQuicClient::new(client_cfg(srv_addr, None), Arc::new(ResolverManager::new()));
    let conn1 = raw_client.get_conn().await.unwrap();
    let ack = negotiate_fec(
        &conn1,
        FECParameter {
            version: FEC_PARAMETER_VERSION,
            tx_n: 4,
            tx_k: 3,
            tx_adaptive: 0,
            tx_flush_timeout: 15,
            rx_n: 4,
            rx_k: 3,
            rx_adaptive: 0,
            rx_flush_timeout: 15,
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        ack,
        FECParameter {
            version: FEC_PARAMETER_VERSION,
            tx_n: 4,
            tx_k: 3,
            tx_adaptive: 0,
            tx_flush_timeout: 15,
            rx_n: 0,
            rx_k: 0,
            rx_adaptive: 0,
            rx_flush_timeout: 0,
        }
    );

    // 2. Test 0-RTT client resumption with TX enabled (`initial: false`) and RX independently disabled (`enable: false`).
    let mut cfg_0rtt = client_cfg(
        srv_addr,
        Some(FecCfg {
            tx: Some(FecDirectionCfg {
                enable: true,
                initial: false,
                adaptive: false,
                n: Some(4),
                k: Some(3),
                redundancy: None,
                flush_timeout: Some(15.into()),
            }),
            rx: Some(disabled_dir()),
        }),
    );
    cfg_0rtt.zero_rtt = true;
    let client_0rtt = ShadowQuicClient::new(cfg_0rtt, Arc::new(ResolverManager::new()));

    let first_conn = client_0rtt.get_conn().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    first_conn.close(0u8.into(), b"ticket acquired");
    tokio::time::sleep(Duration::from_millis(20)).await;

    let resumed_conn = client_0rtt.get_conn().await.unwrap();
    let bind_addr: SocksAddr = "0.0.0.0:0".parse::<SocketAddr>().unwrap().into();
    let dst_addr: SocksAddr = echo_addr.into();
    let (udp_send, mut udp_recv) = associate_udp(&resumed_conn, bind_addr, false)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;

    for i in 0u8..3 {
        let payload = Bytes::from(vec![0x70 + i; 300]);
        udp_send
            .send((payload.clone(), dst_addr.clone()))
            .await
            .unwrap();
        let (echoed, _) = tokio::time::timeout(Duration::from_secs(3), udp_recv.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(echoed, payload);
    }
    tokio::time::sleep(Duration::from_millis(30)).await;

    let stats = resumed_conn.stats().fec;
    assert!(
        stats.sources_tx >= 3 && stats.repairs_tx >= 1,
        "expected TX FEC active after 0-RTT resumption, got {stats:?}"
    );
    assert_eq!(
        stats.sources_rx, 0,
        "expected server->client FEC disabled, got {stats:?}"
    );
}
