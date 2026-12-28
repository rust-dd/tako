//! Turns the `local-router` feature into the `local_router` cfg on nightly compilers only, so
//! a stable `--all-features` build still compiles, with a warning instead of the local mode.

use std::process::Command;

fn main() {
  println!("cargo::rustc-check-cfg=cfg(local_router)");
  println!("cargo::rerun-if-env-changed=RUSTC");
  if std::env::var_os("CARGO_FEATURE_LOCAL_ROUTER").is_none() {
    return;
  }
  let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
  let version = Command::new(rustc).arg("--version").output();
  let nightly = version.is_ok_and(|output| {
    let version = String::from_utf8_lossy(&output.stdout);
    version.contains("-nightly") || version.contains("-dev")
  });
  if nightly {
    println!("cargo::rustc-cfg=local_router");
  } else {
    println!(
      "cargo::warning=`local-router` needs a nightly compiler; this build has shared routers only"
    );
  }
}
