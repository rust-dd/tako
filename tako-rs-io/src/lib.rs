#![cfg_attr(docsrs, feature(doc_cfg))]

//! Bodies, timers, files and HTTP/1.1 and HTTP/2 connections on Tokio and Compio. Nothing here
//! knows of routes or handlers.
//!
//! Depend on the `tako-rs` umbrella crate instead; it re-exports what applications need.

pub mod body;
pub mod conn;
pub mod file;
pub mod guard;
pub mod rt;
pub mod time;
pub mod types;
pub mod upgrade;
