//! Builds the test plugin's code (`tests/guest`) with the Rust toolchain
//! that runs the tests. Also used by the daemon's plugin tests.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Compile the guest and return its component. `target` is this test
/// binary's own build folder (`CARGO_TARGET_TMPDIR`).
pub fn build_guest(target: &str, features: &str) -> Vec<u8> {
    let guest: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates folder")
        .join("wasm/tests/guest");
    let dir = Path::new(target).join(format!("guest-{features}"));
    let out = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(&guest)
        .args([
            "build",
            "--release",
            "--locked",
            "--target",
            "wasm32-wasip2",
        ])
        .args(["--features", features, "--target-dir"])
        .arg(&dir)
        // Set by an outer `cargo clippy` or coverage run; not for this build.
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTC_WORKSPACE_WRAPPER")
        .output()
        .expect("run cargo");
    assert!(
        out.status.success(),
        "building the test plugin failed; it needs `rustup target add wasm32-wasip2`:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::read(dir.join("wasm32-wasip2/release/test_plugin.wasm")).expect("read the component")
}
