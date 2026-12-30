#![cfg(feature = "shadowquic-quinn")]

//! Reconnects must keep attempting 0-RTT. Endpoints are rebuilt per
//! connection, so the TLS resumption store lives on [`ShadowQuicClient`];
//! this test pins that behavior by checking that a second connection from
//! the same client still attempts 0-RTT and carries data.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use shadowquic::{
    Manager,
    config::{
        AuthUser, CongestionControl, JlsUpstream, ShadowQuicClientCfg, ShadowQuicServerCfg,
        default_initial_mtu,
    },
    direct::outbound::DirectOut,
    dns::ResolverManager,
    msgs::socks5::SocksAddr,
    shadowquic::{inbound::ShadowQuicServer, outbound::ShadowQuicClient},
    squic::outbound::associate_udp,
};
use tokio::net::UdpSocket;
use tracing::field::{Field, Visit};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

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

/// Records the `event` field of every tracing event.
#[derive(Clone, Default)]
struct EventLog(Arc<Mutex<Vec<String>>>);

impl EventLog {
    fn count(&self, name: &str) -> usize {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.as_str() == name)
            .count()
    }
}

#[derive(Clone)]
struct EventCapture {
    log: EventLog,
}

impl<S: tracing::Subscriber> Layer<S> for EventCapture {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = EventField {
            log: self.log.clone(),
        };
        event.record(&mut visitor);
    }
}

#[derive(Clone)]
struct EventField {
    log: EventLog,
}

impl Visit for EventField {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "event" {
            self.log
                .0
                .lock()
                .unwrap()
                .push(format!("{:?}", value).trim_matches('"').to_string());
        }
    }
}

fn server_cfg(bind_addr: SocketAddr) -> ShadowQuicServerCfg {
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
        ..Default::default()
    }
}

fn client_cfg(addr: SocketAddr) -> ShadowQuicClientCfg {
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
        zero_rtt: true,
        over_stream: false,
        ..Default::default()
    }
}

#[tokio::test]
async fn reconnect_attempts_zero_rtt() {
    let log = EventLog::default();
    tracing_subscriber::registry()
        .with(EventCapture { log: log.clone() })
        .try_init()
        .expect("no other test in this binary may install a tracing subscriber");

    let echo_addr = spawn_udp_echo().await;
    let srv_addr = unused_udp_addr();
    let sq_server = ShadowQuicServer::new(server_cfg(srv_addr)).await.unwrap();
    let server_mgr = Manager::single(Box::new(sq_server), Arc::new(DirectOut::default()));
    tokio::spawn(server_mgr.run());
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client = ShadowQuicClient::new(client_cfg(srv_addr), Arc::new(ResolverManager::new()));

    // First connection: no ticket yet, so it must be 1-RTT. Its ticket lands
    // in the client's shared resumption store.
    let conn1 = client.get_conn().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        log.count("quic:zero_rtt_attempted"),
        0,
        "the first connection has no ticket yet and must be 1-RTT"
    );
    conn1.close(0u8.into(), b"ticket acquired");
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Second connection from the same client: its fresh per-connection
    // endpoint must still find the ticket and attempt 0-RTT.
    let attempted_before = log.count("quic:zero_rtt_attempted");
    let completed_before = log.count("quic:zero_rtt_handshake_completed");
    let conn2 = client.get_conn().await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        log.count("quic:zero_rtt_attempted") > attempted_before,
        "the second connection should resume the ticket and attempt 0-RTT"
    );
    assert!(
        log.count("quic:zero_rtt_handshake_completed") > completed_before,
        "the 0-RTT handshake should complete"
    );

    // The resumed connection must carry data.
    let bind_addr: SocksAddr = "0.0.0.0:0".parse::<SocketAddr>().unwrap().into();
    let dst_addr: SocksAddr = echo_addr.into();
    let (udp_send, mut udp_recv) = associate_udp(&conn2, bind_addr, false).await.unwrap();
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
}
