//! HTTP/3 (RFC 9114) with static-table QPACK (RFC 9204), server side, for a driver over any
//! QUIC library that hands out stream bytes.

mod code;
pub mod conn;
pub mod frame;
pub mod qpack;
mod settings;
pub mod varint;

pub use code::Code;
pub use settings::Settings;
