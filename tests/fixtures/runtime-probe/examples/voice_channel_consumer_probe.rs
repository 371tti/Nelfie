wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:voice-channel-consumer;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    lm_tool,
    lm_types::{ToolContext, ToolId, ToolValue},
    plugin_config,
};
use serde_json::{Value, json};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let config: Value = serde_json::from_str(&plugin_config::get().await?)
            .map_err(|_| CallError::InvalidArgument)?;
        let expect_denied = config["expect_denied"].as_bool() == Some(true);
        let tools = lm_tool::list().await?;
        if tools.len() != 2
            || !tools
                .iter()
                .any(|tool| tool.id.plugin == "voice-channel" && tool.id.name == "speak")
            || !tools
                .iter()
                .any(|tool| tool.id.plugin == "voice-channel" && tool.id.name == "voicevox")
            || tools.iter().any(|tool| tool.accepts_attachments)
        {
            return Err(CallError::InvalidResult);
        }

        if expect_denied {
            let result = lm_tool::invoke(
                ToolId {
                    plugin: "voice-channel".to_owned(),
                    name: "speak".to_owned(),
                },
                ToolValue {
                    body: json!({"channel_id": "10", "text": "こんにちは"}).to_string(),
                    attachments: Vec::new(),
                },
                None,
            )
            .await;
            return match result {
                Err(CallError::PermissionDenied) => Ok(()),
                _ => Err(CallError::InvalidResult),
            };
        }

        for (arguments, expected) in [
            (
                json!({
                    "action": "speaker",
                    "speaker": "四国めたん",
                    "style": "ノーマル",
                    "speed": 1.5,
                    "pitch": 0.25,
                    "pan": -0.25
                }),
                json!({"speaker": 2, "speed": 1.5, "pitch": 0.25, "pan": -0.25}),
            ),
            (
                json!({"action": "dictionary-add", "source": "fixture", "target": "こんにちは"}),
                json!({"status": "added"}),
            ),
            (
                json!({"action": "join", "auto_read": false}),
                json!({"status": "connected", "channel_id": 10}),
            ),
            (
                json!({"action": "say", "text": "fixture"}),
                json!({"status": "queued", "speaker": 2}),
            ),
            (
                json!({"action": "leave"}),
                json!({"status": "disconnected"}),
            ),
        ] {
            let result = lm_tool::invoke(
                ToolId {
                    plugin: "voice-channel".to_owned(),
                    name: "voicevox".to_owned(),
                },
                ToolValue {
                    body: arguments.to_string(),
                    attachments: Vec::new(),
                },
                Some(ToolContext {
                    channel: Some(10),
                    message: None,
                    user: Some(100),
                }),
            )
            .await?;
            if !result.attachments.is_empty() {
                return Err(CallError::InvalidResult);
            }
            let body: Value =
                serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
            if body != expected {
                return Err(CallError::InvalidResult);
            }
        }
        Ok(())
    }
}

export!(Probe);
