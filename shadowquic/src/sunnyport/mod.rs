pub use crate::sunnyquic::gen_sunny_user_hash;

pub mod inbound;
pub mod outbound;

#[cfg(any(feature = "sunnyquic-gm-quic", feature = "sunnyquic-noq"))]
pub(crate) mod dynamic_cert;

#[cfg(feature = "sunnyquic-noq")]
mod noq_wt_wrapper;
#[cfg(feature = "sunnyquic-noq")]
pub use noq_wt_wrapper::{Connection, EndClient, EndServer};

#[cfg(all(not(feature = "sunnyquic-noq"), not(feature = "sunnyquic-gm-quic")))]
mod unimplemented;
#[cfg(all(not(feature = "sunnyquic-noq"), not(feature = "sunnyquic-gm-quic")))]
pub use unimplemented::{Connection, EndClient, EndServer};
