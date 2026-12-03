use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use super::{DurationMs, deserialize_bps};
use crate::config::{
    AuthUser, CipherSuitePreference, CongestionControl, HasCipherSuitePreference, SocketOpt,
    default_alpn, default_blackhole_detection, default_blackhole_threshold,
    default_brutal_ack_compensate, default_brutal_bandwidth, default_brutal_cwnd_gain,
    default_brutal_min_ack_rate, default_brutal_min_sample_count, default_brutal_min_window,
    default_congestion_control, default_gso, default_half_close_timeout,
    default_inbound_max_streams, default_initial_mtu, default_keep_alive_interval, default_min_mtu,
    default_mtu_discovery, default_outbound_max_streams, default_over_stream,
    default_port_hopping_enable, default_port_hopping_interval, default_port_hopping_jitter,
    default_store_flush_interval, default_stream_receive_window, default_zero_rtt,
};

pub fn default_rate_limit() -> u64 {
    u64::MAX
}

/// Configuration of shadowquic inbound
///
/// Example:
/// ```yaml
/// tag: proxy
/// type: shadowquic
/// bind-addr: "0.0.0.0:1443"
/// users:
///   - username: "zhangsan"
///     password: "12345678"
/// jls-upstream:
///   addr: "echo.free.beeceptor.com:443" # domain/ip + port, domain must be the same as client.
///   rate-limit: 1000000 # Limiting forwarding rate in unit of bps. optional, default is disabled
/// server-name: "echo.free.beeceptor.com" # must be the same as client
/// alpn: ["h3"]
/// congestion-control: bbr
/// zero-rtt: true
/// ```
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ShadowQuicServerCfg {
    /// Required label for this endpoint.
    pub tag: String,
    /// Outbound this inbound prefers, stamped on every accepted request as
    /// `UserContext::preferred_outbound`. A router script may honor or override
    /// it; without a router it selects the outbound, and unset falls back to the
    /// global default.
    #[serde(default)]
    pub default_outbound: Option<String>,
    /// Binding address. e.g. `0.0.0.0:443`, `[::1]:443`
    pub bind_addr: SocketAddr,
    /// Users for client authentication
    pub users: Vec<AuthUser>,
    /// Server name used to check client. Must be the same as client
    /// If empty, server name will be parsed from jls_upstream
    /// If not available, server name check will be skipped
    pub server_name: Option<String>,
    /// Jls upstream, camouflage server, must be address with port. e.g.: `codepn.io:443`,`google.com:443`,`127.0.0.1:443`
    pub jls_upstream: JlsUpstream,
    /// Alpn of tls. Default is `["h3"]`, must have common element with client
    #[serde(default = "default_alpn")]
    pub alpn: Vec<String>,
    /// 0-RTT handshake.
    /// Set to true to enable zero rtt.
    /// Enabled by default
    #[serde(default = "default_zero_rtt")]
    pub zero_rtt: bool,
    /// Congestion control, default to "bbr", supported: "bbr", "new-reno", "cubic"
    #[serde(default = "default_congestion_control")]
    pub congestion_control: CongestionControl,
    /// Initial mtu, must be larger than min mtu, at least to be 1200.
    /// 1400 is recommended for high packet loss network. default to be 1300
    #[serde(default = "default_initial_mtu")]
    pub initial_mtu: u16,
    /// Minimum mtu, must be smaller than initial mtu, at least to be 1200.
    /// 1400 is recommended for high packet loss network. default to be 1290
    #[serde(default = "default_min_mtu")]
    pub min_mtu: u16,
    /// Enable QUIC Generic Segmentation Offload (GSO).
    /// Controls [`quinn::TransportConfig::enable_segmentation_offload`]. When supported, GSO reduces
    /// CPU usage for bulk sends; unsupported environments may see transient startup packet loss.
    /// Enabled by default
    #[serde(default = "default_gso")]
    pub gso: bool,
    /// Enable auto MTU discovery, default to true
    /// For stable udp network, it's better to disable it and set a proper initial mtu
    #[serde(default = "default_mtu_discovery")]
    pub mtu_discovery: bool,
    /// Enable MTU black-hole detection. When enabled, the current MTU is reset to `min_mtu` once
    /// a black hole is detected (standard PLPMTUD behavior). When disabled (default), the
    /// previously discovered MTU is kept after a black hole is detected.
    /// Controls quinn-jls `MtuDiscoveryConfig::blackhole_reset_mtu`.
    /// Only takes effect when `mtu_discovery` is enabled.
    ///
    /// In high packet loss network, it's better to disable black hole detection to avoid unnecessary mtu reset.
    #[serde(default = "default_blackhole_detection")]
    pub blackhole_detection: bool,
    /// Maximum suspicious packet loss bursts tolerated before detecting an MTU black hole.
    /// Defaults to 15; 0 triggers detection on the first suspicious burst.
    /// Only takes effect when `mtu_discovery` is enabled.
    #[serde(default = "default_blackhole_threshold")]
    pub blackhole_threshold: usize,
    /// Path of a YAML file persisting users and their traffic statistics.
    /// Loaded and merged with `users` at startup; written on every user
    /// change via API, periodically and on graceful shutdown.
    /// Optional, persistence is disabled when omitted.
    /// ```yaml
    /// user-store: "users.yaml"
    /// ```
    #[serde(default)]
    pub user_store: Option<std::path::PathBuf>,
    /// Interval in seconds for periodically flushing users and traffic
    /// statistics to the `user-store` file. Default is 60, set to 0 to
    /// disable periodic flushing (only API changes and shutdown persist).
    /// Only takes effect when `user-store` is set.
    #[serde(default = "default_store_flush_interval")]
    pub store_flush_interval: u64,

    /// Streams the peer may hold open concurrently. Each proxied request and
    /// each UDP association holds one for its whole lifetime, so this is also
    /// the ceiling on concurrent sessions over a single connection; a peer that
    /// reaches it waits in `open_bi` until this side frees a stream. Worst-case
    /// buffering is this multiplied by `stream-receive-window`. Default 1000.
    #[serde(default = "default_inbound_max_streams")]
    pub max_concurrent_bidi_streams: u32,

    /// Unidirectional streams the peer may hold open concurrently. With
    /// `over-stream` on, this side's UDP replies travel over these. Default 1000.
    #[serde(default = "default_inbound_max_streams")]
    pub max_concurrent_uni_streams: u32,

    /// Bytes the peer may have in flight on one stream, and therefore the most
    /// this side can be made to buffer for it. The default is a 400 Mbit/s
    /// bandwidth-delay product over a 100 ms path. Default 5000000.
    #[serde(default = "default_stream_receive_window")]
    pub stream_receive_window: u64,

    /// Bytes the peer may have in flight across every stream at once. Left out,
    /// the transport's own default is kept, which is unlimited — so the only
    /// bound on buffering is `max-concurrent-bidi-streams` multiplied by
    /// `stream-receive-window`. Setting it caps that independently of the
    /// stream count.
    #[serde(default)]
    pub receive_window: Option<u64>,

    /// Bytes this side may have in flight before it stalls waiting for
    /// acknowledgement. Default 40000000.
    #[serde(default = "crate::config::default_inbound_send_window")]
    pub send_window: Option<u64>,
}

/// Jls upstream configuration
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "kebab-case")]
pub struct JlsUpstream {
    /// Jls upstream address, e.g. `codepn.io:443`, `google.com:443`, `127.0.0.1:443`
    pub addr: String,
    /// Maximum rate for JLS forwarding in unit of bps, default is disabled.
    #[serde(default = "default_rate_limit")]
    pub rate_limit: u64,
}

impl Default for JlsUpstream {
    fn default() -> Self {
        Self {
            addr: String::new(),
            rate_limit: u64::MAX,
        }
    }
}
impl Default for ShadowQuicServerCfg {
    fn default() -> Self {
        Self {
            tag: String::new(),
            default_outbound: None,
            bind_addr: "127.0.0.1:443".parse().unwrap(),
            users: Default::default(),
            jls_upstream: Default::default(),
            alpn: Default::default(),
            zero_rtt: Default::default(),
            congestion_control: Default::default(),
            initial_mtu: default_initial_mtu(),
            min_mtu: default_min_mtu(),
            server_name: None,
            gso: default_gso(),
            mtu_discovery: default_mtu_discovery(),
            blackhole_detection: default_blackhole_detection(),
            blackhole_threshold: default_blackhole_threshold(),
            user_store: None,
            store_flush_interval: default_store_flush_interval(),
            max_concurrent_bidi_streams: crate::config::default_inbound_max_streams(),
            max_concurrent_uni_streams: crate::config::default_inbound_max_streams(),
            stream_receive_window: crate::config::default_stream_receive_window(),
            receive_window: None,
            send_window: crate::config::default_inbound_send_window(),
        }
    }
}

impl Default for ShadowQuicClientCfg {
    fn default() -> Self {
        Self {
            half_close_timeout: crate::config::default_half_close_timeout(),
            max_concurrent_bidi_streams: crate::config::default_outbound_max_streams(),
            max_concurrent_uni_streams: crate::config::default_outbound_max_streams(),
            stream_receive_window: crate::config::default_stream_receive_window(),
            receive_window: None,
            send_window: None,
            #[cfg(feature = "dns-server")]
            dns: None,
            #[cfg(feature = "dns-server")]
            addr_resolver: None,
            tag: String::new(),
            password: Default::default(),
            username: Default::default(),
            addr: Default::default(),
            server_name: Default::default(),
            alpn: Default::default(),
            initial_mtu: default_initial_mtu(),
            congestion_control: Default::default(),
            zero_rtt: Default::default(),
            over_stream: Default::default(),
            min_mtu: default_min_mtu(),
            keep_alive_interval: default_keep_alive_interval(),
            gso: default_gso(),
            mtu_discovery: default_mtu_discovery(),
            blackhole_detection: default_blackhole_detection(),
            blackhole_threshold: default_blackhole_threshold(),
            cipher_suite_preference: None,
            socket_opt: Default::default(),
            protect_path: Default::default(),
            port_hopping: Default::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, rename_all = "kebab-case", deny_unknown_fields)]
pub struct BrutalParams {
    #[serde(deserialize_with = "deserialize_bps")]
    pub bandwidth: u64,
    pub min_window: u64,
    pub cwnd_gain: f64,
    pub min_ack_rate: f64,
    pub min_sample_count: u64,
    pub ack_compensate: bool,
}

impl Default for BrutalParams {
    fn default() -> Self {
        Self {
            bandwidth: default_brutal_bandwidth(),
            min_window: default_brutal_min_window(),
            cwnd_gain: default_brutal_cwnd_gain(),
            min_ack_rate: default_brutal_min_ack_rate(),
            min_sample_count: default_brutal_min_sample_count(),
            ack_compensate: default_brutal_ack_compensate(),
        }
    }
}

/// Shadowquic outbound configuration
///
/// example:
/// ```yaml
/// tag: proxy
/// type: shadowquic
/// addr: "12.34.56.7:1089" # or "[12:ff::ff]:1089" for dualstack
/// password: "12345678"
/// username: "87654321"
/// server-name: "echo.free.beeceptor.com" # must be the same as jls_upstream in server
/// alpn: ["h3"]
/// initial-mtu: 1400
/// congestion-control: bbr
/// zero-rtt: true
/// over-stream: false  # true for udp over stream, false for udp over datagram
/// ```
#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ShadowQuicClientCfg {
    /// Required label for this endpoint.
    pub tag: String,
    /// username, must be the same as the server
    pub username: String,
    /// password, must be the same as the server
    pub password: String,
    /// Shadowquic server address. example: `127.0.0.0.1:443`, `www.server.com:443`, `[ff::f1]:4443`
    pub addr: String,
    /// Server name, must be the same as the server jls_upstream
    /// domain name
    pub server_name: String,
    /// Alpn of tls, default is \["h3"\], must have common element with server
    #[serde(default = "default_alpn")]
    pub alpn: Vec<String>,
    /// Initial mtu, must be larger than min mtu, at least to be 1200.
    /// 1400 is recommended for high packet loss network. default to be 1300
    #[serde(default = "default_initial_mtu")]
    pub initial_mtu: u16,
    /// Congestion control, default to "bbr", supported: "bbr", "new-reno", "cubic"
    #[serde(default = "default_congestion_control")]
    pub congestion_control: CongestionControl,
    /// Set to true to enable zero rtt, default to true
    #[serde(default = "default_zero_rtt")]
    pub zero_rtt: bool,
    /// Transfer udp over stream or over datagram.
    /// If true, use quic stream to send UDP, otherwise use quic datagram
    /// extension, similar to native UDP in TUIC
    ///
    /// ### Proxy HTTP3
    /// To proxy HTTP3 traffic, recommend to disable over-stream and blackhole-detection.
    ///
    /// Over-stream will retransmit lost packets conflicting shadowquic's inner congestion controller. This is famous [*TCP in TCP*(TCP meltdown)
    /// ](https://web.archive.org/web/20230228035749/http://sites.inka.de/%7EW1011/devel/tcp-tcp.html) problem.
    ///
    /// Over-stream also breaks HTTP3's mtu discovery leading to probe wrong MTU.
    #[serde(default = "default_over_stream")]
    pub over_stream: bool,
    #[serde(default = "default_min_mtu")]
    /// Minimum mtu, must be smaller than initial mtu, at least to be 1200.
    /// 1400 is recommended for high packet loss network. default to be 1290
    pub min_mtu: u16,
    /// Keep alive interval in milliseconds
    /// 0 means disable keep alive, should be smaller than 30_000(idle time).
    /// Disabled by default.
    #[serde(default = "default_keep_alive_interval")]
    pub keep_alive_interval: DurationMs,

    /// Enable QUIC Generic Segmentation Offload (GSO).
    /// Controls [`quinn::TransportConfig::enable_segmentation_offload`]. When supported, GSO reduces
    /// CPU usage for bulk sends; unsupported environments may see transient startup packet loss.
    /// Enabled by default
    #[serde(default = "default_gso")]
    pub gso: bool,
    /// Enable auto MTU discovery, default to true
    /// For stable udp network, it's better to disable it and set a proper initial mtu
    #[serde(default = "default_mtu_discovery")]
    pub mtu_discovery: bool,
    /// Enable MTU black-hole detection. When enabled, the current MTU is reset to `min_mtu` once
    /// a black hole is detected (standard PLPMTUD behavior). When disabled (default), the
    /// previously discovered MTU is kept after a black hole is detected.
    /// Controls quinn-jls `MtuDiscoveryConfig::blackhole_reset_mtu`.
    /// Only takes effect when `mtu_discovery` is enabled.
    ///
    /// In high packet loss network, it's better to disable black hole detection to avoid unnecessary mtu reset.
    #[serde(default = "default_blackhole_detection")]
    pub blackhole_detection: bool,
    /// Maximum suspicious packet loss bursts tolerated before detecting an MTU black hole.
    /// Defaults to 15; 0 triggers detection on the first suspicious burst.
    /// Only takes effect when `mtu_discovery` is enabled.
    #[serde(default = "default_blackhole_threshold")]
    pub blackhole_threshold: usize,

    /// Inactivity timeout after either TCP source reaches EOF, in milliseconds.
    /// Defaults to 60 seconds. Zero disables the timeout.
    #[serde(default = "default_half_close_timeout")]
    pub half_close_timeout: u64,

    /// Streams the peer may hold open concurrently. Each proxied request and
    /// each UDP association holds one for its whole lifetime, so this is also
    /// the ceiling on concurrent sessions over a single connection; a peer that
    /// reaches it waits in `open_bi` until this side frees a stream. Worst-case
    /// buffering is this multiplied by `stream-receive-window`. Default 500.
    #[serde(default = "default_outbound_max_streams")]
    pub max_concurrent_bidi_streams: u32,

    /// Unidirectional streams the peer may hold open concurrently. With
    /// `over-stream` on, the peer's UDP replies travel over these. Default 500.
    #[serde(default = "default_outbound_max_streams")]
    pub max_concurrent_uni_streams: u32,

    /// Bytes the peer may have in flight on one stream, and therefore the most
    /// this side can be made to buffer for it. The default is a 400 Mbit/s
    /// bandwidth-delay product over a 100 ms path. Default 5000000.
    #[serde(default = "default_stream_receive_window")]
    pub stream_receive_window: u64,

    /// Bytes the peer may have in flight across every stream at once. Left out,
    /// the transport's own default is kept, which is unlimited — so the only
    /// bound on buffering is `max-concurrent-bidi-streams` multiplied by
    /// `stream-receive-window`. Setting it caps that independently of the
    /// stream count.
    #[serde(default)]
    pub receive_window: Option<u64>,

    /// Bytes this side may have in flight before it stalls waiting for
    /// acknowledgement. Left out, the transport's own default is kept.
    #[serde(default)]
    pub send_window: Option<u64>,
    /// DNS service used to resolve destination domains after routing.
    #[cfg(feature = "dns-server")]
    pub dns: Option<String>,
    /// Used for server addr resolving.
    #[cfg(feature = "dns-server")]
    pub addr_resolver: Option<String>,

    /// Optional TLS 1.3 cipher suite preference.
    /// If unset, use the crypto provider's default preference order.
    #[serde(default)]
    pub cipher_suite_preference: Option<Vec<CipherSuitePreference>>,

    /// Android Only. the unix socket path for protecting android socket
    #[serde(default)]
    pub protect_path: Option<std::path::PathBuf>,

    /// Socket options like bind interface and fwmark
    #[serde(flatten)]
    pub socket_opt: SocketOpt,
    /// Change client outgoing port randomly.
    ///
    /// ```yaml
    /// port-hopping:
    ///   enable: false
    ///   interval: 50s
    ///   interval-jitter: 30s # port change randomly in `[50s, 80s]`
    /// ```
    #[serde(default)]
    pub port_hopping: PortHoppingCfg,
}

/// Port Hopping interval is random sampled from interval [interval,interval + interval_jitter]
/// The port is randomly chosen.
#[derive(Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct PortHoppingCfg {
    #[serde(default = "default_port_hopping_enable")]
    pub enable: bool,
    /// The port hopping interval
    #[serde(default = "default_port_hopping_interval")]
    pub interval: DurationMs<1000>,
    /// Nonzero value makes port hopping nonperiodic and harder
    /// to be detected.
    #[serde(default = "default_port_hopping_jitter")]
    pub interval_jitter: DurationMs,
}

impl HasCipherSuitePreference for ShadowQuicClientCfg {
    fn has_cipher_suite_preference(&self) -> bool {
        self.cipher_suite_preference
            .as_ref()
            .is_some_and(|preferences| !preferences.is_empty())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &str = "tag: client\naddr: localhost:443\nusername: user\npassword: pass\nserver-name: localhost\n";
    const SERVER: &str =
        "tag: server\nbind-addr: 127.0.0.1:443\nusers: []\njls-upstream:\n  addr: localhost:443\n";

    #[test]
    fn port_hopping_deserializes_millisecond_intervals() {
        let yaml = format!(
            "{CLIENT}port-hopping:\n  enable: true\n  interval: {}\n  interval-jitter: 0\n",
            u64::MAX
        );
        let client: ShadowQuicClientCfg = serde_saphyr::from_str(&yaml).unwrap();
        assert!(client.port_hopping.enable);
        assert_eq!(*client.port_hopping.interval, u64::MAX);
        assert_eq!(*client.port_hopping.interval_jitter, 0);
    }

    #[test]
    fn blackhole_threshold_defaults_and_parses_on_client_and_server() {
        assert_eq!(ShadowQuicClientCfg::default().blackhole_threshold, 15);
        assert_eq!(ShadowQuicServerCfg::default().blackhole_threshold, 15);

        for (field, expected) in [
            ("", 15),
            ("blackhole-threshold: 0\n", 0),
            ("blackhole-threshold: 12\n", 12),
        ] {
            let client: ShadowQuicClientCfg =
                serde_saphyr::from_str(&format!("{CLIENT}{field}")).unwrap();
            let server: ShadowQuicServerCfg =
                serde_saphyr::from_str(&format!("{SERVER}{field}")).unwrap();
            assert_eq!(client.blackhole_threshold, expected);
            assert_eq!(server.blackhole_threshold, expected);
        }
    }

    #[test]
    fn blackhole_threshold_rejects_invalid_values_on_client_and_server() {
        for value in ["-1", "1.5", "true", "invalid", "null"] {
            let field = format!("blackhole-threshold: {value}\n");
            assert!(
                serde_saphyr::from_str::<ShadowQuicClientCfg>(&format!("{CLIENT}{field}")).is_err(),
                "client accepted {value}"
            );
            assert!(
                serde_saphyr::from_str::<ShadowQuicServerCfg>(&format!("{SERVER}{field}")).is_err(),
                "server accepted {value}"
            );
        }
    }
}
