#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use tako_rs_server::proxy_protocol::read_proxy_protocol;

fuzz_target!(|data: &[u8]| {
  let runtime = tokio::runtime::Builder::new_current_thread()
    .build()
    .expect("build runtime");
  runtime.block_on(async {
    let mut cursor = Cursor::new(data);
    let _ = read_proxy_protocol(&mut cursor).await;
  });
});
