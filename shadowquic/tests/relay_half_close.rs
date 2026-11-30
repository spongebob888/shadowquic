//! The relay gives a session up once one direction has finished and the surviving
//! one has then stayed silent for `half_close_timeout`.
//!
//! The local side is deliberately left open and silent after the upstream
//! half-closes, so the only thing that can end the session is the watchdog: a
//! client that goes away would end it through the ordinary path instead.
//!
//! The bound has to be applied to both halves of the relay. quinn returns a
//! bi-stream's credit to the peer only once the application has dropped *both* of
//! the stream's halves, and a peer's RESET_STREAM or STOP_SENDING does not free
//! it, so a bound on the local half alone ends the session while the credit stays
//! consumed. `the_relay_bound_returns_the_stream_credit` covers that; the two
//! tests above it isolate the local watchdog.

// The inbound is a MixedServer, which serves SOCKS and HTTP CONNECT on one port.
// The credit test needs the HTTP side of it (see `one_session`), so the file
// needs the `mixed` feature; without it the module is not built at all.
#![cfg(all(feature = "mixed", feature = "shadowquic-quinn"))]

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use shadowquic::config::{
    AuthUser, CongestionControl, DirectOutCfg, JlsUpstream, MixedServerCfg, ShadowQuicClientCfg,
    ShadowQuicServerCfg, default_initial_mtu,
};
use shadowquic::{
    Manager,
    direct::outbound::DirectOut,
    mixed::inbound::MixedServer,
    shadowquic::{inbound::ShadowQuicServer, outbound::ShadowQuicClient},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tracing::field::{Field, Visit};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

const REQUEST: &[u8] = b"GET / HTTP/1.0\r\n\r\n";
const ANSWER: &[u8] = b"ok";

/// A started proxy pair. The upstream listener is handed back unaccepted, so each
/// test can put its own peer behind it.
struct Proxy {
    proxy_addr: SocketAddr,
    upstream_listener: TcpListener,
    /// Kept alive so the port the server forwards the client's Initial to stays
    /// bound; a black hole is all the handshake needs.
    _jls_upstream: UdpSocket,
}

impl Proxy {
    fn upstream_addr(&self) -> SocketAddr {
        self.upstream_listener.local_addr().unwrap()
    }
}

/// Counts the QUIC connections a server accepted, by counting the
/// per-connection `inbound` spans its accept loop opens.
///
/// Serving more sessions than the peer's stream limit shows the credit came
/// back; a run that quietly dialled a fresh connection would show the same, so
/// the credit test needs the connection count too. The span target ties the count
/// to `src/shadowquic/inbound.rs` and the `tag` filter to one server, so the
/// tests running beside this one do not add to it.
struct AcceptedConnections {
    tag: &'static str,
    count: Arc<AtomicUsize>,
}

impl AcceptedConnections {
    /// Installs the subscriber that feeds the counter. No other test in this
    /// binary installs one, so a failure here means the count would stay zero and
    /// the assertion at the end of the test would report the wrong thing.
    fn install(tag: &'static str) -> Arc<AtomicUsize> {
        let count = Arc::new(AtomicUsize::new(0));
        tracing_subscriber::registry()
            .with(Self {
                tag,
                count: count.clone(),
            })
            .try_init()
            .expect("no other test in this binary may install a tracing subscriber");
        count
    }
}

impl<S: tracing::Subscriber> Layer<S> for AcceptedConnections {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let metadata = attrs.metadata();
        // The name matters as much as the target: only the accept loop's
        // per-connection span counts.
        if metadata.target() != "shadowquic::shadowquic::inbound" || metadata.name() != "inbound" {
            return;
        }
        let mut visitor = TagMatch {
            tag: self.tag,
            matched: false,
        };
        attrs.record(&mut visitor);
        if visitor.matched {
            self.count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Matches the span's `tag` field, recorded with `%` and therefore arriving as a
/// debug value that formats without quotes.
struct TagMatch {
    tag: &'static str,
    matched: bool,
}

impl Visit for TagMatch {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "tag" && format!("{value:?}") == self.tag {
            self.matched = true;
        }
    }
}

/// The knobs a test needs on a proxy pair; the rest of the config is fixed.
struct ProxyConfig {
    /// Relay bound on the client, in milliseconds; 0 disables the watchdog there.
    client_grace: u64,
    /// Relay bound on the server, in milliseconds; 0 disables the watchdog there.
    server_grace: u64,
    /// Tag of the ShadowQUIC server, which is also its key in the manager.
    server_tag: &'static str,
    /// Bi-streams the server advertises. A small number makes the credit
    /// regression cheap: a leaked credit stalls dispatch after this many sessions.
    server_streams: u32,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            client_grace: 0,
            server_grace: 0,
            server_tag: "inbound",
            server_streams: shadowquic::config::default_inbound_max_streams(),
        }
    }
}

/// Starts a shadowquic server and a client in front of `upstream_listener`.
///
/// The inbound is a `MixedServer`, which serves SOCKS and HTTP CONNECT on one
/// port, so a test can use whichever handshake suits it.
async fn proxy_pair(cfg: ProxyConfig) -> Proxy {
    let ProxyConfig {
        client_grace,
        server_grace,
        server_tag,
        server_streams,
    } = cfg;
    let upstream_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

    let jls_upstream = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server_addr = unused_udp_addr();

    let sq_server = ShadowQuicServer::new(ShadowQuicServerCfg {
        tag: server_tag.into(),
        bind_addr: server_addr,
        users: vec![AuthUser {
            username: "user".into(),
            password: "password".into(),
        }],
        jls_upstream: JlsUpstream {
            addr: jls_upstream.local_addr().unwrap().to_string(),
            ..Default::default()
        },
        alpn: vec!["h3".into()],
        zero_rtt: false,
        initial_mtu: default_initial_mtu(),
        congestion_control: CongestionControl::Bbr,
        max_concurrent_bidi_streams: server_streams,
        ..Default::default()
    })
    .await
    .unwrap();
    let mut manager = Manager::single(
        Box::new(sq_server),
        Arc::new(DirectOut::new(
            DirectOutCfg {
                half_close_timeout: server_grace,
                ..Default::default()
            },
            Arc::new(shadowquic::dns::ResolverManager::new()),
        )),
    );
    // `Manager::single` keys its inbound "inbound" and the accept loop asserts the
    // request's tag matches that key, so a caller that renamed the server re-keys
    // the map with it.
    if let Some(inbound) = manager.inbounds.remove("inbound") {
        manager.inbounds.insert(server_tag.to_string(), inbound);
    }
    tokio::spawn(manager.run());

    let proxy_addr = unused_tcp_addr();
    let inbound = MixedServer::new(MixedServerCfg {
        tag: "inbound".into(),
        default_outbound: None,
        bind_addr: proxy_addr,
        users: vec![],
    })
    .await
    .unwrap();
    let sq_client = ShadowQuicClient::new(
        ShadowQuicClientCfg {
            addr: server_addr.to_string(),
            username: "user".into(),
            password: "password".into(),
            server_name: "localhost".into(),
            alpn: vec!["h3".into()],
            zero_rtt: false,
            initial_mtu: 1200,
            congestion_control: CongestionControl::Bbr,
            keep_alive_interval: 0.into(),
            half_close_timeout: client_grace,
            ..Default::default()
        },
        Arc::new(shadowquic::dns::ResolverManager::new()),
    );
    tokio::spawn(Manager::single(Box::new(inbound), Arc::new(sq_client)).run());

    Proxy {
        proxy_addr,
        upstream_listener,
        _jls_upstream: jls_upstream,
    }
}

/// Reads one request, closes its write half, then keeps the read half open and
/// stays silent. Reaching EOF here means the relay was given up.
///
/// The caller owns the deadline: it awaits this task, so EOF arriving as data
/// instead, or never arriving, has to fail the run rather than park the peer.
async fn half_closing_peer(listener: TcpListener) {
    const STARTUP: Duration = Duration::from_secs(10);
    let (mut stream, _) = tokio::time::timeout(STARTUP, listener.accept())
        .await
        .expect("the proxy must connect to the peer within 10s")
        .unwrap();
    let mut buf = [0u8; 128];
    tokio::time::timeout(STARTUP, stream.read(&mut buf))
        .await
        .expect("the peer must receive the request within 10s")
        .unwrap();
    stream.shutdown().await.unwrap();
    let read = stream
        .read(&mut buf)
        .await
        .expect("the read after the half-close must not fail");
    assert_eq!(
        read, 0,
        "the relay may close the peer's direction, but must not send after it"
    );
}

/// Reads one request per connection, answers it, and then neither closes nor
/// speaks again: the peer that makes a relay wait forever.
///
/// `accepted` counts the connections taken, which is how many sessions the server
/// actually dispatched — the number a stalled connection stops growing.
async fn hanging_peer(listener: TcpListener, accepted: Arc<AtomicUsize>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        accepted.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let mut buf = [0u8; 128];
            let _ = stream.read(&mut buf).await.unwrap();
            let _ = stream.write_all(ANSWER).await;
            std::future::pending::<()>().await;
        });
    }
}

/// Speaks the SOCKS5 no-auth handshake and a CONNECT to `dst`, under one deadline:
/// the inbound writes its reply field by field, so a stall there has to fail the
/// test rather than hang it.
async fn socks_connect(proxy_addr: SocketAddr, dst: SocketAddr) -> TcpStream {
    tokio::time::timeout(
        Duration::from_secs(10),
        socks_connect_inner(proxy_addr, dst),
    )
    .await
    .expect("the SOCKS handshake must finish within 10s")
}

async fn socks_connect_inner(proxy_addr: SocketAddr, dst: SocketAddr) -> TcpStream {
    let mut stream = connect_retrying(proxy_addr).await;

    stream.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(
        reply,
        [0x05, 0x00],
        "the proxy must select the no-auth method"
    );

    let std::net::IpAddr::V4(ip) = dst.ip() else {
        panic!("this test only uses IPv4 destinations");
    };
    let mut connect = vec![0x05, 0x01, 0x00, 0x01];
    connect.extend_from_slice(&ip.octets());
    connect.extend_from_slice(&dst.port().to_be_bytes());
    stream.write_all(&connect).await.unwrap();

    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(
        reply[..2],
        [0x05, 0x00],
        "the proxy must accept the connect"
    );
    stream
}

/// Speaks an HTTP CONNECT through the proxy to `dst`.
async fn http_connect(proxy_addr: SocketAddr, dst: SocketAddr) -> TcpStream {
    let mut stream = connect_retrying(proxy_addr).await;

    let request = format!("CONNECT {dst} HTTP/1.1\r\nHost: {dst}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 200"),
        "the proxy must accept the connect: {}",
        String::from_utf8_lossy(&head)
    );
    stream
}

/// The inbound listener is bound by a spawned task, so retry briefly instead of
/// guessing how long it takes to come up.
async fn connect_retrying(addr: SocketAddr) -> TcpStream {
    for _ in 0..200 {
        if let Ok(stream) = TcpStream::connect(addr).await {
            return stream;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the inbound listener at {addr} never came up");
}

fn unused_udp_addr() -> SocketAddr {
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

fn unused_tcp_addr() -> SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

#[tokio::test]
async fn the_relay_gives_up_a_half_closed_session_that_stays_silent() {
    // The bound is in milliseconds: 1 ms reclaims as soon as the half-close is
    // seen. The server-side bound is off here, so this test isolates the
    // client-side watchdog; the server's relay ends anyway once the client's
    // halves are reset.
    const GRACE_MS: u64 = 1;
    let proxy = proxy_pair(ProxyConfig {
        client_grace: GRACE_MS,
        ..Default::default()
    })
    .await;
    let upstream_addr = proxy.upstream_addr();
    let peer = tokio::spawn(half_closing_peer(proxy.upstream_listener));

    let mut local = socks_connect(proxy.proxy_addr, upstream_addr).await;
    local.write_all(REQUEST).await.unwrap();

    // The upstream's half-close is relayed, so the response direction ends while
    // the request direction stays open and silent.
    let mut buf = [0u8; 16];
    let eof = tokio::time::timeout(Duration::from_secs(10), local.read(&mut buf))
        .await
        .expect("the upstream's half-close must reach the local side within 10s")
        .unwrap();
    assert_eq!(
        eof, 0,
        "the upstream's half-close must be relayed to the local side"
    );

    // The peer task ends only once it has seen EOF, so waiting for it is the
    // assertion; a panic in it — data instead of EOF, or a failed read — fails
    // this run through the join.
    tokio::time::timeout(Duration::from_secs(5), peer)
        .await
        .expect("the relay did not give the session up within 5s of the half-close")
        .expect("the peer must observe a half-close, not a failure");
}

#[tokio::test]
async fn a_disabled_timeout_leaves_a_half_closed_session_alone() {
    // Nothing may end the session here: the watchdog is off on both ends, so a
    // closure inside this window comes from somewhere else.
    const WATCH_FOR: Duration = Duration::from_secs(3);
    let proxy = proxy_pair(ProxyConfig::default()).await;
    let upstream_addr = proxy.upstream_addr();
    let mut peer = tokio::spawn(half_closing_peer(proxy.upstream_listener));

    let mut local = socks_connect(proxy.proxy_addr, upstream_addr).await;
    local.write_all(REQUEST).await.unwrap();

    let mut buf = [0u8; 16];
    let eof = tokio::time::timeout(Duration::from_secs(10), local.read(&mut buf))
        .await
        .expect("the upstream's half-close must reach the local side within 10s")
        .unwrap();
    assert_eq!(eof, 0);

    // The peer is still waiting for data that must never come.
    let ended = tokio::time::timeout(WATCH_FOR, &mut peer).await;
    assert!(
        ended.is_err(),
        "with half_close_timeout = 0 nothing may end the session, but something did"
    );
    peer.abort();
}

/// The bound must return the session's stream credit, not merely end the local
/// half of the session.
///
/// The end holding the other half is the server's relay, which is the one waiting
/// on the real peer: a peer that answers and then never closes keeps it alive, so
/// a bound on the client alone ends the client's session while the credit stays
/// consumed. The server advertises `max_concurrent_bidi_streams` = `STREAMS`,
/// small on purpose, so a connection that leaks one credit per session stops
/// dispatching after `STREAMS` of them — the regression costs `SESSIONS`
/// sequential sessions instead of the default limit's thousand.
///
/// Sessions here are sequential, and each is answered and closed before the next
/// one starts, so nothing is concurrent and no session may be left unserved.
/// The bound is 1 ms, so a session's relay is reclaimed almost as soon as the
/// client drops it and the peak number of half-closed relays stays in single
/// digits.
#[tokio::test]
async fn the_relay_bound_returns_the_stream_credit() {
    /// Bi-streams the server advertises. A leaked credit stalls dispatch after
    /// this many sessions.
    const STREAMS: u32 = 32;
    /// Four times the limit, so a leak of one credit per session fails the run
    /// well before the end.
    const SESSIONS: usize = 4 * STREAMS as usize;
    const SESSION_BUDGET: Duration = Duration::from_secs(5);
    // Milliseconds, both ends: the relay is reclaimed as soon as the client drops
    // its socket, so only a session or two is half-closed at any instant.
    const GRACE_MS: u64 = 1;

    let accepted = Arc::new(AtomicUsize::new(0));
    // Only this test's server carries this tag, so the counter sees its
    // connections and not those of the tests running beside it.
    let connections = AcceptedConnections::install("credit");
    let proxy = proxy_pair(ProxyConfig {
        client_grace: GRACE_MS,
        server_grace: GRACE_MS,
        server_tag: "credit",
        server_streams: STREAMS,
    })
    .await;
    let upstream_addr = proxy.upstream_addr();
    tokio::spawn(hanging_peer(proxy.upstream_listener, accepted.clone()));

    for i in 0..SESSIONS {
        if let Err(e) = one_session(proxy.proxy_addr, upstream_addr, SESSION_BUDGET).await {
            panic!(
                "session {i} of {SESSIONS} was not served: {e}. The peer had taken {} \
                 connections; a relay that never returns its stream credit stops dispatching \
                 once it has leaked the server's {STREAMS}-stream limit.",
                accepted.load(Ordering::SeqCst)
            );
        }
    }

    // Serving more sessions than the peer's stream limit proves the credit came
    // back; it proves the *bound* returned it only if the client never gave up on
    // the connection and dialled a fresh one, which would start with a full
    // limit. One accepted connection is that check.
    assert_eq!(
        connections.load(Ordering::SeqCst),
        1,
        "the {SESSIONS} sessions must all ride the connection that was dialled first"
    );
}

/// One proxied request, start to finish, under a single deadline.
///
/// The budget covers the whole session, not just the answer: the CONNECT
/// handshake is written by the inbound's own accept loop and the answer only
/// comes back once the request has been dispatched, so they are separate places
/// to wait, and a stall in either one has to report which session went unserved
/// rather than hang the test.
///
/// HTTP CONNECT rather than SOCKS because the SOCKS inbound writes its CONNECT
/// reply field by field, which Nagle plus the peer's delayed ACK turns into roughly
/// 40ms per session — a notable fraction of this test's runtime at `SESSIONS`
/// sessions.
async fn one_session(
    proxy_addr: SocketAddr,
    dst: SocketAddr,
    budget: Duration,
) -> Result<(), String> {
    tokio::time::timeout(budget, one_session_inner(proxy_addr, dst))
        .await
        .map_err(|_| format!("not served within {budget:?}"))?
}

async fn one_session_inner(proxy_addr: SocketAddr, dst: SocketAddr) -> Result<(), String> {
    let mut stream = http_connect(proxy_addr, dst).await;
    stream
        .write_all(REQUEST)
        .await
        .map_err(|e| format!("request write failed: {e}"))?;

    let mut answer = [0u8; ANSWER.len()];
    stream
        .read_exact(&mut answer)
        .await
        .map_err(|e| format!("answer read failed: {e}"))?;
    assert_eq!(&answer, ANSWER, "unexpected answer body");

    // Dropping closes the client socket: the half-close the relay waits on.
    drop(stream);
    Ok(())
}
