pub mod inbound;
pub mod outbound;
mod quinn_wrapper;

pub use quinn_wrapper::{
    ClientHooks, Connection, CryptoHook, EndClient, EndServer, SocketHook, TransportHook,
};
/// The QUIC implementation used here, for implementing [`ClientHooks`].
pub use {quinn, quinn_proto};
