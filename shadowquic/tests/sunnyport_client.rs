#![cfg(feature = "sunnyquic-noq")]

use std::{fs, net::UdpSocket, sync::Arc, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use shadowquic::{
    config::SunnyPortClientCfg,
    dns::ResolverManager,
    error::SError,
    quic::{QuicClient, QuicConnection, QuicErrorRepr},
    sunnyport::{EndClient, outbound::SunnyPortClient},
};
use web_transport_noq::ServerBuilder;

#[tokio::test]
async fn connects_to_supplied_address_with_webtransport() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let server_name = "sunnyport.invalid";
        let cert = rcgen::generate_simple_self_signed(vec![server_name.into()]).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let cert_path = temp.path().join("server.pem");
        let certificate = STANDARD.encode(cert.cert.der());
        fs::write(
            &cert_path,
            format!("-----BEGIN CERTIFICATE-----\n{certificate}\n-----END CERTIFICATE-----\n"),
        )
        .unwrap();
        let mut server = ServerBuilder::new()
            .with_addr("127.0.0.1:0".parse().unwrap())
            .with_certificate(vec![cert.cert.into()], cert.signing_key.into())
            .unwrap();
        let addr = server.local_addr().unwrap();

        let outbound = SunnyPortClient::new(
            SunnyPortClientCfg {
                addr: addr.into(),
                server_name: server_name.into(),
                cert_path: Some(cert_path),
                ..Default::default()
            },
            Arc::new(ResolverManager::new()),
        );
        let client = outbound.init_endpoint().await.unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let local_addr = socket.local_addr().unwrap();
        socket.set_nonblocking(true).unwrap();
        client.rebind(socket).unwrap();

        let (connection, session) = tokio::join!(client.connect(addr, server_name), async {
            let request = server.accept().await.unwrap();
            let url = &request.connect().url;
            assert_eq!(url.host_str(), Some(server_name));
            assert_eq!(url.port_or_known_default(), Some(addr.port()));
            request.ok().await.unwrap()
        });
        let connection = connection.unwrap();
        assert_eq!(connection.remote_address(), addr);
        assert_eq!(connection.peer_id(), connection.clone().peer_id());
        assert_eq!(
            session
                .path(noq::PathId::ZERO)
                .unwrap()
                .remote_address()
                .unwrap(),
            local_addr
        );

        let (mut send, _, id) = connection.open_bi().await.unwrap();
        send.write_all(b"ping").await.unwrap();
        let (_, mut recv) = session.accept_bi().await.unwrap();
        assert_eq!(id, u64::from(recv.quic_id()));
        let mut buf = [0; 4];
        tokio::io::AsyncReadExt::read_exact(&mut recv, &mut buf)
            .await
            .unwrap();
        assert_eq!(&buf, b"ping");

        let datagram = Bytes::from_static(b"datagram");
        connection.send_datagram(datagram.clone()).await.unwrap();
        assert_eq!(session.read_datagram().await.unwrap(), datagram);
        session.send_datagram(datagram.clone()).unwrap();
        assert_eq!(connection.read_datagram().await.unwrap(), datagram);
        connection.close(0, b"\xff");
        assert!(session.read_datagram().await.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejects_missing_socket_factory_and_invalid_server_name() {
    let cfg = SunnyPortClientCfg::default();
    let result = EndClient::new_with_socket_factories(&cfg, &[]).await;
    assert!(matches!(result, Err(SError::InvalidConfig(_))));

    #[allow(deprecated)]
    let client = EndClient::new(&cfg).await.unwrap();
    let result = client.connect("127.0.0.1:443".parse().unwrap(), "").await;
    assert!(matches!(result, Err(QuicErrorRepr::QuicConnect(_))));
}
