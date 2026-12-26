wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:config-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::plugin_config;

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        match plugin_config::get().await?.as_str() {
            r#"{"route":"expected"}"# => Ok(()),
            _ => Err(CallError::InvalidResult),
        }
    }
}

export!(Probe);
