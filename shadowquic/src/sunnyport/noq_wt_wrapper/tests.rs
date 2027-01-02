use std::{fs, path::Path, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::{config::SunnyPortServerCfg, quic::QuicServer};

const SERVER_NAME: &str = "sunnyport.invalid";

fn generate_pem_pair() -> (String, String) {
    let cert = rcgen::generate_simple_self_signed(vec![SERVER_NAME.into()]).unwrap();
    let certificate = STANDARD.encode(cert.cert.der());
    let key = STANDARD.encode(cert.signing_key.serialize_der());
    (
        format!("-----BEGIN CERTIFICATE-----\n{certificate}\n-----END CERTIFICATE-----\n"),
        format!("-----BEGIN PRIVATE KEY-----\n{key}\n-----END PRIVATE KEY-----\n"),
    )
}

fn server_config_with_cert(directory: &Path, stem: &str) -> SunnyPortServerCfg {
    let (cert_pem, key_pem) = generate_pem_pair();
    let cert_path = directory.join(format!("{stem}.cert.pem"));
    let key_path = directory.join(format!("{stem}.key.pem"));
    fs::write(&cert_path, cert_pem).unwrap();
    fs::write(&key_path, key_pem).unwrap();
    SunnyPortServerCfg {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        server_name: SERVER_NAME.into(),
        alpn: vec![ALPN.into()],
        zero_rtt: true,
        cert_path,
        key_path,
        ..Default::default()
    }
}

async fn try_connect(
    server: &EndServer,
    cert_path: &Path,
) -> Result<(Connection, Connection, SocketAddr), QuicErrorRepr> {
    let addr = server.endpoint.local_addr().unwrap();
    let cfg = SunnyPortClientCfg {
        addr: addr.into(),
        server_name: SERVER_NAME.into(),
        alpn: vec![ALPN.into()],
        zero_rtt: true,
        cert_path: Some(cert_path.into()),
        ..Default::default()
    };
    #[allow(deprecated)]
    let client = EndClient::new(&cfg).await.unwrap();
    let client_addr = client.0.local_addr().unwrap();
    let client_fut = client.connect(addr, &cfg.server_name);
    let accept_fut = server.accept();
    tokio::pin!(client_fut);
    tokio::pin!(accept_fut);
    match tokio::select! {
        res = &mut client_fut => Either::Left(res),
        res = &mut accept_fut => Either::Right(res),
    } {
        Either::Left(Ok(client_conn)) => {
            let server_conn = accept_fut.await?;
            Ok((client_conn, server_conn, client_addr))
        }
        Either::Left(Err(err)) => Err(err),
        Either::Right(Ok(server_conn)) => {
            let client_conn = client_fut.await?;
            Ok((client_conn, server_conn, client_addr))
        }
        Either::Right(Err(err)) => Err(err),
    }
}

enum Either<L, R> {
    Left(L),
    Right(R),
}

async fn wait_for_cert_reload(server: &EndServer, cert_path: &Path) -> (Connection, Connection) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok((client, accepted, _)) = try_connect(server, cert_path).await {
            return (client, accepted);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for certificate auto-reload"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn connect(server: &EndServer, cert_path: &Path) -> (Connection, Connection, SocketAddr) {
    let addr = server.endpoint.local_addr().unwrap();
    let cfg = SunnyPortClientCfg {
        addr: addr.into(),
        server_name: SERVER_NAME.into(),
        alpn: vec![ALPN.into()],
        zero_rtt: true,
        cert_path: Some(cert_path.into()),
        ..Default::default()
    };
    #[allow(deprecated)]
    let client = EndClient::new(&cfg).await.unwrap();
    let (client_conn, server_conn) =
        tokio::join!(client.connect(addr, &cfg.server_name), server.accept());
    (
        client_conn.unwrap(),
        server_conn.unwrap(),
        client.0.local_addr().unwrap(),
    )
}

#[tokio::test]
async fn exchanges_streams_and_datagrams_over_single_path_webtransport() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let cfg = server_config_with_cert(dir.path(), "initial");
        let endpoint = EndServer::new(&cfg).await.unwrap();
        let (client, server, client_addr) = connect(&endpoint, &cfg.cert_path).await;
        let server_addr = endpoint.endpoint.local_addr().unwrap();

        assert!(!client.0.is_multipath_enabled());
        assert!(!server.0.is_multipath_enabled());
        assert!(client.add_path(client_addr, server_addr).await.is_err());
        assert_eq!(client.remote_address(), server_addr);
        assert_eq!(server.remote_address().port(), client_addr.port());
        assert_eq!(server.peer_id(), server.clone().peer_id());
        assert_ne!(client.peer_id(), server.peer_id());
        assert_eq!(
            server.0.request().unwrap().url.host_str(),
            Some(SERVER_NAME)
        );

        let (mut send, mut recv, client_id) = client.open_bi().await.unwrap();
        send.write_all(b"ping").await.unwrap();
        send.shutdown().await.unwrap();
        let (mut send, mut server_recv, server_id) = server.accept_bi().await.unwrap();
        assert_eq!(client_id, server_id);
        let mut data = Vec::new();
        AsyncReadExt::read_to_end(&mut server_recv, &mut data)
            .await
            .unwrap();
        assert_eq!(data, b"ping");
        send.write_all(b"pong").await.unwrap();
        send.shutdown().await.unwrap();
        data.clear();
        AsyncReadExt::read_to_end(&mut recv, &mut data)
            .await
            .unwrap();
        assert_eq!(data, b"pong");
        assert_ne!(client.open_bi().await.unwrap().2, client_id);

        let (mut send, server_id) = server.open_uni().await.unwrap();
        send.write_all(b"notice").await.unwrap();
        send.shutdown().await.unwrap();
        let (mut recv, client_id) = client.accept_uni().await.unwrap();
        assert_eq!(client_id, server_id);
        data.clear();
        AsyncReadExt::read_to_end(&mut recv, &mut data)
            .await
            .unwrap();
        assert_eq!(data, b"notice");

        let datagram = Bytes::from_static(b"datagram");
        client.send_datagram(datagram.clone()).await.unwrap();
        assert_eq!(server.read_datagram().await.unwrap(), datagram);
        client.close(u64::MAX, b"\xff");
        assert!(server.read_datagram().await.is_err());
        client.0.closed().await;
        assert!(client.close_reason().is_some());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_server_alpn_without_http3() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = server_config_with_cert(dir.path(), "initial");
    cfg.alpn = vec!["raw-quic".into()];
    assert!(matches!(
        EndServer::new(&cfg).await,
        Err(SError::InvalidConfig(_))
    ));
}

#[tokio::test]
async fn updates_server_certificate_without_rebinding() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let dir = tempfile::tempdir().unwrap();
        let initial = server_config_with_cert(dir.path(), "initial");
        let endpoint = EndServer::new(&initial).await.unwrap();
        let (client, server, _) = connect(&endpoint, &initial.cert_path).await;

        let updated = server_config_with_cert(dir.path(), "updated");
        let mut invalid = updated.clone();
        invalid.key_path.clone_from(&initial.key_path);
        assert!(matches!(
            endpoint.update_config(&invalid).await,
            Err(SError::RustlsError(_))
        ));
        let _ = connect(&endpoint, &initial.cert_path).await;

        endpoint.update_config(&updated).await.unwrap();
        let (new_client, _, _) = connect(&endpoint, &updated.cert_path).await;
        assert_eq!(client.remote_address(), new_client.remote_address());
        let datagram = Bytes::from_static(b"still connected");
        client.send_datagram(datagram.clone()).await.unwrap();
        assert_eq!(server.read_datagram().await.unwrap(), datagram);

        let mut updated = updated;
        updated.bind_addr = "127.0.0.1:443".parse().unwrap();
        assert!(matches!(
            endpoint.update_config(&updated).await,
            Err(SError::InvalidConfig(_))
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn closed_listener_returns_endpoint_closed() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = server_config_with_cert(dir.path(), "initial");
    let server = EndServer::new(&cfg).await.unwrap();
    server.endpoint.close(0u8.into(), b"shutdown");
    assert!(matches!(
        server.accept().await,
        Err(QuicErrorRepr::QuicEndpointClosed)
    ));
}

#[tokio::test]
async fn auto_reloads_certificate_on_in_place_and_atomic_updates() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let dir = tempfile::tempdir().unwrap();
        let cfg = server_config_with_cert(dir.path(), "live");
        let initial_trust = dir.path().join("trust-initial.pem");
        fs::copy(&cfg.cert_path, &initial_trust).unwrap();

        let endpoint = EndServer::new(&cfg).await.unwrap();
        let (existing_client, existing_server, _) = connect(&endpoint, &initial_trust).await;

        // Writing only a new cert (mismatched with the old key) must keep serving the old cert.
        let (second_cert, second_key) = generate_pem_pair();
        let second_trust = dir.path().join("trust-second.pem");
        fs::write(&second_trust, &second_cert).unwrap();
        fs::write(&cfg.cert_path, &second_cert).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = connect(&endpoint, &initial_trust).await;

        // Once the matching key is written in place, auto-reload activates the new pair.
        fs::write(&cfg.key_path, &second_key).unwrap();
        let _ = wait_for_cert_reload(&endpoint, &second_trust).await;

        // Atomic rename replacement (e.g. certbot/acme) must also trigger auto-reload.
        let (third_cert, third_key) = generate_pem_pair();
        let third_trust = dir.path().join("trust-third.pem");
        fs::write(&third_trust, &third_cert).unwrap();
        let tmp_cert = dir.path().join("live.cert.pem.tmp");
        let tmp_key = dir.path().join("live.key.pem.tmp");
        fs::write(&tmp_cert, &third_cert).unwrap();
        fs::write(&tmp_key, &third_key).unwrap();
        fs::rename(&tmp_cert, &cfg.cert_path).unwrap();
        fs::rename(&tmp_key, &cfg.key_path).unwrap();
        let _ = wait_for_cert_reload(&endpoint, &third_trust).await;

        // Existing sessions stay connected across certificate reloads.
        let datagram = Bytes::from_static(b"still connected");
        existing_client
            .send_datagram(datagram.clone())
            .await
            .unwrap();
        assert_eq!(existing_server.read_datagram().await.unwrap(), datagram);
    })
    .await
    .unwrap();
}
