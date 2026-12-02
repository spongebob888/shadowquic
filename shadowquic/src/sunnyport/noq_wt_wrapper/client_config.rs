use std::{sync::Arc, time::Duration};

use noq::{ClientConfig, TransportConfig, crypto::rustls::QuicClientConfig};
use rustls::{
    RootCertStore,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, pem::PemObject},
};

use crate::{
    config::{
        CipherSuitePreference, SunnyPortClientCfg, maybe_warn_cipher_suite_on_weak_arch,
        normalize_cipher_suite_preference,
    },
    error::{SError, SResult},
    quic::MAX_DATAGRAM_WINDOW,
};

use super::{
    crypto_provider,
    transport::{configure_congestion_control, mtu_discovery, var_int},
    webtransport_alpn,
};

pub(super) fn gen_client_config(cfg: &SunnyPortClientCfg) -> SResult<ClientConfig> {
    let alpn = webtransport_alpn(&cfg.alpn)?;

    maybe_warn_cipher_suite_on_weak_arch(cfg);
    let mut root_store = RootCertStore::empty();
    root_store.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if let Some(path) = &cfg.cert_path {
        let certs = CertificateDer::pem_file_iter(path)
            .map_err(|err| SError::RustlsError(format!("{}: {err}", path.display())))?;
        root_store.add_parsable_certificates(certs.filter_map(Result::ok));
    }

    let provider = if let Some(preference) = &cfg.cipher_suite_preference {
        let mut provider = crypto_provider::default_provider();
        provider.cipher_suites = normalize_cipher_suite_preference(preference)
            .iter()
            .map(to_rustls_cipher_suite)
            .collect();
        Arc::new(provider)
    } else {
        CryptoProvider::get_default()
            .cloned()
            .unwrap_or_else(|| Arc::new(crypto_provider::default_provider()))
    };

    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|err| SError::RustlsError(err.to_string()))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    tls.alpn_protocols = alpn;
    tls.enable_early_data = cfg.zero_rtt;
    let crypto =
        QuicClientConfig::try_from(tls).map_err(|err| SError::RustlsError(err.to_string()))?;

    let keep_alive_ms: u64 = cfg.keep_alive_interval.clone().into();
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(cfg.max_concurrent_bidi_streams.into())
        .max_concurrent_uni_streams(cfg.max_concurrent_uni_streams.into())
        .mtu_discovery_config(mtu_discovery(cfg.mtu_discovery))
        .min_mtu(cfg.min_mtu)
        .enable_segmentation_offload(cfg.gso)
        .initial_mtu(cfg.initial_mtu)
        .stream_receive_window(var_int(cfg.stream_receive_window))
        .datagram_receive_buffer_size(Some(MAX_DATAGRAM_WINDOW as usize))
        .keep_alive_interval((keep_alive_ms > 0).then(|| Duration::from_millis(keep_alive_ms)))
        .max_concurrent_multipath_paths(0);
    if let Some(window) = cfg.receive_window {
        transport.receive_window(var_int(window));
    }
    if let Some(window) = cfg.send_window {
        transport.send_window(window);
    }

    configure_congestion_control(&mut transport, &cfg.congestion_control);

    let mut config = ClientConfig::new(Arc::new(crypto));
    config.transport_config(Arc::new(transport));
    Ok(config)
}

fn to_rustls_cipher_suite(suite: &CipherSuitePreference) -> rustls::SupportedCipherSuite {
    use crypto_provider::cipher_suite::*;
    match suite {
        CipherSuitePreference::Chacha20Poly1305 => TLS13_CHACHA20_POLY1305_SHA256,
        CipherSuitePreference::Aes128Gcm => TLS13_AES_128_GCM_SHA256,
        CipherSuitePreference::Aes256Gcm => TLS13_AES_256_GCM_SHA384,
    }
}
