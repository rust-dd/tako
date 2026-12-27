#![cfg_attr(docsrs, feature(doc_cfg))]

//! Built-in middleware and plugins; the `tako-rs` umbrella crate re-exports them as
//! `tako::middleware` and `tako::plugins`.

mod check;
pub mod extractors;
pub mod middleware;
mod origin;
mod per_thread;
pub mod plugins;
pub mod stores;
