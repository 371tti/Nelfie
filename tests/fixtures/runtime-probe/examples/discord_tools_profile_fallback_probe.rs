wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-tools-profile-fallback;
        world probe {
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    lm_tool,
    lm_types::{ToolId, ToolValue},
};
use serde_json::{Value, json};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let result = lm_tool::invoke(
            ToolId {
                plugin: "discord-tools".to_owned(),
                name: "discord".to_owned(),
            },
            ToolValue {
                body: json!({"operation": "get_user_profile", "user_id": "200"}).to_string(),
                attachments: Vec::new(),
            },
            None,
        )
        .await?;
        let profile: Value =
            serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
        if profile["global_name"] != "Profile 200"
            || !profile["guild_profile"].is_null()
            || profile["profile_images"].as_array().map(Vec::len) != Some(3)
            || result.attachments.len() != 3
        {
            return Err(CallError::InvalidResult);
        }
        for file in result.attachments {
            if file.data.mime != "image/png"
                || file.data.length != Some(4)
                || file.data.bytes.collect().await != [0x89, b'P', b'N', b'G']
                || file.data.done.await.is_err()
            {
                return Err(CallError::InvalidResult);
            }
        }
        Ok(())
    }
}

export!(Probe);
