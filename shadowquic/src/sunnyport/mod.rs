pub use crate::sunnyquic::gen_sunny_user_hash;

pub mod inbound;
pub mod outbound;

#[cfg(feature = "sunnyport-noq")]
mod noq_wt_wrapper;
#[cfg(feature = "sunnyport-noq")]
pub use noq_wt_wrapper::{Connection, EndClient, EndServer};

#[cfg(not(feature = "sunnyport-noq"))]
mod unimplemented;
#[cfg(not(feature = "sunnyport-noq"))]
pub use unimplemented::{Connection, EndClient, EndServer};
