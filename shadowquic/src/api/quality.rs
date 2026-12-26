use serde::Serialize;
use tokio::sync::Mutex;

use crate::{
    msgs::squic::{ConnStats, FECStats},
    quic::QuicConnection,
    squic::{SQConnStats, outbound::SQClientConn},
};

use super::{ErrorBody, millis};

#[async_trait::async_trait]
pub trait SQStatsTrait: Send + Sync {
    async fn get_sq_stats(&self) -> Option<SQConnStats>;

    /// Re-sample now instead of trusting the 10s-throttled cache, so a probe
    /// reports the round trip it just made. No-op by default: an unavailable or
    /// busy connection must never fail or stall an API call.
    async fn refresh_sq_stats(&self) {}
}

#[async_trait::async_trait]
impl SQStatsTrait for crate::shadowquic::outbound::ShadowQuicClient {
    async fn get_sq_stats(&self) -> Option<SQConnStats> {
        cached_stats(&self.quic_conn).await
    }

    async fn refresh_sq_stats(&self) {
        refresh_stats(&self.quic_conn).await;
    }
}

#[async_trait::async_trait]
impl SQStatsTrait for crate::sunnyquic::outbound::SunnyQuicClient {
    async fn get_sq_stats(&self) -> Option<SQConnStats> {
        cached_stats(&self.quic_conn).await
    }
}

/// A busy connection cache may be reconnecting; never wait for network setup here.
pub(crate) async fn cached_stats<C: QuicConnection>(
    cache: &Mutex<Option<SQClientConn<C>>>,
) -> Option<SQConnStats> {
    let conn = cache.try_lock().ok()?.as_ref()?.clone();
    if conn.close_reason().is_some() {
        return None;
    }
    conn.stats.lock().await.clone()
}

/// Re-sample the connection past the throttle, then let go of the cache lock:
/// only the handle is held while the peer answers.
pub(crate) async fn refresh_stats<C: QuicConnection>(cache: &Mutex<Option<SQClientConn<C>>>) {
    let conn = match cache.try_lock() {
        Ok(cache) => cache.as_ref().cloned(),
        Err(_) => None,
    };
    let Some(conn) = conn else { return };
    if conn.close_reason().is_some() {
        return;
    }
    let _ = crate::squic::outbound::print_stats(&conn, true).await;
}

#[derive(Serialize)]
pub(super) struct ConnQuality {
    pub sq_conn_stats: Option<ConnSample>,
    pub probe: Option<ProbeResult>,
}

#[derive(Serialize)]
pub(super) struct ConnSample {
    uplink: ConnStats,
    downlink: ConnStats,
    fec_local: Option<FECStats>,
    fec_remote: Option<FECStats>,
    sample_age_ms: u64,
    duration_ms: u64,
}

impl From<SQConnStats> for ConnSample {
    fn from(stats: SQConnStats) -> Self {
        let now = std::time::Instant::now();
        Self {
            uplink: stats.uplink,
            downlink: stats.downlink,
            fec_local: stats.fec_local,
            fec_remote: stats.fec_remote,
            sample_age_ms: millis(now.saturating_duration_since(stats.time)),
            duration_ms: millis(now.saturating_duration_since(stats.birth_time)),
        }
    }
}

#[derive(Clone, Serialize)]
pub(super) struct ProbeResult {
    pub url: String,
    pub status: &'static str,
    pub latency_ms: Option<u64>,
    pub measured_at: String,
    pub error: Option<ErrorBody>,
}
