// Compile the original Nelfie emoji readings once, outside the Wasm invocation.
use std::{collections::BTreeMap, env, fs, path::PathBuf};
fn main() {
    println!("cargo:rerun-if-changed=emoji.json");
    let emoji: BTreeMap<String, String> = serde_json::from_str(include_str!("emoji.json")).unwrap();
    let sorted: Vec<_> = emoji.into_iter().collect();
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("emoji.rs"),
        format!("&{sorted:?}"),
    )
    .unwrap();
}
