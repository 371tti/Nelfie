//! Exercises actual SDK output through the same component boundary used by the bot.
//! Run with cargo test --test commands -- --ignored after adding wasm32-unknown-unknown.
use anyhow::Result;
use nelfie::{
    author,
    package::{self, Package},
    runtime::Runtime,
};
use std::{collections::BTreeMap, path::Path};

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn sdk_to_runtime() -> Result<()> {
    let rt = Runtime::new()?;
    for name in ["hello", "ping", "dice"] {
        let path = Path::new("plugins").join(name);
        let bytes = package::pack(
            &rt,
            &author::build(&path)?,
            (name == "hello").then_some(include_str!("../plugins/hello/config.yaml")),
        )?;
        let pkg = Package::load(&rt, &bytes)?;
        let cmd = &pkg.manifest.commands[0];
        let mut args = BTreeMap::new();
        if name == "hello" {
            args.insert("name".into(), "そら".into());
        }
        let input = nelfie::runtime::Input {
            args,
            settings: pkg.schema.defaults(),
            ms: Some(34),
            ..Default::default()
        };
        let nelfie::runtime::Output::Text(response, _) =
            rt.invoke(&pkg.component, cmd, input, None).await?
        else {
            panic!("unexpected privileged action")
        };
        match name {
            "hello" => assert_eq!(response, "こんにちは、そらさん！"),
            "ping" => assert_eq!(response, "Pong! 34 ms"),
            _ => assert!((1..=6).contains(&response.parse::<u8>()?)),
        }
    }
    Ok(())
}
