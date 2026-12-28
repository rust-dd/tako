//! The messages of `proto/reports.proto`, which `prost-build` generates in a real project.

use prost::Enumeration;
use prost::Message;

#[derive(Clone, PartialEq, Message)]
pub struct CreateReport {
  #[prost(string, tag = "1")]
  pub id: String,
  #[prost(uint32, tag = "2")]
  pub pages: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct ReportId {
  #[prost(string, tag = "1")]
  pub id: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct Report {
  #[prost(string, tag = "1")]
  pub id: String,
  #[prost(uint32, tag = "2")]
  pub pages: u32,
  #[prost(uint32, tag = "3")]
  pub pages_done: u32,
  #[prost(enumeration = "State", tag = "4")]
  pub state: i32,
  #[prost(string, tag = "5")]
  pub error: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum State {
  Queued = 0,
  Running = 1,
  Done = 2,
  Failed = 3,
}
