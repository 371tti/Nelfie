wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:sdk-fixture;
        world guest {
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};

struct Plugin;

impl Guest for Plugin {
    async fn run() -> Result<(), CallError> {
        Ok(())
    }
}

export!(Plugin);
