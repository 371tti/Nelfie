use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

pub fn build_component(example: Option<&str>) -> Result<Vec<u8>> {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join("runtime-probe");
    // Cargo test already holds the lock for its own target directory.
    let mut command = Command::new(env!("CARGO"));
    command
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "--package",
            "nelfie-runtime-probe",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target);
    let path = target.join("wasm32-unknown-unknown/debug");
    let wasm = if let Some(example) = example {
        command.args(["--example", example]);
        path.join("examples").join(format!("{example}.wasm"))
    } else {
        path.join("nelfie_runtime_probe.wasm")
    };
    let output = command.output().context("build the Rust WASM test guest")?;
    ensure!(
        output.status.success(),
        "WASM fixture build failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    wit_component::ComponentEncoder::default()
        .merge_imports_based_on_semver(false)
        .module(&std::fs::read(wasm).context("read the compiled WASM fixture")?)?
        .encode()
        .context("encode the WASM test component")
}
