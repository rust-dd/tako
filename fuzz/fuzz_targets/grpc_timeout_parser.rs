#![no_main]

use libfuzzer_sys::fuzz_target;
use tako_rs_core::grpc::parse_grpc_timeout;

fuzz_target!(|data: &[u8]| {
  if let Ok(s) = std::str::from_utf8(data) {
    let _ = parse_grpc_timeout(s);
  }
});
