//! Turns the `local-router` feature into the `local_router` cfg on nightly compilers only, as
//! tako-rs-core's build script does, which also warns on stable.

use std::process::Command;

fn main() {
  println!("cargo::rustc-check-cfg=cfg(local_router)");
  println!("cargo::rerun-if-env-changed=RUSTC");
  if std::env::var_os("CARGO_FEATURE_LOCAL_ROUTER").is_none() {
    return;
  }
  let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
  let version = Command::new(rustc).arg("--version").output();
  if version.is_ok_and(|output| {
    let version = String::from_utf8_lossy(&output.stdout);
    version.contains("-nightly") || version.contains("-dev")
  }) {
    println!("cargo::rustc-cfg=local_router");
  }
}
