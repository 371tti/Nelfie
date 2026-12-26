wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:modal-builder-consumer;
        world probe {
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    lm_tool,
    lm_types::{ToolContext, ToolId, ToolValue},
};
use serde_json::{Value, json};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let tools = lm_tool::list().await?;
        if tools.len() != 1
            || tools[0].id.plugin != "modal-builder"
            || tools[0].id.name != "modal-builder"
        {
            return Err(CallError::InvalidResult);
        }

        let result = lm_tool::invoke(
            ToolId {
                plugin: "modal-builder".to_owned(),
                name: "modal-builder".to_owned(),
            },
            ToolValue {
                body: json!({
                    "operation": "build_and_send_trigger",
                    "title": "フィードバック",
                    "custom_id": "feedback",
                    "inputs": [{
                        "label": "回答",
                        "custom_id": "answer",
                        "style": "paragraph",
                        "required": true
                    }],
                    "trigger_label": "フォームを開く",
                    "trigger_message": "回答してください。"
                })
                .to_string(),
                attachments: Vec::new(),
            },
            Some(ToolContext {
                channel: Some(10),
                message: Some(200),
                user: Some(100),
            }),
        )
        .await?;

        let body: Value =
            serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
        let trigger = body["trigger_custom_id"]
            .as_str()
            .ok_or(CallError::InvalidResult)?;
        if body["status"] != "posted"
            || body["channel_id"] != "10"
            || body["message_id"] != "21"
            || body["modal_custom_id"] != "modal_builder:submit:feedback"
            || !trigger.starts_with("modal_builder:open:v1:")
            || trigger.chars().count() > 100
        {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
