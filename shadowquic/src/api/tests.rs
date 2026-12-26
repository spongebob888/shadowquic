use super::*;
#[cfg(feature = "dns-server")]
use crate::dns::DnsService;
use crate::{ProxyRequest, msgs::socks5::SocksAddr};
use std::net::SocketAddr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};

// Memory API tests explicitly select jemalloc as their host allocator.
#[cfg(all(
    feature = "jemalloc",
    any(
        target_os = "android",
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )
))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct FixtureOutbound {
    destination: SocketAddr,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Outbound for FixtureOutbound {
    async fn handle(&self, request: ProxyRequest) -> Result<(), SError> {
        let ProxyRequest::Tcp(mut session) = request else {
            panic!("HTTP probes must dispatch TCP sessions");
        };
        assert!(session.src_addr.is_none());
        assert!(session.user_context.observer.upgrade().is_none());
        self.calls.fetch_add(1, Ordering::Relaxed);
        let mut upstream = TcpStream::connect(self.destination).await?;
        tokio::io::copy_bidirectional(&mut session.stream, &mut upstream).await?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl SQStatsTrait for FixtureOutbound {
    async fn get_sq_stats(&self) -> Option<crate::squic::SQConnStats> {
        let stats = crate::msgs::squic::ConnStats {
            lost_packets: 0,
            sent_packets: self.calls.load(Ordering::Relaxed) as u64,
            rtt: 1.5,
            current_mtu: 1280,
        };
        let sampled_at = Instant::now();
        Some(crate::squic::SQConnStats {
            uplink: stats.clone(),
            downlink: stats,
            fec_local: Some(crate::msgs::squic::FECStats {
                rx_source_symbols: 11,
                rx_recovered_symbols: 2,
                rx_repair_symbols: 3,
                tx_source_symbols: 13,
                tx_repair_symbols: 4,
            }),
            fec_remote: None,
            time: sampled_at,
            birth_time: sampled_at - Duration::from_secs(60),
        })
    }

    /// Counted in `calls`, which `get_sq_stats` reports back as `sent_packets`,
    /// so a test can see the refresh through the quality JSON.
    async fn refresh_sq_stats(&self) {
        self.calls.fetch_add(1, Ordering::Relaxed);
    }
}

fn manager(
    outbounds: HashMap<String, Arc<dyn Outbound>>,
    sq_outbounds: HashMap<String, Arc<dyn SQStatsTrait>>,
) -> Arc<ApiManager> {
    Arc::new(ApiManager::new(
        None,
        outbounds,
        sq_outbounds,
        HashMap::new(),
        HashMap::new(),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        #[cfg(feature = "dns-server")]
        None,
    ))
}

fn probing_manager(tag: &str, outbound: Arc<FixtureOutbound>) -> Arc<ApiManager> {
    manager(
        HashMap::from([(tag.into(), outbound.clone() as Arc<dyn Outbound>)]),
        HashMap::from([(tag.into(), outbound as Arc<dyn SQStatsTrait>)]),
    )
}

async fn server(
    api: Arc<ApiManager>,
) -> (
    SocketAddr,
    watch::Sender<bool>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let listener = bind(&ApiConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        secret: None,
        tag: crate::config::default_api_tag(),
        ui_path: None,
        ui_download_url: crate::config::default_ui_download_url(),
    })
    .await
    .unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = watch::channel(false);
    (addr, stop, tokio::spawn(api.serve(listener, stopped)))
}

async fn call(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, Value) {
    call_with_authorization(addr, method, path, body, &[]).await
}

async fn call_with_authorization(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: &str,
    authorization: &[&str],
) -> (u16, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .header("content-type", "application/json");
    for value in authorization {
        request = request.header(hyper::header::AUTHORIZATION, *value);
    }
    let request = request
        .body(Full::new(Bytes::copy_from_slice(body.as_bytes())))
        .unwrap();
    let response = send_request(addr, request).await;
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["access-control-allow-origin"], "*");
    let status = response.status().as_u16();
    if status == 401 {
        assert_eq!(
            response.headers()[hyper::header::WWW_AUTHENTICATE],
            "Bearer"
        );
    }
    (status, serde_json::from_slice(response.body()).unwrap())
}

async fn send_request(addr: SocketAddr, request: Request<Full<Bytes>>) -> Response<Bytes> {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let _driver = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.await;
    }));
    tokio::time::timeout(Duration::from_secs(3), async {
        let (parts, body) = sender.send_request(request).await.unwrap().into_parts();
        Response::from_parts(parts, body.collect().await.unwrap().to_bytes())
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn cors_preflights_allow_bearer_and_json_without_authentication_or_dispatch() {
    let (target, _, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let mut api = probing_manager("proxy", outbound.clone());
    Arc::get_mut(&mut api).unwrap().secret = Some("test-secret".into());
    let (addr, stop, task) = server(api).await;
    for (method, path) in [
        ("GET", "/api/v1/traffic"),
        ("POST", "/api/v1/outbounds/proxy/probe"),
        ("PUT", "/api/v1/outbounds/proxy/selection"),
    ] {
        let request = Request::builder()
            .method("OPTIONS")
            .uri(path)
            .header("host", "localhost")
            .header("origin", "https://dashboard.example")
            .header("access-control-request-method", method)
            .header(
                "access-control-request-headers",
                "authorization, content-type",
            )
            .body(Full::new(Bytes::new()))
            .unwrap();
        let response = send_request(addr, request).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(response.body().is_empty());
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        assert_eq!(
            response.headers()["access-control-allow-methods"],
            "GET, POST, PUT, DELETE, OPTIONS"
        );
        assert_eq!(
            response.headers()["access-control-allow-headers"],
            "Authorization, Content-Type"
        );
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-credentials")
        );
    }
    assert_eq!(outbound.calls.load(Ordering::Relaxed), 0);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fixture_task.abort();
}

#[tokio::test]
async fn cors_headers_cover_success_and_errors_while_preserving_authentication() {
    let mut api = manager(HashMap::new(), HashMap::new());
    Arc::get_mut(&mut api).unwrap().secret = Some("test-secret".into());
    let (addr, stop, task) = server(api).await;
    for (method, path, authorized, expected) in [
        ("GET", "/api/v1/traffic", false, StatusCode::UNAUTHORIZED),
        ("GET", "/api/v1/traffic", true, StatusCode::OK),
        ("GET", "/missing", true, StatusCode::NOT_FOUND),
        (
            "DELETE",
            "/api/v1/traffic",
            true,
            StatusCode::METHOD_NOT_ALLOWED,
        ),
        (
            "OPTIONS",
            "/api/v1/traffic",
            false,
            StatusCode::UNAUTHORIZED,
        ),
        (
            "OPTIONS",
            "/api/v1/traffic",
            true,
            StatusCode::METHOD_NOT_ALLOWED,
        ),
    ] {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "localhost")
            .header("origin", "https://dashboard.example");
        if authorized {
            request = request.header("authorization", "Bearer test-secret");
        }
        let response = send_request(addr, request.body(Full::new(Bytes::new())).unwrap()).await;
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()["access-control-allow-origin"], "*");
        assert!(
            !response
                .headers()
                .contains_key("access-control-allow-credentials")
        );
        let body: Value = serde_json::from_slice(response.body()).unwrap();
        if expected == StatusCode::UNAUTHORIZED {
            assert_eq!(response.headers()["www-authenticate"], "Bearer");
            assert_eq!(body["error"]["code"], "unauthorized");
        }
    }
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

async fn fixture() -> (
    SocketAddr,
    mpsc::Receiver<(String, TcpStream)>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (send, recv) = mpsc::channel(8);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                if stream.read_exact(&mut byte).await.is_err() {
                    return;
                }
                request.push(byte[0]);
            }
            if send
                .send((String::from_utf8(request).unwrap(), stream))
                .await
                .is_err()
            {
                return;
            }
        }
    });
    (addr, recv, task)
}

#[tokio::test]
async fn routes_return_empty_collections_and_json_errors() {
    let (addr, stop, task) = server(manager(HashMap::new(), HashMap::new())).await;
    for (path, expected) in [
        ("/api/v1/outbounds", json!({"outbounds": []})),
        ("/api/v1/connections", json!({"connections": []})),
        ("/api/v1/traffic", json!({"inbounds": []})),
    ] {
        let (status, body) = call(addr, "GET", path, "").await;
        assert_eq!(status, 200);
        assert_eq!(body, expected);
        assert_eq!(call(addr, "POST", path, "{}").await.0, 405);
    }
    assert_eq!(call(addr, "GET", "/missing", "").await.0, 404);
    assert_eq!(
        call(addr, "POST", "/api/v1/outbounds/missing/probe", "{}")
            .await
            .0,
        404
    );
    let (status, body) = call(addr, "GET", "/api/v1/memory", "").await;
    if !cfg!(feature = "jemalloc") {
        assert_eq!(status, 404);
        assert_eq!(body["error"]["code"], "not_found");
    } else if cfg!(any(
        target_os = "android",
        all(
            any(target_os = "linux", target_os = "macos"),
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )) {
        assert_eq!(status, 200);
        assert_eq!(body["allocator"], "jemalloc");
        assert!(body["allocated_bytes"].as_u64().unwrap() > 0);
    } else {
        assert_eq!(status, 501);
        assert_eq!(body["error"]["code"], "memory_stats_unavailable");
    }
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn memory_profile_download_and_controls_are_feature_gated() {
    let (addr, stop, task) = server(manager(HashMap::new(), HashMap::new())).await;
    if !cfg!(feature = "mem-profile") {
        assert_eq!(
            call(addr, "GET", "/api/v1/memory/profile/status", "")
                .await
                .0,
            404
        );
        for path in [
            "/api/v1/memory/profile",
            "/api/v1/memory/profile/activate",
            "/api/v1/memory/profile/deactivate",
        ] {
            assert_eq!(call(addr, "POST", path, "").await.0, 404);
        }
    } else {
        assert_eq!(
            call(addr, "POST", "/api/v1/memory/profile/status", "")
                .await
                .0,
            405
        );
        for path in [
            "/api/v1/memory/profile",
            "/api/v1/memory/profile/activate",
            "/api/v1/memory/profile/deactivate",
        ] {
            assert_eq!(call(addr, "GET", path, "").await.0, 405);
        }
        // Keep enough live heap memory for jemalloc's default sampling interval.
        let allocation = std::hint::black_box(vec![42u8; 8 * 1024 * 1024]);
        #[cfg(all(
            feature = "mem-profile",
            any(
                target_os = "android",
                all(
                    any(target_os = "linux", target_os = "macos"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                )
            )
        ))]
        {
            fn assert_sampling_active(expected: bool) {
                let mut active = false;
                let mut size = size_of::<bool>();
                // SAFETY: prof.active returns a bool into a live, correctly sized output.
                let result = unsafe {
                    tikv_jemalloc_sys::mallctl(
                        c"prof.active".as_ptr(),
                        (&mut active as *mut bool).cast(),
                        &mut size,
                        std::ptr::null_mut(),
                        0,
                    )
                };
                assert_eq!(result, 0);
                assert_eq!(size, size_of::<bool>());
                assert_eq!(active, expected);
            }

            assert_sampling_active(true);
            let (status, body) = call(addr, "GET", "/api/v1/memory/profile/status", "").await;
            assert_eq!(status, 200);
            assert_eq!(body, json!({"active": true}));
            assert_sampling_active(true);
            // Repeated calls are idempotent, and paused profiles remain downloadable.
            for active in [false, false, true, true] {
                let action = if active { "activate" } else { "deactivate" };
                let path = format!("/api/v1/memory/profile/{action}");
                let (status, body) = call(addr, "POST", &path, "").await;
                assert_eq!(status, 200);
                assert_eq!(body, json!({"active": active}));
                assert_sampling_active(active);
                let (status, body) = call(addr, "GET", "/api/v1/memory/profile/status", "").await;
                assert_eq!(status, 200);
                assert_eq!(body, json!({"active": active}));
                assert_sampling_active(active);
                if !active {
                    let request = Request::builder()
                        .method("POST")
                        .uri("/api/v1/memory/profile")
                        .header("host", "localhost")
                        .body(Full::new(Bytes::new()))
                        .unwrap();
                    let response = send_request(addr, request).await;
                    assert_eq!(response.status(), StatusCode::OK);
                    let profile = std::str::from_utf8(response.body()).unwrap();
                    assert!(profile.starts_with("heap_v2/"));
                    assert!(profile.lines().any(|line| line.starts_with('@')));
                }
            }
        }
        if !cfg!(any(
            target_os = "android",
            all(
                any(target_os = "linux", target_os = "macos"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            )
        )) {
            let (status, body) = call(addr, "GET", "/api/v1/memory/profile/status", "").await;
            assert_eq!(status, 501);
            assert_eq!(body["error"]["code"], "memory_profiling_unavailable");
            for action in ["activate", "deactivate"] {
                let (status, body) = call(
                    addr,
                    "POST",
                    &format!("/api/v1/memory/profile/{action}"),
                    "",
                )
                .await;
                assert_eq!(status, 501);
                assert_eq!(body["error"]["code"], "memory_profiling_unavailable");
            }
        }
        for _ in 0..2 {
            let request = Request::builder()
                .method("POST")
                .uri("/api/v1/memory/profile")
                .header("host", "localhost")
                .body(Full::new(Bytes::new()))
                .unwrap();
            let response = send_request(addr, request).await;
            if cfg!(any(
                target_os = "android",
                all(
                    any(target_os = "linux", target_os = "macos"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                )
            )) {
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.headers()["content-type"],
                    "application/octet-stream"
                );
                assert_eq!(
                    response.headers()["content-disposition"],
                    "attachment; filename=shadowquic.heap"
                );
                assert_eq!(response.headers()["cache-control"], "no-store");
                assert_eq!(response.headers()["access-control-allow-origin"], "*");
                let profile = std::str::from_utf8(response.body()).unwrap();
                assert!(profile.starts_with("heap_v2/"), "{profile}");
                assert!(profile.contains("MAPPED_LIBRARIES:"));
                assert!(profile.lines().any(|line| line.starts_with('@')));
            } else {
                assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
                let error: Value = serde_json::from_slice(response.body()).unwrap();
                assert_eq!(error["error"]["code"], "memory_profiling_unavailable");
            }
        }
        drop(allocation);
    }
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

async fn assert_tokio_metric_route(expected_workers: u64) {
    let (addr, stop, task) = server(manager(HashMap::new(), HashMap::new())).await;
    let (status, body) = call(addr, "GET", "/api/v1/tokio_metric", "").await;
    assert_eq!(status, 200);
    assert_eq!(body.as_object().unwrap().len(), 3);
    assert_eq!(body["num_workers"], expected_workers);
    // The API server, HTTP connection handler, and client driver are alive.
    assert!(body["num_alive_tasks"].as_u64().unwrap() >= 3);
    assert!(body["global_queue_depth"].is_u64());
    let (status, body) = call(addr, "POST", "/api/v1/tokio_metric", "{}").await;
    assert_eq!(status, 405);
    assert_eq!(body["error"]["code"], "method_not_allowed");
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn tokio_metric_reports_current_thread_runtime() {
    assert_tokio_metric_route(1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokio_metric_reports_multi_thread_runtime() {
    assert_tokio_metric_route(2).await;
}

#[tokio::test]
async fn probe_drives_blocking_direct_outbound_and_closes_session_after_response() {
    let (target, mut requests, fixture_task) = fixture().await;
    let _fixture = AbortOnDrop(fixture_task);
    let outbound = crate::direct::outbound::DirectOut::default();
    let url = url::Url::parse(&format!("http://{target}/health?q=probe")).unwrap();
    let respond = async {
        let (request, mut peer) = requests.recv().await.unwrap();
        assert!(request.starts_with("GET /health?q=probe HTTP/1.1\r\n"));
        peer.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        // Keep the server side open: the probe must finish and close its relay
        // after receiving the response, without waiting for an upstream EOF.
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        let (result, ()) = tokio::join!(
            probe_http_outbound(&url, &outbound, Duration::from_secs(1)),
            respond
        );
        result.unwrap_or_else(|error| panic!("HTTP probe failed: {}", error.body.message));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn probes_preserve_http_target_cache_results_and_release_connections() {
    let (target, mut requests, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let api = probing_manager("proxy/one", outbound.clone());
    let (addr, stop, task) = server(api.clone()).await;
    // Listing quality must not initiate network activity.
    assert!(api.get_outbounds().await["outbounds"][0]["quality"]["probe"].is_null());
    assert_eq!(outbound.calls.load(Ordering::Relaxed), 0);
    let body = r#"{"url":"http://probe.test:8080/path?q=value"}"#;
    let probe = tokio::spawn(call(
        addr,
        "POST",
        "/api/v1/outbounds/proxy%2Fone/probe",
        body,
    ));
    let (request, mut peer) = requests.recv().await.unwrap();
    assert!(request.starts_with("GET /path?q=value HTTP/1.1\r\n"));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("host: probe.test:8080\r\n")
    );
    // Dispatched but not yet answered: the sample must not be taken yet.
    assert_eq!(outbound.calls.load(Ordering::Relaxed), 1);
    peer.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        .await
        .unwrap();
    let (status, result) = probe.await.unwrap();
    assert_eq!(status, 200);
    assert_eq!(result["status"], "ok");
    assert!(result["latency_ms"].is_u64());
    assert_eq!(
        api.get_outbounds().await["outbounds"][0]["quality"]["probe"],
        result
    );
    let (status, quality) = call(addr, "GET", "/api/v1/outbounds", "").await;
    assert_eq!(status, 200);
    let sample = &quality["outbounds"][0]["quality"]["sq_conn_stats"];
    // One probe dispatch plus one sample refresh taken after its round trip.
    assert_eq!(sample["uplink"]["sent_packets"], 2);
    assert_eq!(sample["uplink"]["rtt"], 1.5);
    assert_eq!(sample["downlink"]["current_mtu"], 1280);
    assert_eq!(
        sample["fec_local"],
        json!({
            "rx_source_symbols": 11,
            "rx_recovered_symbols": 2,
            "rx_repair_symbols": 3,
            "tx_source_symbols": 13,
            "tx_repair_symbols": 4,
        })
    );
    assert_eq!(sample.get("fec_remote"), Some(&Value::Null));
    // Connection lifetime is measured from birth, independently of sample freshness.
    assert_eq!(
        sample["duration_ms"].as_u64().unwrap(),
        sample["sample_age_ms"].as_u64().unwrap() + 60_000,
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );

    let probe = tokio::spawn(call(
        addr,
        "POST",
        "/api/v1/outbounds/proxy%2Fone/probe",
        body,
    ));
    let (_, mut peer) = requests.recv().await.unwrap();
    peer.write_all(
        b"HTTP/1.1 302 Found\r\nLocation: http://elsewhere.test/\r\nContent-Length: 0\r\n\r\n",
    )
    .await
    .unwrap();
    assert_eq!(probe.await.unwrap().0, 502);
    let cached = api.get_outbounds().await;
    let result = &cached["outbounds"][0]["quality"]["probe"];
    assert_eq!(result["status"], "failed");
    assert!(result["latency_ms"].is_null());
    // A failed probe still produced a round trip worth sampling: dispatch + refresh.
    assert_eq!(outbound.calls.load(Ordering::Relaxed), 4);
    assert_eq!(
        cached["outbounds"][0]["quality"]["sq_conn_stats"]["uplink"]["sent_packets"],
        4
    );
    assert_eq!(connections_json(&api).await, json!({"connections": []}));
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fixture_task.abort();
}

#[tokio::test]
async fn a_stalled_sample_refresh_does_not_hold_the_probe() {
    struct StalledRefresh;
    #[async_trait::async_trait]
    impl SQStatsTrait for StalledRefresh {
        async fn get_sq_stats(&self) -> Option<crate::squic::SQConnStats> {
            None
        }
        async fn refresh_sq_stats(&self) {
            std::future::pending().await
        }
    }
    let (target, mut requests, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let api = manager(
        HashMap::from([("proxy".into(), outbound as Arc<dyn Outbound>)]),
        HashMap::from([(
            "proxy".into(),
            Arc::new(StalledRefresh) as Arc<dyn SQStatsTrait>,
        )]),
    );
    let (addr, stop, task) = server(api).await;
    let probe = tokio::spawn(call(
        addr,
        "POST",
        "/api/v1/outbounds/proxy/probe",
        r#"{"url":"http://probe.test/","timeout_ms":1000}"#,
    ));
    let (_, mut peer) = requests.recv().await.unwrap();
    peer.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
        .await
        .unwrap();
    // The sample never arrives, so the probe must still answer on its own budget.
    let (status, result) = tokio::time::timeout(Duration::from_secs(2), probe)
        .await
        .expect("a stalled refresh must not hold the probe")
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(result["status"], "ok");
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fixture_task.abort();
}

#[tokio::test]
async fn probe_timeout_and_shutdown_cancel_outbound_sessions() {
    let (target, mut requests, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let api = probing_manager("proxy", outbound);
    let (addr, stop, task) = server(api.clone()).await;
    let body = r#"{"url":"http://probe.test/","timeout_ms":200}"#;
    let probe = tokio::spawn(call(addr, "POST", "/api/v1/outbounds/proxy/probe", body));
    let (_, mut peer) = requests.recv().await.unwrap();
    assert_eq!(
        call(addr, "POST", "/api/v1/outbounds/proxy/probe", body)
            .await
            .0,
        409
    );
    assert_eq!(probe.await.unwrap().0, 504);
    assert_eq!(
        api.get_outbounds().await["outbounds"][0]["quality"]["probe"]["status"],
        "timeout"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );

    // Start a second probe and stop the server without waiting for its long timeout.
    let client = TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(client))
        .await
        .unwrap();
    let _driver = AbortOnDrop(tokio::spawn(async move {
        let _ = connection.await;
    }));
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/outbounds/proxy/probe")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from_static(
            br#"{"url":"http://probe.test/"}"#,
        )))
        .unwrap();
    let probe = tokio::spawn(async move { sender.send_request(request).await });
    let (_, mut peer) = requests.recv().await.unwrap();
    stop.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(probe.await.unwrap().is_err());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    assert!(api.outbounds["proxy"].probe_lock.try_lock().is_ok());
    assert_eq!(
        api.get_outbounds().await["outbounds"][0]["quality"]["probe"]["status"],
        "timeout"
    );
    fixture_task.abort();
}

#[test]
fn probe_validation_rejects_invalid_urls_and_timeouts() {
    assert!(
        ProbeRequest {
            url: format!("http://{}/", "a".repeat(256)),
            timeout_ms: 1000,
        }
        .validate()
        .is_err()
    );
    for url in [
        "https://example.test/",
        "/relative",
        "http://user:pass@example.test/",
        "file:///tmp/test",
    ] {
        assert!(
            ProbeRequest {
                url: url.into(),
                timeout_ms: 1000
            }
            .validate()
            .is_err()
        );
    }
    for timeout_ms in [0, 60_001] {
        assert!(
            ProbeRequest {
                url: "http://example.test/".into(),
                timeout_ms
            }
            .validate()
            .is_err()
        );
    }
    assert!(decode_tag("bad%2").is_err());
    assert!(decode_tag("%FF").is_err());
}

#[tokio::test]
async fn api_binding_allows_wildcard_addresses_without_a_secret() {
    for addr in ["0.0.0.0:0", "[::]:0"] {
        let listener = bind(&ApiConfig {
            bind_addr: addr.parse().unwrap(),
            secret: None,
            tag: crate::config::default_api_tag(),
            ui_path: None,
            ui_download_url: crate::config::default_ui_download_url(),
        })
        .await
        .unwrap();
        assert!(listener.local_addr().unwrap().ip().is_unspecified());
    }
}

#[tokio::test]
async fn bearer_secret_protects_all_routes_before_validation_or_probe_dispatch() {
    let (target, mut requests, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let mut api = probing_manager("proxy", outbound.clone());
    Arc::get_mut(&mut api).unwrap().secret = Some("test-secret".into());
    let (addr, stop, task) = server(api).await;
    for (method, path, body) in [
        ("GET", "/api/v1/outbounds", ""),
        ("GET", "/api/v1/connections", ""),
        ("GET", "/api/v1/traffic", ""),
        ("GET", "/api/v1/tokio_metric", ""),
        ("GET", "/api/v1/memory", ""),
        ("POST", "/api/v1/memory/profile", ""),
        ("GET", "/api/v1/memory/profile/status", ""),
        ("POST", "/api/v1/memory/profile/activate", ""),
        ("POST", "/api/v1/memory/profile/deactivate", ""),
        ("GET", "/missing", ""),
        ("DELETE", "/api/v1/traffic", ""),
        ("POST", "/api/v1/outbounds/proxy/probe", "not json"),
        ("GET", "/api/v1/outbounds/proxy/selection", ""),
        (
            "PUT",
            "/api/v1/outbounds/proxy/selection",
            r#"{"selected":"other"}"#,
        ),
        (
            "POST",
            "/api/v1/outbounds/proxy/probe",
            r#"{"url":"http://example.test/"}"#,
        ),
    ] {
        for authorization in [
            vec![],
            vec!["Bearer wrong"],
            vec!["Bearer test-secreu"],
            vec!["Basic test-secret"],
            vec!["Bearer"],
            vec!["Bearer "],
            vec!["Bearer test-secret", "Bearer test-secret"],
        ] {
            let (status, body) =
                call_with_authorization(addr, method, path, body, &authorization).await;
            assert_eq!(status, 401, "{method} {path} {authorization:?}");
            assert_eq!(body["error"]["code"], "unauthorized");
            assert!(!body.to_string().contains("test-secret"));
        }
    }
    assert_eq!(outbound.calls.load(Ordering::Relaxed), 0);
    assert!(requests.try_recv().is_err());
    for authorization in [
        "Bearer test-secret",
        "bearer test-secret",
        "BEARER   test-secret",
    ] {
        let (status, body) =
            call_with_authorization(addr, "GET", "/api/v1/outbounds", "", &[authorization]).await;
        assert_eq!(status, 200);
        assert_eq!(body["outbounds"][0]["tag"], "proxy");
    }
    assert_eq!(
        call_with_authorization(addr, "GET", "/missing", "", &["Bearer test-secret"])
            .await
            .0,
        404
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fixture_task.abort();
}

#[tokio::test]
async fn selector_api_lists_switches_and_rejects_invalid_updates() {
    let mut outbounds: HashMap<String, Arc<dyn Outbound>> = HashMap::from([
        (
            "a".into(),
            Arc::new(crate::drop_outbound::DropOutbound::default()) as Arc<dyn Outbound>,
        ),
        (
            "b".into(),
            Arc::new(crate::drop_outbound::DropOutbound::default()) as Arc<dyn Outbound>,
        ),
    ]);
    let selector = Arc::new(
        crate::selector::SelectorOutbound::new(
            crate::config::SelectorOutCfg {
                tag: "choice/one".into(),
                outbounds: vec!["a".into(), "b".into()],
                selected: None,
            },
            &outbounds,
        )
        .unwrap(),
    );
    outbounds.insert("choice/one".into(), selector.clone());
    let mut api = manager(outbounds, HashMap::new());
    Arc::get_mut(&mut api)
        .unwrap()
        .selectable_outbounds
        .insert("choice/one".into(), selector.clone());
    let (addr, stop, task) = server(api).await;
    let path = "/api/v1/outbounds/choice%2Fone/selection";
    let initial = json!({"selected": "a", "outbounds": ["a", "b"]});
    assert_eq!(call(addr, "GET", path, "").await, (200, initial.clone()));
    let (_, listing) = call(addr, "GET", "/api/v1/outbounds", "").await;
    assert_eq!(listing["outbounds"][2]["selector"], initial);
    for body in [
        "not json",
        "{}",
        r#"{"selected":null}"#,
        r#"{"selected":"missing"}"#,
        r#"{"selected":"b","extra":1}"#,
    ] {
        assert_eq!(call(addr, "PUT", path, body).await.0, 400, "{body}");
        assert_eq!(selector.state().selected, "a");
    }
    assert_eq!(call(addr, "POST", path, "{}").await.0, 405);
    assert_eq!(
        call(
            addr,
            "PUT",
            "/api/v1/outbounds/missing/selection",
            r#"{"selected":"a"}"#
        )
        .await
        .0,
        404
    );
    assert_eq!(
        call(addr, "GET", "/api/v1/outbounds/a/selection", "")
            .await
            .0,
        400
    );
    let updated = json!({"selected": "b", "outbounds": ["a", "b"]});
    for _ in 0..2 {
        assert_eq!(
            call(addr, "PUT", path, r#"{"selected":"b"}"#).await,
            (200, updated.clone())
        );
    }
    assert_eq!(selector.state().selected, "b");
    let (_, listing) = call(addr, "GET", "/api/v1/outbounds", "").await;
    assert_eq!(listing["outbounds"][2]["selector"], updated);
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn omitted_or_empty_secret_allows_requests_without_authentication() {
    for secret in [None, Some(String::new())] {
        let api = Arc::new(ApiManager::new(
            secret,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            #[cfg(feature = "router-db")]
            HashMap::new(),
            #[cfg(feature = "dns-server")]
            None,
        ));
        let (addr, stop, task) = server(api).await;
        assert_eq!(call(addr, "GET", "/api/v1/traffic", "").await.0, 200);
        assert_eq!(
            call_with_authorization(addr, "GET", "/api/v1/traffic", "", &["Bearer wrong"])
                .await
                .0,
            200
        );
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn disconnecting_api_client_cancels_probe_without_overwriting_cache() {
    let (target, mut requests, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let api = probing_manager("proxy", outbound);
    let (addr, stop, task) = server(api.clone()).await;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let body = r#"{"url":"http://probe.test/"}"#;
    client.write_all(format!("POST /api/v1/outbounds/proxy/probe HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", body.len(), body).as_bytes()).await.unwrap();
    let (_, mut peer) = requests.recv().await.unwrap();
    drop(client);
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if api.outbounds["proxy"].probe_lock.try_lock().is_ok() {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(api.get_outbounds().await["outbounds"][0]["quality"]["probe"].is_null());
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), peer.read(&mut [0]))
            .await
            .unwrap()
            .unwrap(),
        0
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fixture_task.abort();
}

#[tokio::test]
async fn cached_quality_reads_do_not_wait_for_a_reconnecting_quic_outbound() {
    let cache = Mutex::<Option<crate::shadowquic::outbound::ShadowQuicConn>>::new(None);
    let _connecting = cache.lock().await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), quality::cached_stats(&cache))
            .await
            .unwrap()
            .is_none()
    );
}

fn tcp_request(dst: SocksAddr) -> (ProxyRequest, tokio::io::DuplexStream) {
    let (stream, peer) = tokio::io::duplex(1024);
    (
        ProxyRequest::Tcp(crate::TcpSession {
            stream: Box::new(stream),
            dst,
            src_addr: Some("[::1]:1234".parse().unwrap()),
            user_context: crate::UserContext::default(),
        }),
        peer,
    )
}

async fn connections_json(api: &ApiManager) -> Value {
    let response = response(StatusCode::OK, api.get_connections().await);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn connections_http_response_preserves_schema_and_string_id_order_for_many_sessions() {
    let observer = Arc::new(Observer::new());
    let inbound = "local\"\\\n";
    let outbound = "chosen\"\\\n";
    let api = Arc::new(ApiManager::new(
        None,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([(inbound.into(), observer.clone())]),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        #[cfg(feature = "dns-server")]
        None,
    ));
    let (expired, _peer) = tcp_request(SocksAddr::from_domain("expired.test".into(), 80));
    drop(observer.wrap_request(expired, outbound.into()).await);

    let mut sessions = Vec::new();
    let mut expected = Vec::new();
    for index in 0..1024 {
        let (dst, dst_ip, dst_domain) = match index % 3 {
            0 => (
                "192.0.2.1:443".parse::<SocketAddr>().unwrap().into(),
                Some("192.0.2.1"),
                None,
            ),
            1 => (
                "[2001:db8::1]:443".parse::<SocketAddr>().unwrap().into(),
                Some("2001:db8::1"),
                None,
            ),
            _ => (
                SocksAddr::from_domain("destination.test".into(), 443),
                None,
                Some("destination.test"),
            ),
        };
        let (request, peer) = tcp_request(dst);
        sessions.push((observer.wrap_request(request, outbound.into()).await, peer));
        let id = observer
            .tcp_scoreboard
            .lock()
            .await
            .last()
            .unwrap()
            .1
            .upgrade()
            .unwrap()
            .id;
        expected.push(json!({
            "id": id.to_string(), "protocol": "tcp", "inbound": inbound,
            "half_closed": false, "outbound": outbound, "src": "[::1]:1234", "sniffer": null,
            "dst_ip": dst_ip, "dst_domain": dst_domain, "dst_port": 443,
            "upload_bytes": 0, "download_bytes": 0,
            "duration_ms": 0, "first_response_ms": null,
        }));
    }
    expected.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let (addr, stop, task) = server(api).await;
    let (status, mut snapshot) = call(addr, "GET", "/api/v1/connections", "").await;
    assert_eq!(status, 200);
    for entry in snapshot["connections"].as_array_mut().unwrap() {
        assert!(entry["duration_ms"].is_u64());
        entry["duration_ms"] = json!(0);
    }
    assert_eq!(snapshot, json!({"connections": expected}));

    drop(sessions);
    assert_eq!(
        call(addr, "GET", "/api/v1/connections", "").await,
        (200, json!({"connections": []})),
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn traffic_sums_named_and_anonymous_users_and_follows_user_counter_changes() {
    struct Connection;
    impl crate::Stoppable for Connection {
        fn stop(&self) {}
    }
    let observer = Arc::new(Observer::new());
    observer
        .restore_stats(&[
            crate::msgs::squic::UserStats {
                username: "alice".into(),
                tcp_sent: 10,
                tcp_recv: 20,
                tcp_conns: 9,
                ..Default::default()
            },
            crate::msgs::squic::UserStats {
                username: "bob".into(),
                udp_sent: 30,
                udp_recv: 40,
                udp_conns: 9,
                ..Default::default()
            },
        ])
        .await;
    let api = ApiManager::new(
        None,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([("local".into(), observer.clone())]),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        #[cfg(feature = "dns-server")]
        None,
    );
    assert_eq!(
        api.get_traffic().await["inbounds"][0],
        json!({
            "inbound": "local", "tcp_download_bytes": 10, "tcp_upload_bytes": 20,
            "udp_download_bytes": 30, "udp_upload_bytes": 40, "tcp_conns": 0, "udp_conns": 0,
        })
    );
    let (request, mut peer) = tcp_request("192.0.2.1:443".parse::<SocketAddr>().unwrap().into());
    let ProxyRequest::Tcp(mut tcp) = observer.wrap_request(request, "selected".into()).await else {
        unreachable!()
    };
    peer.write_all(b"upload").await.unwrap();
    tcp.stream.read_exact(&mut [0; 6]).await.unwrap();
    tcp.stream.write_all(b"reply").await.unwrap();
    let conn: Arc<dyn crate::Stoppable> = Arc::new(Connection);
    let (send, recv) = mpsc::channel(1);
    let (reply, mut replies) = mpsc::channel(1);
    let dst: SocksAddr = "192.0.2.1:53".parse::<SocketAddr>().unwrap().into();
    let request: ProxyRequest = ProxyRequest::Udp(crate::UdpSession {
        recv: Box::new(recv),
        send: Arc::new(reply),
        stream: None,
        dst: dst.clone(),
        bind_addr: dst.clone(),
        src_addr: None,
        user_context: crate::UserContext {
            stats: Some(crate::StatsContext {
                username: "alice".into(),
                conn_id: 1,
                conn_handle: Arc::downgrade(&conn),
            }),
            ..Default::default()
        },
    });
    let ProxyRequest::Udp(mut udp) = observer.wrap_request(request, "selected".into()).await else {
        unreachable!()
    };
    send.send((Bytes::from_static(b"four"), dst.clone()))
        .await
        .unwrap();
    udp.recv.recv_from().await.unwrap();
    udp.send
        .send_to(Bytes::from_static(b"yes"), dst)
        .await
        .unwrap();
    replies.recv().await.unwrap();
    assert_eq!(
        api.get_traffic().await["inbounds"][0],
        json!({
            "inbound": "local", "tcp_download_bytes": 15, "tcp_upload_bytes": 26,
            "udp_download_bytes": 33, "udp_upload_bytes": 44, "tcp_conns": 1, "udp_conns": 1,
        })
    );
    observer.clear_user_stats("alice").await;
    assert_eq!(
        api.get_traffic().await["inbounds"][0],
        json!({
            "inbound": "local", "tcp_download_bytes": 5, "tcp_upload_bytes": 6,
            "udp_download_bytes": 30, "udp_upload_bytes": 40, "tcp_conns": 1, "udp_conns": 1,
        })
    );
    observer.remove_user("bob").await;
    assert_eq!(
        api.get_traffic().await["inbounds"][0],
        json!({
            "inbound": "local", "tcp_download_bytes": 5, "tcp_upload_bytes": 6,
            "udp_download_bytes": 0, "udp_upload_bytes": 0, "tcp_conns": 1, "udp_conns": 1,
        })
    );
    observer.clear_all_stats(&["".into()]).await;
    assert_eq!(
        api.get_traffic().await["inbounds"][0],
        json!({
            "inbound": "local", "tcp_download_bytes": 0, "tcp_upload_bytes": 0,
            "udp_download_bytes": 0, "udp_upload_bytes": 0, "tcp_conns": 1, "udp_conns": 1,
        })
    );
    drop(tcp);
    drop(udp);
    assert_eq!(
        api.get_traffic().await["inbounds"][0],
        json!({
            "inbound": "local", "tcp_download_bytes": 0, "tcp_upload_bytes": 0,
            "udp_download_bytes": 0, "udp_upload_bytes": 0, "tcp_conns": 0, "udp_conns": 0,
        })
    );
}

#[tokio::test]
async fn snapshots_report_active_sessions_and_preserve_udp_half_metadata() {
    let observer = Arc::new(Observer::new());
    let api = ApiManager::new(
        None,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([
            ("local".into(), observer.clone()),
            ("idle".into(), Arc::new(Observer::new())),
        ]),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        #[cfg(feature = "dns-server")]
        None,
    );
    let (request, mut peer) = tcp_request(SocksAddr::from_domain("destination.test".into(), 8443));
    let ProxyRequest::Tcp(mut tcp) = observer.wrap_request(request, "chosen".into()).await else {
        unreachable!()
    };
    let created = observer.tcp_scoreboard.lock().await[0]
        .1
        .upgrade()
        .unwrap()
        .created;
    let elapsed_before = millis(created.elapsed());
    let before = connections_json(&api).await;
    let initial = &before["connections"][0];
    assert_eq!(initial["protocol"], "tcp");
    assert_eq!(initial["src"], "[::1]:1234");
    assert!(initial["dst_ip"].is_null());
    assert_eq!(initial["dst_domain"], "destination.test");
    assert_eq!(initial["dst_port"], 8443);
    assert_eq!(initial["outbound"], "chosen");
    assert_eq!(initial["inbound"], "local");
    assert_eq!(initial["half_closed"], false);
    assert!(initial["first_response_ms"].is_null());
    let duration_ms = initial["duration_ms"].as_u64().unwrap();
    assert!(duration_ms >= elapsed_before);
    assert!(duration_ms <= millis(created.elapsed()));
    assert!(initial.get("created_at").is_none());
    peer.write_all(b"upload").await.unwrap();
    tcp.stream.read_exact(&mut [0; 6]).await.unwrap();
    tcp.stream.write_all(b"reply").await.unwrap();
    let after = connections_json(&api).await;
    assert_eq!(after["connections"][0]["id"], initial["id"]);
    assert_eq!(after["connections"][0]["upload_bytes"], 6);
    assert_eq!(after["connections"][0]["download_bytes"], 5);
    assert!(after["connections"][0]["duration_ms"].as_u64().unwrap() >= duration_ms);
    assert!(after["connections"][0]["first_response_ms"].is_u64());
    // Liveness and half-close status follow the scoreboard's weak pointers.
    let held_metadata = observer.tcp_scoreboard.lock().await[0].1.upgrade().unwrap();
    drop(tcp);
    let snapshot = connections_json(&api).await;
    assert_eq!(snapshot["connections"][0]["id"], initial["id"]);
    assert_eq!(snapshot["connections"][0]["half_closed"], true);
    assert!(snapshot["connections"][0]["download_bytes"].is_null());
    assert_eq!(api.get_traffic().await["inbounds"][1]["tcp_conns"], 1);
    drop(held_metadata);
    assert_eq!(connections_json(&api).await, json!({"connections": []}));
    assert_eq!(api.get_traffic().await["inbounds"][1]["tcp_conns"], 0);

    let (send_request, recv_request) = mpsc::channel(1);
    let (send_reply, mut recv_reply) = mpsc::channel(1);
    let dst: SocksAddr = "[2001:db8::1]:53".parse::<SocketAddr>().unwrap().into();
    let request: ProxyRequest = ProxyRequest::Udp(crate::UdpSession {
        recv: Box::new(recv_request),
        send: Arc::new(send_reply),
        stream: None,
        bind_addr: dst.clone(),
        dst: dst.clone(),
        src_addr: None,
        user_context: Default::default(),
    });
    let ProxyRequest::Udp(mut udp) = observer.wrap_request(request, "chosen".into()).await else {
        unreachable!()
    };
    send_request
        .send((Bytes::from_static(b"request"), dst.clone()))
        .await
        .unwrap();
    udp.recv.recv_from().await.unwrap();
    udp.send
        .send_to(Bytes::from_static(b"answer"), dst.clone())
        .await
        .unwrap();
    recv_reply.recv().await.unwrap();
    let before = connections_json(&api).await;
    assert_eq!(before["connections"][0]["half_closed"], false);
    assert_eq!(before["connections"][0]["upload_bytes"], 7);
    let send = udp.send.clone();
    drop(udp);
    let snapshot = connections_json(&api).await;
    let session = &snapshot["connections"][0];
    assert_eq!(session["protocol"], "udp");
    assert_eq!(session["id"], before["connections"][0]["id"]);
    assert_eq!(session["half_closed"], true);
    assert_eq!(session["dst_ip"], "2001:db8::1");
    assert!(session["dst_domain"].is_null());
    assert!(session["src"].is_null());
    assert!(session["upload_bytes"].is_null());
    assert!(session["duration_ms"].is_null());
    assert!(session["first_response_ms"].is_null());
    assert_eq!(session["download_bytes"], 6);
    assert_eq!(
        api.get_traffic().await,
        json!({"inbounds": [
            {"inbound": "idle", "tcp_download_bytes": 0, "tcp_upload_bytes": 0,
             "udp_download_bytes": 0, "udp_upload_bytes": 0, "tcp_conns": 0, "udp_conns": 0},
            {"inbound": "local", "tcp_download_bytes": 5, "tcp_upload_bytes": 6,
             "udp_download_bytes": 6, "udp_upload_bytes": 7, "tcp_conns": 0, "udp_conns": 0},
        ]})
    );
    drop(send);
    assert_eq!(connections_json(&api).await, json!({"connections": []}));
    assert_eq!(api.get_traffic().await["inbounds"][1]["udp_conns"], 0);
    let traffic = api.get_traffic().await;
    assert_eq!(traffic["inbounds"][1]["tcp_download_bytes"], 5);
    assert_eq!(traffic["inbounds"][1]["udp_download_bytes"], 6);
}

#[tokio::test]
async fn connections_report_half_closed_when_only_udp_receiver_remains() {
    let observer = Arc::new(Observer::new());
    let api = ApiManager::new(
        None,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([("local".into(), observer.clone())]),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        #[cfg(feature = "dns-server")]
        None,
    );
    let (send, recv) = mpsc::channel(1);
    let (reply, _replies) = mpsc::channel(1);
    let dst: SocksAddr = "192.0.2.1:53".parse::<SocketAddr>().unwrap().into();
    let request: ProxyRequest = ProxyRequest::Udp(crate::UdpSession {
        recv: Box::new(recv),
        send: Arc::new(reply),
        stream: None,
        dst: dst.clone(),
        bind_addr: dst.clone(),
        src_addr: Some("127.0.0.1:1234".parse().unwrap()),
        user_context: Default::default(),
    });
    let ProxyRequest::Udp(udp) = observer.wrap_request(request, "chosen".into()).await else {
        unreachable!()
    };
    let before = connections_json(&api).await;
    assert_eq!(before["connections"][0]["half_closed"], false);
    let mut receiver = udp.recv;
    drop(udp.send);
    send.send((Bytes::from_static(b"upload"), dst))
        .await
        .unwrap();
    receiver.recv_from().await.unwrap();
    let after = connections_json(&api).await;
    let session = &after["connections"][0];
    assert_eq!(session["id"], before["connections"][0]["id"]);
    assert!(
        session["duration_ms"].as_u64().unwrap()
            >= before["connections"][0]["duration_ms"].as_u64().unwrap()
    );
    assert_eq!(session["half_closed"], true);
    assert_eq!(session["src"], "127.0.0.1:1234");
    assert_eq!(session["upload_bytes"], 6);
    for field in [
        "outbound",
        "dst_ip",
        "dst_domain",
        "dst_port",
        "download_bytes",
        "first_response_ms",
    ] {
        assert!(session[field].is_null(), "{field}");
    }
    assert_eq!(api.get_traffic().await["inbounds"][0]["udp_conns"], 1);
    drop(receiver);
    assert_eq!(connections_json(&api).await, json!({"connections": []}));
    assert_eq!(api.get_traffic().await["inbounds"][0]["udp_conns"], 0);
}

#[tokio::test]
async fn invalid_and_unsupported_probe_requests_leave_cached_results_unchanged() {
    struct UnsupportedOutbound;
    #[async_trait::async_trait]
    impl Outbound for UnsupportedOutbound {
        async fn handle(&self, _: ProxyRequest) -> Result<(), SError> {
            Err(SError::ProtocolUnimpl)
        }
    }
    let (target, _requests, fixture_task) = fixture().await;
    let outbound = Arc::new(FixtureOutbound {
        destination: target,
        calls: 0.into(),
    });
    let api = manager(
        HashMap::from([
            ("proxy".into(), outbound.clone() as Arc<dyn Outbound>),
            (
                "drop".into(),
                Arc::new(crate::drop_outbound::DropOutbound::default()) as Arc<dyn Outbound>,
            ),
            (
                "unsupported".into(),
                Arc::new(UnsupportedOutbound) as Arc<dyn Outbound>,
            ),
        ]),
        HashMap::new(),
    );
    let cached = ProbeResult {
        url: "http://previous.test/".into(),
        status: "ok",
        latency_ms: Some(12),
        measured_at: timestamp(SystemTime::now()),
        error: None,
    };
    *api.outbounds["proxy"].probe.lock().unwrap() = Some(cached.clone());
    let (addr, stop, task) = server(api.clone()).await;
    for body in [
        "{}",
        "not json",
        r#"{"url":"https://example.test/"}"#,
        r#"{"url":"http://example.test/","timeout_ms":0}"#,
        r#"{"url":"http://example.test/","unknown":1}"#,
    ] {
        assert_eq!(
            call(addr, "POST", "/api/v1/outbounds/proxy/probe", body)
                .await
                .0,
            400
        );
    }
    assert_eq!(
        call(
            addr,
            "POST",
            "/api/v1/outbounds/unsupported/probe",
            r#"{"url":"http://example.test/"}"#
        )
        .await
        .0,
        501
    );
    assert_eq!(
        call(
            addr,
            "POST",
            "/api/v1/outbounds/drop/probe",
            r#"{"url":"http://example.test/"}"#
        )
        .await
        .0,
        502
    );
    assert_eq!(outbound.calls.load(Ordering::Relaxed), 0);
    assert_eq!(
        api.get_outbounds().await["outbounds"][1]["quality"]["probe"],
        json!(cached)
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    fixture_task.abort();
}

#[cfg(feature = "dns-server")]
#[tokio::test]
async fn connections_use_cached_domains_without_resolving_on_a_miss() {
    use simple_dns::{CLASS, Packet, PacketFlag, ResourceRecord, TYPE, rdata::RData};
    let upstream = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream.local_addr().unwrap();
    let responder = tokio::spawn(async move {
        let mut buf = [0; 2048];
        loop {
            let (len, peer) = upstream.recv_from(&mut buf).await.unwrap();
            let query = Packet::parse(&buf[..len]).unwrap();
            let mut response = Packet::new_reply(query.id());
            response.set_flags(PacketFlag::RECURSION_AVAILABLE);
            response.questions = query.questions.clone();
            let q = &query.questions[0];
            if q.qtype == TYPE::A.into() {
                response.answers.push(ResourceRecord::new(
                    q.qname.clone(),
                    CLASS::IN,
                    60,
                    RData::A("192.0.2.7".parse::<std::net::Ipv4Addr>().unwrap().into()),
                ));
            }
            upstream
                .send_to(&response.build_bytes_vec().unwrap(), peer)
                .await
                .unwrap();
        }
    });
    let cache = Arc::new(crate::dns::DnsCache::default());
    let dns = crate::dns::config::DnsUdpServerCfg {
        tag: "dns".into(),
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        upstream: upstream_addr,
        bypass_cache: false,
    }
    .build_with_cache(cache.clone())
    .await
    .unwrap();
    let resolver = dns.resolver.clone();
    let _worker = AbortOnDrop(tokio::spawn(async move {
        let mut dns = dns;
        let direct = crate::direct::outbound::DirectOut::default();
        while let Ok(request) = crate::Inbound::accept(&mut dns).await {
            // The resolver closes the request channel after receiving its reply.
            match direct.handle(request).await {
                Ok(()) | Err(SError::OutboundUnavailable) => {}
                Err(error) => panic!("DNS relay failed: {error}"),
            }
        }
    }));
    tokio::time::timeout(Duration::from_secs(3), resolver.resolve("cached.test"))
        .await
        .unwrap()
        .unwrap();
    // Stop the upstream: connection snapshots must use cache-only lookups.
    responder.abort();
    let observer = Arc::new(Observer::new());
    let api = ApiManager::new(
        None,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([("local".into(), observer.clone())]),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        Some(cache),
    );
    let (hit, _peer) = tcp_request("192.0.2.7:443".parse::<SocketAddr>().unwrap().into());
    let _hit = observer.wrap_request(hit, "chosen".into()).await;
    let (miss, _other_peer) = tcp_request("192.0.2.8:80".parse::<SocketAddr>().unwrap().into());
    let _miss = observer.wrap_request(miss, "chosen".into()).await;
    let snapshot = tokio::time::timeout(Duration::from_millis(100), connections_json(&api))
        .await
        .unwrap();
    let entries = snapshot["connections"].as_array().unwrap();
    let hit = entries
        .iter()
        .find(|entry| entry["dst_ip"] == "192.0.2.7")
        .unwrap();
    assert_eq!(hit["dst_domain"], "cached.test");
    let miss = entries
        .iter()
        .find(|entry| entry["dst_ip"] == "192.0.2.8")
        .unwrap();
    assert!(miss["dst_domain"].is_null());
}

#[cfg(feature = "sniffer")]
#[tokio::test]
async fn connections_sniffer_metadata_follows_receive_half_lifetime() {
    let observer = Arc::new(Observer::new());
    let api = ApiManager::new(
        None,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::from([("local".into(), observer.clone())]),
        #[cfg(feature = "router-db")]
        HashMap::new(),
        #[cfg(feature = "dns-server")]
        None,
    );
    let metadata = crate::plugin::sniffer::SniffResult {
        domain: "sniffed.example".into(),
        protocol: crate::config::SniffProtocol::Tls,
        version: "1.3",
    };
    let (mut request, _peer) = tcp_request(SocksAddr::from_domain("rewritten.example".into(), 443));
    request.user_context_mut().sniffer = Some(metadata.clone());
    let tracked = observer.wrap_request(request, "chosen".into()).await;
    let snapshot = connections_json(&api).await;
    assert_eq!(
        snapshot["connections"][0]["sniffer"],
        json!({
            "domain": "sniffed.example", "protocol": "tls", "version": "1.3",
        })
    );
    assert_eq!(snapshot["connections"][0]["protocol"], "tcp");
    assert_eq!(
        snapshot["connections"][0]["dst_domain"],
        "rewritten.example"
    );
    drop(tracked);
    assert!(
        connections_json(&api).await["connections"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    for keep_sender in [false, true] {
        let (_tx, rx) = mpsc::channel(1);
        let (tx, _rx) = mpsc::channel(1);
        let dst: SocksAddr = "192.0.2.1:443".parse::<SocketAddr>().unwrap().into();
        let request: ProxyRequest = ProxyRequest::Udp(crate::UdpSession {
            recv: Box::new(rx),
            send: Arc::new(tx),
            stream: None,
            bind_addr: dst.clone(),
            dst,
            src_addr: None,
            user_context: crate::UserContext {
                sniffer: Some(crate::plugin::sniffer::SniffResult {
                    protocol: crate::config::SniffProtocol::Quic,
                    version: "1",
                    ..metadata.clone()
                }),
                ..Default::default()
            },
        });
        let ProxyRequest::Udp(udp) = observer.wrap_request(request, "chosen".into()).await else {
            unreachable!()
        };
        let initial = connections_json(&api).await;
        let initial = &initial["connections"][0];
        assert_eq!(initial["protocol"], "udp");
        assert_eq!(
            initial["sniffer"],
            json!({
                "domain": "sniffed.example", "protocol": "quic", "version": "1",
            })
        );
        let crate::UdpSession { recv, send, .. } = udp;
        if keep_sender {
            drop(recv);
            let snapshot = connections_json(&api).await;
            assert_eq!(snapshot["connections"][0]["half_closed"], true);
            assert_eq!(snapshot["connections"][0]["sniffer"], Value::Null);
            drop(send);
        } else {
            drop(send);
            let snapshot = connections_json(&api).await;
            assert_eq!(snapshot["connections"][0]["half_closed"], true);
            assert_eq!(snapshot["connections"][0]["sniffer"], initial["sniffer"]);
            drop(recv);
        }
        assert!(
            connections_json(&api).await["connections"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

async fn log_socket(
    addr: SocketAddr,
    path: &str,
    authorization: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, tokio_tungstenite::tungstenite::Error> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = format!("ws://{addr}{path}").into_client_request().unwrap();
    if let Some(authorization) = authorization {
        request
            .headers_mut()
            .insert(hyper::header::AUTHORIZATION, authorization.parse().unwrap());
    }
    let stream = TcpStream::connect(addr).await.unwrap();
    tokio_tungstenite::client_async(request, stream)
        .await
        .map(|(socket, _)| socket)
}

#[tokio::test]
async fn log_websocket_authentication_streaming_and_shutdown() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Error, Message};
    use tracing_subscriber::prelude::*;

    tokio::time::timeout(Duration::from_secs(15), async {
        let _guard = logs::TEST_LOG_LOCK.lock().await;
        let mut api = manager(HashMap::new(), HashMap::new());
        Arc::get_mut(&mut api).unwrap().secret = Some("log secret".into());
        let (addr, stop, task) = server(api).await;
        for (path, token) in [
            ("/api/v1/logs", None),
            ("/api/v1/logs?token=wrong", None),
            ("/api/v1/logs?token=log+secret&token=log+secret", None),
            ("/api/v1/logs?token=log+secret", Some("Bearer wrong")),
        ] {
            match log_socket(addr, path, token).await {
                Err(Error::Http(response)) => {
                    assert_eq!(response.status(), StatusCode::UNAUTHORIZED)
                }
                other => panic!("expected unauthorized upgrade: {other:?}"),
            }
        }
        // Token authentication is limited to the log endpoint.
        assert_eq!(
            call(addr, "GET", "/api/v1/traffic?token=log+secret", "")
                .await
                .0,
            401
        );
        assert_eq!(
            call_with_authorization(addr, "GET", "/api/v1/logs", "", &["Bearer log secret"])
                .await
                .0,
            400
        );
        assert_eq!(
            call_with_authorization(addr, "POST", "/api/v1/logs", "", &["Bearer log secret"])
                .await
                .0,
            405
        );

        let mut first = log_socket(addr, "/api/v1/logs", Some("Bearer log secret"))
            .await
            .unwrap();
        let mut second = log_socket(addr, "/api/v1/logs?token=log+secret", None)
            .await
            .unwrap();
        let subscriber = tracing_subscriber::registry().with(logs::LogLayer);
        tracing::subscriber::with_default(subscriber, || {
            let parent = tracing::info_span!(
                "inbound",
                tag = "log-test",
                req_id = 42_u64,
                user = tracing::field::Empty
            );
            parent.record("user", "alice");
            let _entered = parent.enter();
            let child = tracing::info_span!("request", dst = "example.com:443");
            let _entered = child.enter();
            tracing::info!(
                event = "test:websocket_log",
                accepted = true,
                bytes = 123_u64,
                "streamed record"
            );
        });
        for socket in [&mut first, &mut second] {
            loop {
                let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
                    continue;
                };
                let record: Value = serde_json::from_str(&text).unwrap();
                if record["event"] != "test:websocket_log" {
                    continue;
                }
                assert_eq!(record["level"], "INFO");
                assert_eq!(record["fields"]["accepted"], true);
                assert_eq!(record["fields"]["bytes"], 123);
                assert_eq!(record["fields"]["message"], "streamed record");
                assert!(record["timestamp"].as_str().unwrap().ends_with('Z'));
                assert_eq!(record["spans"][0]["name"], "inbound");
                assert_eq!(record["spans"][0]["fields"]["req_id"], 42);
                assert_eq!(record["spans"][0]["fields"]["user"], "alice");
                assert_eq!(record["spans"][1]["fields"]["dst"], "example.com:443");
                break;
            }
        }
        // On this current-thread runtime the stream tasks cannot drain the
        // broadcast buffer until this synchronous burst finishes.
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(logs::LogLayer),
            || {
                for _ in 0..2048 {
                    tracing::info!(event = "test:log_burst", "burst");
                }
            },
        );
        loop {
            let Message::Text(text) = first.next().await.unwrap().unwrap() else {
                continue;
            };
            let record: Value = serde_json::from_str(&text).unwrap();
            if record["event"] == "api:logs_lagged" {
                assert!(record["dropped"].as_u64().unwrap() > 0);
                break;
            }
        }
        first
            .send(Message::Ping(Bytes::from_static(b"ping")))
            .await
            .unwrap();
        loop {
            if let Message::Pong(data) = first.next().await.unwrap().unwrap() {
                assert_eq!(data, Bytes::from_static(b"ping"));
                break;
            }
        }
        first.send(Message::Close(None)).await.unwrap();
        loop {
            if matches!(first.next().await, Some(Ok(Message::Close(_))) | None) {
                break;
            }
        }
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
        // Upgraded streams belong to the API's connection task set.
        loop {
            if matches!(
                second.next().await,
                None | Some(Err(_)) | Some(Ok(Message::Close(_)))
            ) {
                break;
            }
        }
        let (addr, stop, task) = server(manager(HashMap::new(), HashMap::new())).await;
        let mut socket = log_socket(addr, "/api/v1/logs", None).await.unwrap();
        socket.close(None).await.unwrap();
        stop.send(true).unwrap();
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
}

#[cfg(feature = "router-db")]
#[tokio::test]
async fn custom_database_http_edits_persist_and_update_live_lua_lookups() {
    use crate::{
        config::RouterDatabaseCfg,
        plugin::database::{Databases, RedbDatabase, RouterDB},
    };

    let temp = tempfile::tempdir().unwrap();
    let cfg: RouterDatabaseCfg = serde_saphyr::from_str(&format!(
        "type: custom\ntag: local/db\npath: {}\nlist: []",
        temp.path().join("local.redb").display()
    ))
    .unwrap();
    let dbs = Databases::build(std::slice::from_ref(&cfg), &mut HashMap::new()).unwrap();
    let lua = mlua::Lua::new();
    dbs.install(&lua).unwrap();
    let mut api = manager(HashMap::new(), HashMap::new());
    let state = Arc::get_mut(&mut api).unwrap();
    state.secret = Some("secret".into());
    state.custom_databases = dbs.custom.clone();
    let (addr, stop, task) = server(api).await;
    let all_rules = "/api/v1/databases/local%2Fdb/rules";
    let lists = "/api/v1/databases/local%2Fdb/lists";
    let list = format!("{lists}/Demo%20List");
    let rules = format!("{list}/rules");
    let auth = ["Bearer secret"];
    let request = |method, path, body| call_with_authorization(addr, method, path, body, &auth);
    let initial = json!({"rules":["domain:EXAMPLE.test:@ads,@cn", "regexp:^rx[0-9]+$", "regexp:\\bβ\\b", "ip:192.0.2.0/24", "ip:2001:db8::/126"]}).to_string();
    assert_eq!(call(addr, "GET", all_rules, "").await.0, 401);
    assert_eq!(
        request("GET", all_rules, "").await,
        (200, json!({"lists": []}))
    );
    assert_eq!(request("DELETE", all_rules, "").await.0, 405);
    assert_eq!(call(addr, "PUT", &list, &initial).await.0, 401);
    assert_eq!(request("GET", lists, "").await, (200, json!({"lists":[]})));
    assert_eq!(request("GET", &list, "").await.0, 404);
    assert_eq!(request("PUT", &list, &initial).await.0, 200);
    assert_eq!(
        request("GET", lists, "").await,
        (200, json!({"lists":["demo list"]}))
    );
    let (status, snapshot) = request("GET", &list, "").await;
    assert_eq!(status, 200);
    let exported = snapshot["rules"].as_array().unwrap();
    assert_eq!(exported.len(), 5);
    for rule in [
        "domain:example.test:@ads,@cn",
        "regexp:^rx[0-9]+$",
        "regexp:\\bβ\\b",
        "ip:192.0.2.0/24",
        "ip:2001:db8::/126",
    ] {
        assert!(exported.contains(&json!(rule)));
    }

    let invalid = r#"{"rules":["full:bad.test","ip:bad"]}"#;
    assert_eq!(request("PUT", &list, invalid).await.0, 400);
    assert_eq!(request("GET", &list, "").await.1, snapshot);
    let (a, b) = tokio::join!(
        request("POST", &rules, r#"{"rules":["full:new.test"]}"#),
        request("POST", &rules, r#"{"rules":["keyword:needle"]}"#),
    );
    assert_eq!((a.0, b.0), (200, 200));
    assert_eq!(request("DELETE", &rules, r#"{"rules":["domain:example.test:@ads","regexp:^rx[0-9]+$","ip:192.0.2.64/26","ip:2001:db8::1"]}"#).await.0, 200);
    lua.load(
        r#"
        assert(find_domain('local/db','demo list','new.test'))
        assert(find_domain('local/db','demo list','myneedle.test'))
        assert(not find_domain('local/db','demo list','rx42'))
        assert(find_domain('local/db','demo list@cn','example.test'))
        assert(not find_domain('local/db','demo list@ads','example.test'))
        assert(find_ip_v4('local/db','demo list','192.0.2.63'))
        assert(not find_ip_v4('local/db','demo list','192.0.2.64'))
        assert(find_ip_v4('local/db','demo list','192.0.2.128'))
        assert(find_ip_v6('local/db','demo list','2001:db8::'))
        assert(not find_ip_v6('local/db','demo list','2001:db8::1'))
        assert(find_ip_v6('local/db','demo list','2001:db8::2'))
    "#,
    )
    .exec()
    .unwrap();
    let copy = format!("{lists}/copy");
    let current = request("GET", &list, "").await.1;
    assert_eq!(
        call_with_authorization(addr, "PUT", &copy, r#"{"rules":[]}"#, &auth)
            .await
            .0,
        200
    );
    assert_eq!(
        request("GET", all_rules, "").await,
        (
            200,
            json!({
                "lists": [
                    {"name":"copy", "rules":[]},
                    {"name":"demo list", "rules":current["rules"]}
                ]
            })
        )
    );
    let edited = current.to_string();
    assert_eq!(
        call_with_authorization(addr, "PUT", &copy, &edited, &auth)
            .await
            .0,
        200
    );
    assert_eq!(request("DELETE", &list, "").await.0, 200);
    assert_eq!(request("GET", lists, "").await.1, json!({"lists":["copy"]}));
    for method in ["POST", "DELETE"] {
        assert_eq!(request(method, &rules, r#"{"rules":[]}"#).await.0, 404);
    }
    assert!(
        !lua.load("find_ip_v6('local/db','demo list','2001:db8::')")
            .eval::<bool>()
            .unwrap()
    );
    stop.send(true).unwrap();
    task.await.unwrap().unwrap();
    drop(lua);
    drop(dbs);
    let db = RedbDatabase::open(&cfg).unwrap();
    assert!(db.find_domain("copy", "new.test").unwrap());
    assert!(db.find_ip("copy", "192.0.2.128".parse().unwrap()).unwrap());
    assert!(!db.find_ip("copy", "192.0.2.64".parse().unwrap()).unwrap());
    assert_eq!(
        db.list_names().unwrap().into_iter().collect::<Vec<_>>(),
        ["copy"]
    );
}
