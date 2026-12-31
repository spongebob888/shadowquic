use std::net::SocketAddr;
use std::sync::Arc;

use base64::Engine;
use shadowquic::Manager;
use shadowquic::config::{AuthUser, MixedServerCfg, SocketOpt, SocksClientCfg, SocksServerCfg};
use shadowquic::direct::outbound::DirectOut;
use shadowquic::mixed::inbound::MixedServer;
use shadowquic::socks::inbound::SocksServer;
use shadowquic::socks::outbound::SocksClient;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Barrier;
use tokio::time::Duration;

use tracing::{debug, info, trace};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::test]
async fn test_http_head_forward() {
    init_tracing();

    let target_addr = spawn_http_target().await;
    spawn_mixed_proxy_chain(11080, 11094).await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut stream = TcpStream::connect("127.0.0.1:11080").await.unwrap();

    let req = format!(
        "HEAD http://{}/hello HTTP/1.1\r\n\
         Host: {}\r\n\
         Proxy-Connection: keep-alive\r\n\
         User-Agent: test-http-head-forward\r\n\
         \r\n",
        target_addr, target_addr
    );

    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let resp = read_to_end(&mut stream).await;
    let text = String::from_utf8_lossy(&resp);

    info!("HEAD response:\n{}", text);

    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "unexpected response: {}",
        text
    );
    assert!(
        text.contains("X-Method: HEAD"),
        "response should contain X-Method: HEAD, got: {}",
        text
    );
    assert!(
        text.contains("X-Path: /hello"),
        "response should contain X-Path: /hello, got: {}",
        text
    );
}

#[tokio::test]
async fn test_http_get_forward() {
    init_tracing();

    let target_addr = spawn_http_target().await;
    spawn_mixed_proxy_chain(11081, 11095).await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut stream = TcpStream::connect("127.0.0.1:11081").await.unwrap();

    let req = format!(
        "GET http://{}/hello?name=shadowquic HTTP/1.1\r\n\
         Host: {}\r\n\
         Proxy-Connection: keep-alive\r\n\
         User-Agent: test-http-get-forward\r\n\
         \r\n",
        target_addr, target_addr
    );

    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let resp = read_to_end(&mut stream).await;
    let text = String::from_utf8_lossy(&resp);

    info!("GET response:\n{}", text);

    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "unexpected response: {}",
        text
    );
    assert!(
        text.contains("X-Method: GET"),
        "response should contain X-Method: GET, got: {}",
        text
    );
    assert!(
        text.contains("X-Path: /hello?name=shadowquic"),
        "response should contain rewritten origin-form path, got: {}",
        text
    );
    assert!(
        text.contains("X-Proxy-Connection-Seen: false"),
        "proxy header should be stripped, got: {}",
        text
    );
}

#[tokio::test]
async fn test_http_connect_tunnel() {
    init_tracing();

    let echo_addr = spawn_echo_target().await;
    spawn_mixed_proxy_chain(11082, 11096).await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut stream = TcpStream::connect("127.0.0.1:11082").await.unwrap();

    let req = format!(
        "CONNECT {} HTTP/1.1\r\n\
         Host: {}\r\n\
         \r\n",
        echo_addr, echo_addr
    );

    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut head = vec![0u8; 1024];
    let n = stream.read(&mut head).await.unwrap();
    let text = String::from_utf8_lossy(&head[..n]);

    info!("CONNECT response:\n{}", text);

    assert!(
        text.starts_with("HTTP/1.1 200 Connection Established"),
        "unexpected CONNECT response: {}",
        text
    );

    let payload = b"hello through connect tunnel";
    stream.write_all(payload).await.unwrap();
    stream.flush().await.unwrap();

    let mut recv = vec![0u8; payload.len()];
    stream.read_exact(&mut recv).await.unwrap();

    assert_eq!(&recv, payload);
}

fn init_tracing() {
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer())
        .with(
            tracing_subscriber::filter::Targets::new()
                .with_target("shadowquic", tracing::level_filters::LevelFilter::TRACE)
                .with_target(
                    "http_proxy_test",
                    tracing::level_filters::LevelFilter::TRACE,
                ),
        )
        .try_init();

    trace!("tracing initialized");
}

async fn spawn_mixed_proxy_chain(entry_port: u16, upstream_port: u16) {
    // entry proxy: mixed inbound -> socks outbound
    let mixed_server = MixedServer::new(MixedServerCfg {
        tag: "inbound".into(),
        default_outbound: None,
        bind_addr: format!("127.0.0.1:{}", entry_port).parse().unwrap(),
        users: vec![],
    })
    .await
    .unwrap();

    let socks_client = SocksClient::new(
        SocksClientCfg {
            half_close_timeout: 0,
            #[cfg(feature = "dns-server")]
            dns: None,
            #[cfg(feature = "dns-server")]
            addr_resolver: None,
            addr_dns_strategy: Default::default(),
            tag: "outbound".into(),
            addr: SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, upstream_port)).into(),
            username: Some("test".into()),
            password: Some("test".into()),
            socket_opt: SocketOpt::default(),
        },
        std::sync::Arc::new(shadowquic::dns::ResolverManager::new()),
    );

    let client = Manager::single(Box::new(mixed_server), std::sync::Arc::new(socks_client));

    // upstream proxy: socks inbound -> direct outbound
    let socks_server = SocksServer::new(SocksServerCfg {
        tag: "inbound".into(),
        default_outbound: None,
        bind_addr: format!("[::1]:{}", upstream_port).parse().unwrap(),
        users: vec![AuthUser {
            username: "test".into(),
            password: "test".into(),
        }],
    })
    .await
    .unwrap();

    let direct = DirectOut::default();

    let server = Manager::single(Box::new(socks_server), std::sync::Arc::new(direct));

    tokio::spawn(server.run());
    tokio::time::sleep(Duration::from_millis(100)).await;

    tokio::spawn(client.run());
    tokio::time::sleep(Duration::from_millis(100)).await;
}

async fn spawn_http_target() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (mut stream, peer) = listener.accept().await.unwrap();
            debug!("http target accepted connection from {}", peer);

            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];

                loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if buf.len() > 64 * 1024 {
                        return;
                    }
                }

                let req = String::from_utf8_lossy(&buf);
                debug!("http target got request:\n{}", req);

                let mut lines = req.split("\r\n");
                let request_line = lines.next().unwrap_or_default();

                let mut parts = request_line.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let path = parts.next().unwrap_or_default();

                let proxy_connection_seen = req
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("proxy-connection:"));

                let body = if method.eq_ignore_ascii_case("HEAD") {
                    Vec::new()
                } else {
                    b"hello-from-target".to_vec()
                };

                let resp = format!(
                    "HTTP/1.1 200 OK\r\n\
                     Content-Length: {}\r\n\
                     Connection: close\r\n\
                     X-Method: {}\r\n\
                     X-Path: {}\r\n\
                     X-Proxy-Connection-Seen: {}\r\n\
                     \r\n",
                    body.len(),
                    method,
                    path,
                    proxy_connection_seen,
                );

                stream.write_all(resp.as_bytes()).await.unwrap();
                if !body.is_empty() {
                    stream.write_all(&body).await.unwrap();
                }
                stream.flush().await.unwrap();
            });
        }
    });

    addr
}

async fn spawn_echo_target() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (mut stream, peer) = listener.accept().await.unwrap();
            debug!("echo target accepted connection from {}", peer);

            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    let n = stream.read(&mut buf).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    stream.write_all(&buf[..n]).await.unwrap();
                    stream.flush().await.unwrap();
                }
            });
        }
    });

    addr
}

async fn read_to_end(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 2048];

    loop {
        match tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => out.extend_from_slice(&buf[..n]),
            Ok(Err(e)) => panic!("read failed: {e}"),
            Err(_) => break,
        }
    }

    out
}

#[tokio::test]
async fn test_http_auth_required() {
    init_tracing();

    let target_addr = spawn_http_target().await;
    let entry_port = 11083;

    let mixed_server = MixedServer::new(MixedServerCfg {
        tag: "inbound".into(),
        default_outbound: None,
        bind_addr: format!("127.0.0.1:{}", entry_port).parse().unwrap(),
        users: vec![AuthUser {
            username: "myuser".into(),
            password: "mypass".into(),
        }],
    })
    .await
    .unwrap();

    let direct = DirectOut::default();

    let manager = Manager::single(Box::new(mixed_server), std::sync::Arc::new(direct));

    tokio::spawn(manager.run());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Without auth -> 407
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", entry_port))
        .await
        .unwrap();
    let req = format!(
        "GET http://{}/hello HTTP/1.1\r\nHost: {}\r\n\r\n",
        target_addr, target_addr
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let resp = read_to_end(&mut stream).await;
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 407"),
        "expected 407 without auth, got: {}",
        text
    );

    // With correct auth -> 200
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", entry_port))
        .await
        .unwrap();
    let creds = base64::engine::general_purpose::STANDARD.encode(b"myuser:mypass");
    let req = format!(
        "GET http://{}/hello HTTP/1.1\r\n\
         Host: {}\r\n\
         Proxy-Authorization: Basic {}\r\n\
         \r\n",
        target_addr, target_addr, creds
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let resp = read_to_end(&mut stream).await;
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "expected 200 with auth, got: {}",
        text
    );

    // With wrong auth -> 407
    let mut stream = TcpStream::connect(format!("127.0.0.1:{}", entry_port))
        .await
        .unwrap();
    let bad_creds = base64::engine::general_purpose::STANDARD.encode(b"myuser:wrong");
    let req = format!(
        "GET http://{}/hello HTTP/1.1\r\n\
         Host: {}\r\n\
         Proxy-Authorization: Basic {}\r\n\
         \r\n",
        target_addr, target_addr, bad_creds
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let resp = read_to_end(&mut stream).await;
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 407"),
        "expected 407 with wrong auth, got: {}",
        text
    );
}

#[tokio::test]
async fn test_mixed_concurrent_connections() {
    init_tracing();

    let target_addr = spawn_http_target().await;
    let entry_port = 11084;
    let upstream_port = 11098;

    spawn_mixed_proxy_chain(entry_port, upstream_port).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let barrier = Arc::new(Barrier::new(5));
    let mut handles = Vec::new();

    for i in 0..5 {
        let barrier = barrier.clone();
        let target = target_addr;
        handles.push(tokio::spawn(async move {
            let mut stream = TcpStream::connect(format!("127.0.0.1:{}", entry_port))
                .await
                .unwrap();

            barrier.wait().await;

            let req = format!(
                "GET http://{}/concurrent?i={} HTTP/1.1\r\n\
                 Host: {}\r\n\
                 \r\n",
                target, i, target
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();

            let resp = read_to_end(&mut stream).await;
            let text = String::from_utf8_lossy(&resp);
            assert!(
                text.starts_with("HTTP/1.1 200 OK"),
                "concurrent request {} failed: {}",
                i,
                text
            );
            assert!(
                text.contains(&format!("X-Path: /concurrent?i={}", i)),
                "response {} should contain path, got: {}",
                i,
                text
            );
        }));
    }

    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn test_mixed_socks5_and_http_interleaved() {
    init_tracing();

    let echo_addr = spawn_echo_target().await;
    let http_target = spawn_http_target().await;
    let entry_port = 11085;
    let upstream_port = 11099;

    spawn_mixed_proxy_chain(entry_port, upstream_port).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // HTTP request
    let mut http_stream = TcpStream::connect(format!("127.0.0.1:{}", entry_port))
        .await
        .unwrap();
    let req = format!(
        "GET http://{}/mixed HTTP/1.1\r\nHost: {}\r\n\r\n",
        http_target, http_target
    );
    http_stream.write_all(req.as_bytes()).await.unwrap();
    http_stream.flush().await.unwrap();

    // CONNECT tunnel
    let mut conn_stream = TcpStream::connect(format!("127.0.0.1:{}", entry_port))
        .await
        .unwrap();
    let req = format!(
        "CONNECT {} HTTP/1.1\r\nHost: {}\r\n\r\n",
        echo_addr, echo_addr
    );
    conn_stream.write_all(req.as_bytes()).await.unwrap();
    conn_stream.flush().await.unwrap();

    let mut head = vec![0u8; 1024];
    let n = conn_stream.read(&mut head).await.unwrap();
    let text = String::from_utf8_lossy(&head[..n]);
    assert!(text.starts_with("HTTP/1.1 200 Connection Established"));

    let payload = b"interleaved test data";
    conn_stream.write_all(payload).await.unwrap();
    conn_stream.flush().await.unwrap();
    let mut recv = vec![0u8; payload.len()];
    conn_stream.read_exact(&mut recv).await.unwrap();
    assert_eq!(&recv, payload);

    // Read HTTP response
    let resp = read_to_end(&mut http_stream).await;
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 200 OK"),
        "HTTP request failed: {}",
        text
    );
    assert!(
        text.contains("X-Path: /mixed"),
        "response should contain path, got: {}",
        text
    );
}

async fn spawn_direct_mixed_proxy(users: Vec<AuthUser>) -> SocketAddr {
    let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);

    let mixed_server = MixedServer::new(MixedServerCfg {
        tag: "inbound".into(),
        default_outbound: None,
        bind_addr: addr,
        users,
    })
    .await
    .unwrap();

    let manager = Manager::single(Box::new(mixed_server), Arc::new(DirectOut::default()));
    tokio::spawn(manager.run());
    tokio::time::sleep(Duration::from_millis(80)).await;
    addr
}

async fn read_to_clean_eof(stream: &mut TcpStream, limit: Duration) -> Vec<u8> {
    let mut out = Vec::new();
    tokio::time::timeout(limit, stream.read_to_end(&mut out))
        .await
        .expect("timed out reading response")
        .expect("expected clean EOF, got socket error/RST");
    out
}

#[tokio::test]
async fn test_http_basic_auth_colon_semantics() {
    init_tracing();

    let target_addr = spawn_http_target().await;
    let proxy_addr = spawn_direct_mixed_proxy(vec![
        AuthUser {
            username: "a:b".into(),
            password: "c".into(),
        },
        AuthUser {
            username: "alice".into(),
            password: "s:cret".into(),
        },
    ])
    .await;

    // Basic YTpiOmM= ("a:b:c") must NOT authenticate user "a:b" with password "c" -> 407
    let mut s1 = TcpStream::connect(proxy_addr).await.unwrap();
    let req1 = format!(
        "GET http://{target_addr}/hello HTTP/1.1\r\n\
         Host: {target_addr}\r\n\
         Proxy-Authorization: Basic YTpiOmM=\r\n\
         \r\n"
    );
    s1.write_all(req1.as_bytes()).await.unwrap();
    let resp1 = read_to_clean_eof(&mut s1, Duration::from_secs(3)).await;
    assert!(
        resp1.starts_with(b"HTTP/1.1 407"),
        "expected 407 for colon-in-username, got: {}",
        String::from_utf8_lossy(&resp1)
    );

    // Basic YWxpY2U6czpjcmV0 ("alice:s:cret") must authenticate -> 200
    let mut s2 = TcpStream::connect(proxy_addr).await.unwrap();
    let req2 = format!(
        "GET http://{target_addr}/hello HTTP/1.1\r\n\
         Host: {target_addr}\r\n\
         Proxy-Authorization: Basic YWxpY2U6czpjcmV0\r\n\
         \r\n"
    );
    s2.write_all(req2.as_bytes()).await.unwrap();
    let resp2 = read_to_clean_eof(&mut s2, Duration::from_secs(3)).await;
    assert!(
        resp2.starts_with(b"HTTP/1.1 200 OK"),
        "expected 200 for colon-in-password, got: {}",
        String::from_utf8_lossy(&resp2)
    );
}

#[tokio::test]
async fn test_http_plain_second_request_not_forwarded_and_closed() {
    init_tracing();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = listener.local_addr().unwrap();
    let extra_bytes = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
    let extra_bytes_bg = extra_bytes.clone();
    let origin_done = Arc::new(tokio::sync::Notify::new());
    let origin_done_bg = origin_done.clone();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp)).await
        {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                extra_bytes_bg
                    .lock()
                    .await
                    .extend_from_slice(&buf[pos + 4..]);
                break;
            }
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfirst")
            .await
            .unwrap();
        stream.flush().await.unwrap();

        let mut more = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.read_to_end(&mut more)).await;
        extra_bytes_bg.lock().await.extend_from_slice(&more);
        origin_done_bg.notify_one();
    });

    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;
    let mut s = TcpStream::connect(proxy_addr).await.unwrap();
    let req1 = format!("GET http://{target_addr}/first HTTP/1.1\r\nHost: {target_addr}\r\n\r\n");
    s.write_all(req1.as_bytes()).await.unwrap();

    let expected = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nfirst";
    let mut got1 = vec![0u8; expected.len()];
    tokio::time::timeout(Duration::from_secs(3), s.read_exact(&mut got1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got1, expected);

    let req2 = format!(
        "GET http://{target_addr}/second HTTP/1.1\r\n\
         Host: {target_addr}\r\n\
         Proxy-Authorization: Basic c2VjcmV0OnBhc3M=\r\n\
         \r\n"
    );
    s.write_all(req2.as_bytes()).await.unwrap();

    let mut tail = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut tail))
        .await
        .expect("proxy did not close after second request");
    assert!(tail.is_empty());

    tokio::time::timeout(Duration::from_secs(3), origin_done.notified())
        .await
        .expect("origin did not observe close");
    assert!(
        extra_bytes.lock().await.is_empty(),
        "second request leaked to origin"
    );
}

#[tokio::test]
async fn test_http_plain_unsupported_method_and_body_rejected() {
    init_tracing();

    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;

    let mut s = TcpStream::connect(proxy_addr).await.unwrap();
    s.write_all(b"POST http://127.0.0.1:80/ HTTP/1.1\r\nHost: 127.0.0.1:80\r\n\r\n")
        .await
        .unwrap();
    let resp = read_to_clean_eof(&mut s, Duration::from_secs(3)).await;
    assert!(
        resp.starts_with(b"HTTP/1.1 405"),
        "expected 405, got: {}",
        String::from_utf8_lossy(&resp)
    );

    for raw in [
        b"GET http://127.0.0.1:80/ HTTP/1.1\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"GET http://127.0.0.1:80/ HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".as_slice(),
    ] {
        let mut s = TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(raw).await.unwrap();
        let resp = read_to_clean_eof(&mut s, Duration::from_secs(3)).await;
        assert!(
            resp.starts_with(b"HTTP/1.1 400"),
            "expected 400, got: {}",
            String::from_utf8_lossy(&resp)
        );
    }
}

#[tokio::test]
async fn test_http_plain_client_half_close_preserves_full_8mib_response() {
    init_tracing();

    const BODY_LEN: usize = 8 * 1024 * 1024;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            req.extend_from_slice(&tmp[..n]);
            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let header =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {BODY_LEN}\r\nConnection: close\r\n\r\n");
        stream.write_all(header.as_bytes()).await.unwrap();

        let mut chunk = vec![0u8; 64 * 1024];
        let mut offset = 0usize;
        while offset < BODY_LEN {
            let len = chunk.len().min(BODY_LEN - offset);
            for (j, slot) in chunk[..len].iter_mut().enumerate() {
                *slot = ((offset + j) % 251) as u8;
            }
            stream.write_all(&chunk[..len]).await.unwrap();
            offset += len;
        }
        stream.shutdown().await.unwrap();
        // Drain before dropping so kernel does not send RST while response bytes are in flight.
        let mut drain = [0u8; 256];
        while let Ok(Ok(n)) =
            tokio::time::timeout(Duration::from_secs(5), stream.read(&mut drain)).await
        {
            if n == 0 {
                break;
            }
        }
    });

    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(32 * 1024).unwrap();
    let mut s = sock.connect(proxy_addr).await.unwrap();

    let req = format!("GET http://{target_addr}/big HTTP/1.1\r\nHost: {target_addr}\r\n\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    s.flush().await.unwrap();

    tokio::time::sleep(Duration::from_millis(80)).await;
    s.shutdown().await.unwrap();

    let resp = read_to_clean_eof(&mut s, Duration::from_secs(15)).await;
    let header_end = resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("missing response header terminator")
        + 4;
    let body = &resp[header_end..];
    assert_eq!(body.len(), BODY_LEN, "response body was truncated");
    for (i, &b) in body.iter().enumerate() {
        let expected = (i % 251) as u8;
        assert_eq!(
            b, expected,
            "byte mismatch at offset {i}: got {b}, expected {expected}"
        );
    }
}

#[tokio::test]
async fn test_http_hop_by_hop_dynamic_and_static_stripped() {
    init_tracing();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let captured_bg = captured.clone();

    tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let captured_bg = captured_bg.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp))
                        .await
                        .unwrap()
                        .unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                captured_bg.lock().await.push(buf);
                let resp = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                stream.write_all(resp).await.unwrap();
                stream.shutdown().await.unwrap();
                let mut drain = [0u8; 64];
                let _ = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut drain)).await;
            });
        }
    });

    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;

    // 1. Dynamic Connection-named custom header X-Hop must be dropped.
    let mut s1 = TcpStream::connect(proxy_addr).await.unwrap();
    let req1 = format!(
        "GET http://{target_addr}/dyn HTTP/1.1\r\n\
         Host: {target_addr}\r\n\
         Connection: X-Hop\r\n\
         X-Hop: secret\r\n\
         X-Keep: yes\r\n\
         \r\n"
    );
    s1.write_all(req1.as_bytes()).await.unwrap();
    let resp1 = read_to_clean_eof(&mut s1, Duration::from_secs(3)).await;
    assert!(resp1.starts_with(b"HTTP/1.1 200 OK"));

    // 2. Static hop-by-hop headers TE / Trailer / Upgrade dropped without Connection naming them.
    let mut s2 = TcpStream::connect(proxy_addr).await.unwrap();
    let req2 = format!(
        "GET http://{target_addr}/static HTTP/1.1\r\n\
         Host: {target_addr}\r\n\
         TE: trailers\r\n\
         Trailer: Expires\r\n\
         Upgrade: websocket\r\n\
         X-Keep: yes\r\n\
         \r\n"
    );
    s2.write_all(req2.as_bytes()).await.unwrap();
    let resp2 = read_to_clean_eof(&mut s2, Duration::from_secs(3)).await;
    assert!(resp2.starts_with(b"HTTP/1.1 200 OK"));

    let heads = captured.lock().await;
    assert_eq!(heads.len(), 2);
    let h1 = String::from_utf8_lossy(&heads[0]);
    assert!(!h1.contains("X-Hop"), "dynamic X-Hop was forwarded: {h1}");
    assert!(h1.contains("X-Keep: yes\r\n"));
    let h2 = String::from_utf8_lossy(&heads[1]);
    assert!(!h2.contains("TE:"), "TE was forwarded: {h2}");
    assert!(!h2.contains("Trailer:"), "Trailer was forwarded: {h2}");
    assert!(!h2.contains("Upgrade:"), "Upgrade was forwarded: {h2}");
    assert!(h2.contains("X-Keep: yes\r\n"));
}

#[tokio::test]
async fn test_http_smuggling_and_malformed_requests_rejected() {
    init_tracing();

    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;

    let bad_400_cases: &[&[u8]] = &[
        b"GET http://127.0.0.1:80/ HTTP/1.1\r\nX-Foo: 1\nHost: evil.example\r\n\r\n",
        b"GET http://127.0.0.1:80/ HTTP/1.1 EXTRA\r\nHost: 127.0.0.1:80\r\n\r\n",
        "GET 你好世界 HTTP/1.1\r\nHost: example.com\r\n\r\n".as_bytes(),
        b"CONNECT 2001:db8::1 HTTP/1.1\r\nHost: 2001:db8::1\r\n\r\n",
        b"CONNECT [example.com]:80 HTTP/1.1\r\nHost: [example.com]:80\r\n\r\n",
        b"CONNECT example.com]:80 HTTP/1.1\r\nHost: example.com]:80\r\n\r\n",
        b"CONNECT user@host:80 HTTP/1.1\r\nHost: host:80\r\n\r\n",
    ];

    for raw in bad_400_cases {
        let mut s = TcpStream::connect(proxy_addr).await.unwrap();
        s.write_all(raw).await.unwrap();
        let resp = read_to_clean_eof(&mut s, Duration::from_secs(3)).await;
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 400"),
            "expected 400 for {:?}, got: {text}",
            String::from_utf8_lossy(raw)
        );
    }

    // 100KB head with terminator -> rejected (431). The proxy stops reading at its
    // header cap while the peer is still uploading, so this also pins down that the
    // rejection closes with FIN, not RST: a reset would wipe the queued 431 and the
    // client would read an empty reply. Half-close once the upload is queued, so the
    // drain usually ends at EOF rather than on its idle window.
    //
    // Upload and half-close are best effort: the read side is what is under test, so
    // this asserts 431 plus a clean EOF and ignores how the upload itself ended.
    let mut s = TcpStream::connect(proxy_addr).await.unwrap();
    let mut huge = b"GET http://127.0.0.1:80/ HTTP/1.1\r\nX-Pad: ".to_vec();
    huge.resize(100 * 1024, b'a');
    huge.extend_from_slice(b"\r\n\r\n");
    let _ = s.write_all(&huge).await;
    let _ = s.shutdown().await;
    let resp = read_to_clean_eof(&mut s, Duration::from_secs(3)).await;
    let text = String::from_utf8_lossy(&resp);
    assert!(
        text.starts_with("HTTP/1.1 431"),
        "expected 431 for 100KB head, got: {text}"
    );
}

#[tokio::test]
async fn test_http_gbk_cookie_and_query_without_slash() {
    init_tracing();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(Vec::<u8>::new()));
    let captured_bg = captured.clone();

    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        loop {
            let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut tmp))
                .await
                .unwrap()
                .unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        *captured_bg.lock().await = buf;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        let mut drain = [0u8; 64];
        let _ = tokio::time::timeout(Duration::from_secs(1), stream.read(&mut drain)).await;
    });

    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;
    let mut s = TcpStream::connect(proxy_addr).await.unwrap();
    let mut req =
        format!("GET http://{target_addr}?q=1#frag HTTP/1.1\r\nHost: {target_addr}\r\nCookie: a=")
            .into_bytes();
    req.extend_from_slice(&[0xc4, 0xe3, 0xba, 0xc3]); // GBK bytes
    req.extend_from_slice(b"\r\n\r\n");

    s.write_all(&req).await.unwrap();
    let resp = read_to_clean_eof(&mut s, Duration::from_secs(3)).await;
    assert!(resp.starts_with(b"HTTP/1.1 200 OK"));

    let got = captured.lock().await;
    let expected_line = b"GET /?q=1 HTTP/1.1\r\n";
    assert!(
        got.starts_with(expected_line),
        "origin did not see GET /?q=1: {:?}",
        String::from_utf8_lossy(&got)
    );
    let expected_host = format!("Host: {target_addr}\r\n");
    assert!(
        got.windows(expected_host.len())
            .any(|w| w == expected_host.as_bytes())
    );
    let expected_cookie = b"Cookie: a=\xc4\xe3\xba\xc3\r\n";
    assert!(
        got.windows(expected_cookie.len())
            .any(|w| w == expected_cookie),
        "GBK cookie bytes were altered"
    );
}

#[tokio::test]
async fn test_http_slow_31kb_head_incremental_scan() {
    init_tracing();

    let ok_target = spawn_http_target().await;
    let proxy_addr = spawn_direct_mixed_proxy(vec![]).await;
    let mut s = TcpStream::connect(proxy_addr).await.unwrap();
    let _ = s.set_nodelay(true);
    let mut big_head =
        format!("GET http://{ok_target}/slow HTTP/1.1\r\nHost: {ok_target}\r\n").into_bytes();
    let pad_line = format!("X-Pad: {}\r\n", "a".repeat(200));
    while big_head.len() + pad_line.len() + 2 < 31 * 1024 {
        big_head.extend_from_slice(pad_line.as_bytes());
    }
    big_head.extend_from_slice(b"\r\n");
    for b in &big_head {
        s.write_all(&[*b]).await.unwrap();
    }
    let resp = read_to_clean_eof(&mut s, Duration::from_secs(5)).await;
    assert!(
        resp.starts_with(b"HTTP/1.1 200 OK"),
        "expected 200 for 31KB head, got: {}",
        String::from_utf8_lossy(&resp)
    );
}
