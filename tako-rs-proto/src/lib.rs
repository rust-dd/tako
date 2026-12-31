//! Runtime-independent protocol engines: they consume and produce bytes, and the runtime
//! adapters do the I/O.

pub mod fields;
pub mod h1;
pub mod h2;
pub mod h3;
mod huffman;
pub mod names;
mod prefixed;
pub mod proxy;
pub mod recycle;
