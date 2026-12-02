use std::{sync::Arc, time::Duration};

use noq::{
    MtuDiscoveryConfig, TransportConfig, VarInt,
    congestion::{Bbr3Config, CubicConfig, NewRenoConfig},
};

use crate::config::CongestionControl;

use super::brutal::BrutalConfig;

pub(super) fn mtu_discovery(enabled: bool) -> Option<MtuDiscoveryConfig> {
    enabled.then(|| {
        let mut config = MtuDiscoveryConfig::default();
        config.black_hole_cooldown(Duration::from_secs(120));
        config.interval(Duration::from_secs(90));
        config
    })
}

pub(super) fn var_int(value: u64) -> VarInt {
    VarInt::from_u64(value).unwrap_or(VarInt::MAX)
}

pub(super) fn configure_congestion_control(
    transport: &mut TransportConfig,
    control: &CongestionControl,
) {
    match control {
        CongestionControl::Cubic => {
            transport.congestion_controller_factory(Arc::new(CubicConfig::default()));
        }
        CongestionControl::NewReno => {
            transport.congestion_controller_factory(Arc::new(NewRenoConfig::default()));
        }
        CongestionControl::Bbr => {
            tracing::warn!(event = "recovery:controller_fallback", "using BBR3 for BBR");
            transport.congestion_controller_factory(Arc::new(Bbr3Config::default()));
        }
        CongestionControl::Bbr3 => {
            transport.congestion_controller_factory(Arc::new(Bbr3Config::default()));
        }
        CongestionControl::Brutal(params) => {
            tracing::info!(
                event = "recovery:controller_selected",
                ?params,
                "using brutal congestion control"
            );
            transport.congestion_controller_factory(Arc::new(BrutalConfig::new(params)));
        }
    }
}
