wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:wasi-exit-probe;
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
        if plugin_config::get().await? == r#"{"mode":"exit"}"# {
            wasip3::cli::exit::exit(Ok(()));
            return Ok(());
        }
        wasip3::cli::exit::exit_with_code(23);
        Ok(())
    }
}

export!(Probe);
