use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use wit_component::ComponentEncoder;

use crate::runtime::valid_id;

pub fn new(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("作成先の名前が必要です")?;
    ensure!(valid_id(name), "不正なプラグイン ID です: {name}");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).canonicalize()?;
    let parent = path.parent().unwrap().join(".").canonicalize()?;
    let (workspace, sdk) = if parent == root.join("plugins") {
        ensure!(
            !matches!(name, "nelfie" | "nelfie-sdk" | "nelfie-macros"),
            "{name} はワークスペースで使用済みです"
        );
        ("", "../../crates/sdk".into())
    } else {
        ("[workspace]\n\n", root.join("crates/sdk"))
    };
    let sdk = toml::Value::String(
        sdk.to_str()
            .context("SDK パスが UTF-8 ではありません")?
            .into(),
    );
    fs::create_dir(path).with_context(|| format!("{} を作成できません", path.display()))?;
    fs::create_dir(path.join("src"))?;
    fs::write(
        path.join("Cargo.toml"),
        format!(
            r#"{workspace}[package]
name = "{name}"
version = "0.1.0"
edition = "2024"
description = "名前を指定して挨拶します。"

[lib]
crate-type = ["cdylib"]

[dependencies]
nelfie-sdk = {{ path = {sdk} }}
"#
        ),
    )?;
    fs::write(
        path.join("src/lib.rs"),
        r#"#[nelfie_sdk::plugin]
mod commands {
    /// 指定した名前で挨拶します。
    #[command]
    fn hello(#[arg("呼び名")] name: String) -> String {
        format!("こんにちは、{name}さん！")
    }
}
"#,
    )?;
    Ok(())
}

pub fn build(path: &Path) -> Result<Vec<u8>> {
    let manifest = path
        .join("Cargo.toml")
        .canonicalize()
        .with_context(|| format!("{} の Cargo.toml を開けません", path.display()))?;
    let output = Command::new("cargo")
        .args([
            "build",
            "--release",
            "--target",
            "wasm32-unknown-unknown",
            "--manifest-path",
        ])
        .arg(&manifest)
        .arg("--message-format=json-render-diagnostics")
        .stderr(Stdio::inherit())
        .output()
        .context("cargo を起動できません")?;
    ensure!(
        output.status.success(),
        "cargo build が失敗しました ({})",
        output.status
    );

    for line in std::str::from_utf8(&output.stdout)?.lines() {
        let message: Value = serde_json::from_str(line)?;
        if message["reason"] != "compiler-artifact"
            || message["manifest_path"].as_str().map(Path::new) != Some(manifest.as_path())
            || !message["target"]["crate_types"]
                .as_array()
                .is_some_and(|types| types.iter().any(|t| t == "cdylib"))
        {
            continue;
        }
        let wasm = message["filenames"]
            .as_array()
            .context("Cargo の成果物一覧がありません")?
            .iter()
            .filter_map(Value::as_str)
            .find(|p| p.ends_with(".wasm"))
            .context("cdylib の Wasm がありません")?;
        return ComponentEncoder::default()
            .module(&fs::read(wasm)?)?
            .validate(true)
            .encode();
    }
    anyhow::bail!("プラグインの [lib] に crate-type = [\"cdylib\"] が必要です")
}
