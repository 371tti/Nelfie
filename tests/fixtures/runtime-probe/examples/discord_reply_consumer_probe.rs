wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-reply-consumer;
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
use serde_json::Value;

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let tools = lm_tool::list().await?;
        if tools.len() != 1 || tools[0].id.plugin != "discord-reply" || tools[0].id.name != "send" {
            return Err(CallError::InvalidResult);
        }

        let result = lm_tool::invoke(
            ToolId {
                plugin: "discord-reply".to_owned(),
                name: "send".to_owned(),
            },
            ToolValue {
                body: r#"{"content":"Ready when you are.","mention":"request_author"}"#.to_owned(),
                attachments: Vec::new(),
            },
            Some(ToolContext {
                channel: Some(10),
                message: Some(20),
                user: Some(100),
            }),
        )
        .await?;
        if !result.attachments.is_empty() {
            return Err(CallError::InvalidResult);
        }
        let output: Value =
            serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
        if output["status"] != "posted"
            || output["channel_id"] != "10"
            || output["reply_to"] != "20"
            || output["mention_user_id"] != "100"
            || output["note"] != "already_posted_to_discord_do_not_repeat_body"
        {
            return Err(CallError::InvalidResult);
        }

        let explicit_channel = lm_tool::invoke(
            ToolId {
                plugin: "discord-reply".to_owned(),
                name: "send".to_owned(),
            },
            ToolValue {
                body: r#"{"content":"Posted to a selected channel.","channel_id":"10","reply_to":"none"}"#.to_owned(),
                attachments: Vec::new(),
            },
            Some(ToolContext {
                channel: Some(10),
                message: Some(20),
                user: Some(100),
            }),
        )
        .await?;
        let explicit_output: Value =
            serde_json::from_str(&explicit_channel.body).map_err(|_| CallError::InvalidResult)?;
        if explicit_output["status"] != "posted"
            || explicit_output["channel_id"] != "10"
            || !explicit_output["reply_to"].is_null()
        {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
