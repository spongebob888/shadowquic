use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

use super::{DurationMs, deserialize_bps};
use crate::config::{
    AuthUser, CipherSuitePreference, CongestionControl, DnsStrategy, HasCipherSuitePreference,
    SocketOpt, default_alpn, default_blackhole_detection, default_blackhole_threshold,
    default_brutal_ack_compensate, default_brutal_bandwidth, default_brutal_cwnd_gain,
    default_brutal_min_ack_rate, default_brutal_min_sample_count, default_brutal_min_window,
    default_congestion_control, default_gso, default_half_close_timeout,
    default_inbound_max_streams, default_initial_mtu, default_keep_alive_interval, default_min_mtu,
    default_mtu_discovery, default_outbound_max_streams, default_over_stream,
    default_port_hopping_enable, default_port_hopping_interval, default_port_hopping_jitter,
    default_store_flush_interval, default_stream_receive_window, default_zero_rtt,
};
use crate::msgs::socks5::SocksAddr;

pub fn default_rate_limit() -> u64 {
    u64::MAX
}

pub fn default_fec_enable() -> bool {
    true
}

pub fn default_fec_n() -> u8 {
    255
}

pub fn default_fec_k() -> u8 {
    233
}

pub fn default_fec_flush_timeout() -> DurationMs {
    10.into()
}

/// QUIC-layer Reed-Solomon FEC configuration for ShadowQUIC.
///
/// `tx` configures this endpoint's outgoing FEC direction and `rx` configures
/// this endpoint's incoming FEC direction. Enabling/disabling and `initial`
/// (predetermined 1-RTT activation vs. application-level negotiation) are
/// independent for `tx` and `rx`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct FecCfg {
    /// Outgoing FEC parameters for this endpoint.
    #[serde(default)]
    pub tx: Option<FecDirectionCfg>,
    /// Incoming FEC parameters for this endpoint.
    #[serde(default)]
    pub rx: Option<FecDirectionCfg>,
}

impl FecCfg {
    pub fn validate(&self) -> Result<(), crate::error::SError> {
        if let Some(tx) = &self.tx {
            tx.validate()?;
        }
        if let Some(rx) = &self.rx {
            rx.validate()?;
        }
        Ok(())
    }

    /// Returns `true` when at least one direction is enabled and uses application-level
    /// negotiation (`initial == false`).
    pub fn needs_client_negotiation(&self) -> bool {
        self.tx.is_some_and(|d| d.needs_negotiation())
            || self.rx.is_some_and(|d| d.needs_negotiation())
    }

    /// Build a client-perspective [`crate::msgs::squic::FECParameter`] from a client [`FecCfg`].
    pub fn to_client_fec_parameter(&self) -> crate::msgs::squic::FECParameter {
        let (tx_n, tx_k, tx_adaptive, tx_flush_timeout) = self
            .tx
            .and_then(|d| {
                let (n, k) = d.resolved_dimensions()?;
                Some((
                    n,
                    k,
                    u8::from(d.adaptive),
                    d.effective_flush_timeout_ms_u32(),
                ))
            })
            .unwrap_or((0, 0, 0, 0));
        let (rx_n, rx_k, rx_adaptive, rx_flush_timeout) = self
            .rx
            .and_then(|d| {
                let (n, k) = d.resolved_dimensions()?;
                Some((
                    n,
                    k,
                    u8::from(d.adaptive),
                    d.effective_flush_timeout_ms_u32(),
                ))
            })
            .unwrap_or((0, 0, 0, 0));
        crate::msgs::squic::FECParameter {
            version: crate::msgs::squic::FEC_PARAMETER_VERSION,
            tx_n,
            tx_k,
            tx_adaptive,
            tx_flush_timeout,
            rx_n,
            rx_k,
            rx_adaptive,
            rx_flush_timeout,
        }
    }
}

/// Directional Reed-Solomon RS(n, k) FEC parameters.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct FecDirectionCfg {
    /// Enable FEC in this direction. Defaults to `true` when this direction block is present.
    /// `n: 0` or `redundancy: 0` disables it even if `enable` is true.
    pub enable: bool,
    /// Enable predetermined FEC immediately at 1-RTT start without negotiation in this direction.
    /// Requires explicit `n` and either `k` or `redundancy`, with the resulting dimensions
    /// matching the peer's opposite direction. Defaults to `false`.
    pub initial: bool,
    /// Allow adaptive transmit repair counts, or accept them for receive. Defaults to `false`.
    /// In negotiated mode, both peers must opt in for this direction. With initial FEC, both
    /// peers must be configured in advance.
    pub adaptive: bool,
    /// Total codeword length `N` (`0` disables FEC in this direction; otherwise `2..=255`).
    /// If neither `n` nor `redundancy` is set, a server accepts the client's advertised
    /// dimensions during negotiation, and a client defaults to `RS(255, 233)`.
    pub n: Option<u8>,
    /// Source block length `K` (`1 <= k < n` when `n > 0`). Specify with `n` or use
    /// `redundancy` instead.
    pub k: Option<u8>,
    /// Fraction of repair symbols in a full block at the maximum rate (`1 - k / n`), in `[0.0, 1.0)`.
    /// For example, `0.1` targets 10% of all symbols as repair symbols. Positive fractions
    /// derive `k` as `round(n * (1 - redundancy))`, clamped to `1..=n-1`, with `n` defaulting
    /// to `255` for negotiation. A zero fraction disables this direction. Cannot be used with `k`.
    pub redundancy: Option<f64>,
    /// Maximum wait time before sealing an incomplete block.
    /// When omitted (`None`), a server accepts the client's advertised `flush-timeout` during
    /// negotiation, and otherwise defaults to `10ms`.
    #[serde(rename = "flush-timeout")]
    pub flush_timeout: Option<DurationMs>,
}

impl Default for FecDirectionCfg {
    fn default() -> Self {
        Self {
            enable: default_fec_enable(),
            initial: false,
            adaptive: false,
            n: Some(default_fec_n()),
            k: Some(default_fec_k()),
            redundancy: None,
            flush_timeout: Some(default_fec_flush_timeout()),
        }
    }
}

impl FecDirectionCfg {
    pub fn is_enabled(&self) -> bool {
        self.enable && self.n != Some(0) && self.redundancy != Some(0.0)
    }

    pub fn is_initial(&self) -> bool {
        self.is_enabled() && self.initial
    }

    pub fn needs_negotiation(&self) -> bool {
        self.is_enabled() && !self.initial
    }

    /// Returns `(n, k)` when pinned by explicit dimensions or by `redundancy`.
    pub fn fixed_dimensions(&self) -> Option<(u8, u8)> {
        if self.redundancy.is_some() || (self.n.is_some() && self.k.is_some()) {
            self.resolved_dimensions()
        } else {
            None
        }
    }

    /// Returns `(n, k)` when enabled, falling back to `RS(255, 233)` if unspecified.
    pub fn resolved_dimensions(&self) -> Option<(u8, u8)> {
        if !self.is_enabled() {
            return None;
        }
        let n = self.n.unwrap_or_else(default_fec_n);
        let k = match self.redundancy {
            Some(_) if n < 2 => return None,
            Some(redundancy) => (f64::from(n) * (1.0 - redundancy))
                .round()
                .clamp(1.0, f64::from(n - 1)) as u8,
            None => self.k.unwrap_or_else(default_fec_k),
        };
        Some((n, k))
    }

    pub fn effective_flush_timeout(&self) -> DurationMs {
        self.flush_timeout.unwrap_or_else(default_fec_flush_timeout)
    }

    pub fn effective_flush_timeout_ms_u32(&self) -> u32 {
        (*self.effective_flush_timeout()).min(u32::MAX as u64) as u32
    }

    pub fn validate(&self) -> Result<(), crate::error::SError> {
        match (self.n, self.k, self.redundancy) {
            (_, Some(_), Some(_)) => {
                return Err(crate::error::SError::InvalidConfig(
                    "FEC direction cannot specify both k and redundancy".into(),
                ));
            }
            (n, None, Some(redundancy)) => {
                if !(0.0..1.0).contains(&redundancy) {
                    return Err(crate::error::SError::InvalidConfig(format!(
                        "invalid FEC redundancy: require 0.0 <= redundancy < 1.0, got {redundancy}"
                    )));
                }
                if n == Some(1) {
                    return Err(crate::error::SError::InvalidConfig(
                        "invalid FEC parameters: n must be 0 or between 2 and 255".into(),
                    ));
                }
                if self.enable && self.initial && redundancy > 0.0 && !matches!(n, Some(2..=255)) {
                    return Err(crate::error::SError::InvalidConfig(
                        "initial FEC with redundancy requires explicit n between 2 and 255".into(),
                    ));
                }
            }
            (None, None, None) => {
                if self.enable && self.initial {
                    return Err(crate::error::SError::InvalidConfig(
                        "initial FEC requires explicit n and k parameters".into(),
                    ));
                }
            }
            (Some(0), None | Some(0), None) => {
                if self.enable && self.initial {
                    return Err(crate::error::SError::InvalidConfig(
                        "initial FEC requires 1 <= k < n <= 255, got n=0".into(),
                    ));
                }
            }
            (Some(0), Some(k), None) => {
                return Err(crate::error::SError::InvalidConfig(format!(
                    "invalid FEC parameters: disabled direction (n=0) requires k=0, got k={k}"
                )));
            }
            (Some(_), None, None) | (None, Some(_), None) => {
                return Err(crate::error::SError::InvalidConfig(
                    "FEC direction requires both n and k when either is specified".into(),
                ));
            }
            (Some(n), Some(k), None) => {
                if k == 0 || k >= n {
                    return Err(crate::error::SError::InvalidConfig(format!(
                        "invalid FEC parameters: require 1 <= k < n <= 255, got n={n}, k={k}"
                    )));
                }
            }
        }
        if let Some(flush_timeout) = self.flush_timeout
            && *flush_timeout > u32::MAX as u64
        {
            return Err(crate::error::SError::InvalidConfig(format!(
                "invalid FEC flush-timeout: {}ms exceeds maximum {}ms",
                *flush_timeout,
                u32::MAX
            )));
        }
        Ok(())
    }
}

// Custom map visitor for `FecDirectionCfg`: in YAML 1.1 parsers (including `serde-saphyr`),
// bare key `n:` is coerced to `bool(false)` whenever an outer `#[serde(tag = "type")]` enum
// (such as `InboundCfg` or `OutboundCfg`) buffers map keys through `deserialize_any`.
// Accepting both `"n"` and `false` for field `n` makes unquoted `n: 255` work everywhere.
enum FecDirectionField {
    Enable,
    Initial,
    Adaptive,
    N,
    K,
    Redundancy,
    FlushTimeout,
}

const FEC_DIRECTION_FIELDS: &[&str] = &[
    "enable",
    "initial",
    "adaptive",
    "n",
    "k",
    "redundancy",
    "flush-timeout",
];

impl<'de> Deserialize<'de> for FecDirectionField {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;

        impl<'de> serde::de::Visitor<'de> for FieldVisitor {
            type Value = FecDirectionField;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str(
                    "`enable`, `initial`, `adaptive`, `n`, `k`, `redundancy`, or `flush-timeout`",
                )
            }

            fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
                if !v {
                    Ok(FecDirectionField::N)
                } else {
                    Err(E::unknown_field("true", FEC_DIRECTION_FIELDS))
                }
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                match v {
                    "enable" => Ok(FecDirectionField::Enable),
                    "initial" => Ok(FecDirectionField::Initial),
                    "adaptive" => Ok(FecDirectionField::Adaptive),
                    "n" => Ok(FecDirectionField::N),
                    "k" => Ok(FecDirectionField::K),
                    "redundancy" => Ok(FecDirectionField::Redundancy),
                    "flush-timeout" => Ok(FecDirectionField::FlushTimeout),
                    other => Err(E::unknown_field(other, FEC_DIRECTION_FIELDS)),
                }
            }

            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                match std::str::from_utf8(v) {
                    Ok(s) => self.visit_str(s),
                    Err(_) => Err(E::invalid_value(serde::de::Unexpected::Bytes(v), &self)),
                }
            }
        }

        deserializer.deserialize_any(FieldVisitor)
    }
}

impl<'de> Deserialize<'de> for FecDirectionCfg {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FecDirectionVisitor;

        impl<'de> serde::de::Visitor<'de> for FecDirectionVisitor {
            type Value = FecDirectionCfg;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a directional FEC configuration mapping")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error as _;

                let mut enable: Option<bool> = None;
                let mut initial: Option<bool> = None;
                let mut adaptive: Option<bool> = None;
                let mut n: Option<u8> = None;
                let mut k: Option<u8> = None;
                let mut redundancy: Option<f64> = None;
                let mut flush_timeout: Option<DurationMs> = None;

                while let Some(field) = map.next_key::<FecDirectionField>()? {
                    match field {
                        FecDirectionField::Enable => {
                            if enable.is_some() {
                                return Err(A::Error::duplicate_field("enable"));
                            }
                            enable = Some(map.next_value()?);
                        }
                        FecDirectionField::Initial => {
                            if initial.is_some() {
                                return Err(A::Error::duplicate_field("initial"));
                            }
                            initial = Some(map.next_value()?);
                        }
                        FecDirectionField::Adaptive => {
                            if adaptive.is_some() {
                                return Err(A::Error::duplicate_field("adaptive"));
                            }
                            adaptive = Some(map.next_value()?);
                        }
                        FecDirectionField::N => {
                            if n.is_some() {
                                return Err(A::Error::duplicate_field("n"));
                            }
                            n = Some(map.next_value()?);
                        }
                        FecDirectionField::K => {
                            if k.is_some() {
                                return Err(A::Error::duplicate_field("k"));
                            }
                            k = Some(map.next_value()?);
                        }
                        FecDirectionField::Redundancy => {
                            if redundancy.is_some() {
                                return Err(A::Error::duplicate_field("redundancy"));
                            }
                            redundancy = Some(map.next_value()?);
                        }
                        FecDirectionField::FlushTimeout => {
                            if flush_timeout.is_some() {
                                return Err(A::Error::duplicate_field("flush-timeout"));
                            }
                            flush_timeout = Some(map.next_value()?);
                        }
                    }
                }

                let cfg = FecDirectionCfg {
                    enable: enable.unwrap_or_else(default_fec_enable),
                    initial: initial.unwrap_or(false),
                    adaptive: adaptive.unwrap_or(false),
                    n,
                    k,
                    redundancy,
                    flush_timeout,
                };
                cfg.validate().map_err(A::Error::custom)?;
                Ok(cfg)
            }
        }

        deserializer.deserialize_map(FecDirectionVisitor)
    }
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

    /// Optional QUIC-layer Reed-Solomon FEC configuration.
    /// Disabled by default if unset. Enable each direction without pinning dimensions
    /// to accept the client's advertised parameters.
    /// ```yaml
    /// fec:
    ///   tx:
    ///     enable: true
    ///   rx:
    ///     enable: true
    /// ```
    #[serde(default)]
    pub fec: Option<FecCfg>,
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
            fec: None,
        }
    }
}

impl ShadowQuicServerCfg {
    pub fn validate(&self) -> Result<(), crate::error::SError> {
        if let Some(fec) = &self.fec {
            fec.validate()?;
        }
        Ok(())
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
            addr_dns_strategy: Default::default(),
            tag: String::new(),
            password: Default::default(),
            username: Default::default(),
            addr: SocketAddr::from(([0, 0, 0, 0], 0)).into(),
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
            fec: None,
        }
    }
}

impl ShadowQuicClientCfg {
    pub fn validate(&self) -> Result<(), crate::error::SError> {
        if let Some(fec) = &self.fec {
            fec.validate()?;
        }
        Ok(())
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
    pub addr: SocksAddr,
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

    /// Dns Strategy for server address resolution
    #[serde(default)]
    pub addr_dns_strategy: DnsStrategy,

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

    /// Optional QUIC-layer Reed-Solomon FEC configuration.
    /// Disabled by default if unset.
    /// ```yaml
    /// fec:
    ///   tx:
    ///     enable: true
    ///     redundancy: 0.1 # Target 10% extra repair data for upload.
    ///   rx:
    ///     enable: true
    ///     redundancy: 0.4 # Target 40% extra repair data for download.
    /// ```
    #[serde(default)]
    pub fec: Option<FecCfg>,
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

    #[test]
    fn fec_parses_independent_tx_and_rx_enable_and_initial() {
        let fec_yaml = "\
fec:
  tx:
    enable: true
    initial: true
    n: 255
    k: 233
    flush-timeout: 12ms
  rx:
    enable: false
    initial: false
    n: 128
    k: 112
    flush-timeout: 20ms
";
        let client: ShadowQuicClientCfg =
            serde_saphyr::from_str(&format!("{CLIENT}{fec_yaml}")).unwrap();
        let server: ShadowQuicServerCfg =
            serde_saphyr::from_str(&format!("{SERVER}{fec_yaml}")).unwrap();

        for fec in [client.fec.unwrap(), server.fec.unwrap()] {
            assert_eq!(
                fec.tx,
                Some(FecDirectionCfg {
                    enable: true,
                    initial: true,
                    adaptive: false,
                    n: Some(255),
                    k: Some(233),
                    redundancy: None,
                    flush_timeout: Some(12.into()),
                })
            );
            assert!(fec.tx.unwrap().is_initial());
            assert_eq!(
                fec.rx,
                Some(FecDirectionCfg {
                    enable: false,
                    initial: false,
                    adaptive: false,
                    n: Some(128),
                    k: Some(112),
                    redundancy: None,
                    flush_timeout: Some(20.into()),
                })
            );
            assert!(!fec.rx.unwrap().is_enabled());
        }

        // Verify top-level `Config` parsing where `InboundCfg` / `OutboundCfg`
        // use `#[serde(tag = "type")]` buffering (which turns bare `n:` into `bool(false)`).
        let full_yaml = "\
inbounds:
  - type: shadowquic
    tag: sq-in
    bind-addr: 127.0.0.1:443
    users: []
    jls-upstream:
      addr: localhost:443
    fec:
      tx:
        enable: true
      rx:
        enable: false
outbounds:
  - type: shadowquic
    tag: sq-out
    addr: localhost:443
    username: u
    password: p
    server-name: localhost
    fec:
      tx:
        enable: true
        initial: false
        n: 20
        redundancy: 0.25
        flush-timeout: 15ms
      rx:
        enable: true
        initial: true
        n: 10
        k: 8
";
        let full: crate::config::Config = serde_saphyr::from_str(full_yaml).unwrap();
        full.validate().unwrap();
        match &full.inbounds[0] {
            crate::config::InboundCfg::ShadowQuic(s) => {
                let fec = s.fec.as_ref().unwrap();
                assert!(fec.tx.unwrap().is_enabled());
                assert!(!fec.tx.unwrap().is_initial());
                assert_eq!(fec.tx.unwrap().fixed_dimensions(), None);
                assert!(!fec.rx.unwrap().is_enabled());
            }
            other => panic!("unexpected inbound {other:?}"),
        }
        match &full.outbounds[0] {
            crate::config::OutboundCfg::ShadowQuic(c) => {
                let fec = c.fec.as_ref().unwrap();
                assert!(fec.needs_client_negotiation());
                let tx = fec.tx.unwrap();
                assert!(tx.needs_negotiation());
                assert_eq!(tx.redundancy, Some(0.25));
                assert_eq!(tx.fixed_dimensions(), Some((20, 15)));
                assert_eq!(tx.resolved_dimensions(), Some((20, 15)));
                assert_eq!(*tx.effective_flush_timeout(), 15);
                let rx = fec.rx.unwrap();
                assert!(rx.is_initial());
                assert_eq!(rx.resolved_dimensions(), Some((10, 8)));
                assert_eq!(*rx.effective_flush_timeout(), 10);
            }
            other => panic!("unexpected outbound {other:?}"),
        }
    }

    #[test]
    fn fec_advertises_directional_redundancy_with_default_n() {
        let yaml = format!(
            "{CLIENT}fec:\n  tx:\n    adaptive: true\n    redundancy: 0.1\n  rx:\n    redundancy: 0.4\n"
        );
        let client: ShadowQuicClientCfg = serde_saphyr::from_str(&yaml).unwrap();
        let fec = client.fec.unwrap();
        assert!(fec.needs_client_negotiation());
        let params = fec.to_client_fec_parameter();
        assert_eq!((params.tx_n, params.tx_k), (255, 230));
        assert_eq!((params.rx_n, params.rx_k), (255, 153));
        assert_eq!((params.tx_adaptive, params.rx_adaptive), (1, 0));
        params.validate().unwrap();
    }

    #[test]
    fn fec_zero_redundancy_disables_the_direction() {
        let fec: FecCfg = serde_saphyr::from_str(
            "tx: {enable: true, initial: true, adaptive: true, redundancy: 0}",
        )
        .unwrap();
        let tx = fec.tx.unwrap();
        assert!(!tx.is_enabled());
        assert!(!tx.is_initial());
        assert!(!fec.needs_client_negotiation());
        assert_eq!(tx.fixed_dimensions(), None);
        assert_eq!(tx.resolved_dimensions(), None);
        assert_eq!(fec.to_client_fec_parameter(), Default::default());
    }

    #[test]
    fn fec_redundancy_keeps_dimensions_valid_at_range_limits() {
        for (yaml, expected) in [
            ("redundancy: 0.0001", (255, 254)),
            ("redundancy: 0.9999", (255, 1)),
            ("{n: 2, redundancy: 0.01}", (2, 1)),
        ] {
            let direction: FecDirectionCfg = serde_saphyr::from_str(yaml).unwrap();
            assert_eq!(direction.fixed_dimensions(), Some(expected));
        }
        for redundancy in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let direction = FecDirectionCfg {
                k: None,
                redundancy: Some(redundancy),
                ..Default::default()
            };
            assert!(direction.validate().is_err());
        }
    }

    #[test]
    fn fec_rejects_invalid_parameters_and_unknown_fields() {
        for invalid in [
            "fec:\n  tx:\n    n: 255\n    k: 0\n",
            "fec:\n  tx:\n    n: 100\n    k: 100\n",
            "fec:\n  rx:\n    n: 100\n    k: 120\n",
            "fec:\n  tx:\n    n: 256\n    k: 233\n",
            "fec:\n  tx:\n    n: 0\n    k: 5\n",
            "fec:\n  tx:\n    n: 255\n",
            "fec:\n  tx:\n    k: 233\n",
            "fec:\n  tx:\n    redundancy: -0.1\n",
            "fec:\n  tx:\n    redundancy: 1\n",
            "fec:\n  tx:\n    redundancy: 1.1\n",
            "fec:\n  rx:\n    n: 1\n    redundancy: 0.2\n",
            "fec:\n  tx:\n    n: 10\n    k: 8\n    redundancy: 0.25\n",
            "fec:\n  tx:\n    initial: true\n    redundancy: 0.25\n",
            "fec:\n  rx:\n    redundancy: 0.2\n    redundancy: 0.3\n",
            "fec:\n  tx:\n    adaptive: true\n    adaptive: false\n",
            "fec:\n  tx:\n    enable: true\n    initial: true\n",
            "fec:\n  tx:\n    enable: true\n    initial: true\n    n: 0\n    k: 0\n",
            "fec:\n  tx:\n    n: 255\n    k: 233\n    extra: 1\n",
            "fec:\n  enable: true\n",
            "fec:\n  initial: true\n",
            "fec:\n  unknown: true\n",
        ] {
            assert!(
                serde_saphyr::from_str::<ShadowQuicClientCfg>(&format!("{CLIENT}{invalid}"))
                    .is_err(),
                "client accepted invalid config:\n{invalid}"
            );
            assert!(
                serde_saphyr::from_str::<ShadowQuicServerCfg>(&format!("{SERVER}{invalid}"))
                    .is_err(),
                "server accepted invalid config:\n{invalid}"
            );
        }
    }
}
