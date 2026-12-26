wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:attachment-tool-consumer;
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
        let mode = plugin_config::get().await?;
        let tools = lm_tool::list().await?;
        if tools.len() != 1
            || tools[0].id.plugin != "attachment-tools"
            || tools[0].id.name != "file"
            || tools[0].accepts_attachments
        {
            return Err(CallError::InvalidResult);
        }

        let call = |operation: &str, message_id: Option<&str>, attachment_id: Option<&str>| {
            let mut body = json!({"operation": operation});
            if let Some(message_id) = message_id {
                body["message_id"] = json!(message_id);
            }
            if let Some(attachment_id) = attachment_id {
                body["attachment_id"] = json!(attachment_id);
            }
            lm_tool::invoke(
                ToolId {
                    plugin: "attachment-tools".to_owned(),
                    name: "file".to_owned(),
                },
                ToolValue {
                    body: body.to_string(),
                    attachments: Vec::new(),
                },
                Some(ToolContext {
                    channel: Some(10),
                    message: Some(21),
                    user: Some(100),
                }),
            )
        };

        if mode == r#"{"mode":"denied"}"# {
            return match call("read", Some("21"), Some("501")).await {
                Err(CallError::PermissionDenied) => Ok(()),
                _ => Err(CallError::InvalidResult),
            };
        }
        if mode != r#"{"mode":"allowed"}"# {
            return Err(CallError::InvalidArgument);
        }
        let listed = call("list", None, None).await?;
        let body: Value =
            serde_json::from_str(&listed.body).map_err(|_| CallError::InvalidResult)?;
        if body["attachments"].as_array().map(Vec::len) != Some(1)
            || body["attachments"][0]["channel_id"] != "10"
            || body["attachments"][0]["message_id"] != "21"
            || body["attachments"][0]["attachment_id"] != "501"
            || body["attachments"][0]["name"] != "existing.txt"
            || body["truncated"] != false
        {
            return Err(CallError::InvalidResult);
        }

        let result = call("read", Some("21"), Some("501")).await?;
        let body: Value =
            serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
        if body["channel_id"] != "10"
            || body["message_id"] != "21"
            || body["name"] != "existing.txt"
            || body["attachment_id"] != "501"
            || body["offset"] != 0
            || body["next_offset"] != Value::Null
            || body["content"] != "abc"
            || !result.attachments.is_empty()
        {
            return Err(CallError::InvalidResult);
        }

        let result = call("attach", Some("21"), Some("501")).await?;
        let body: Value =
            serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
        if body["status"] != "attached_to_next_request"
            || body["message_id"] != "21"
            || result.attachments.len() != 1
        {
            return Err(CallError::InvalidResult);
        }
        let file = result.attachments.into_iter().next().unwrap();
        if file.name != "existing.txt"
            || file.data.mime != "text/plain"
            || file.data.length != Some(3)
        {
            return Err(CallError::InvalidResult);
        }
        let bytes = file.data.bytes.collect().await;
        file.data.done.await?;
        if bytes != b"abc" {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
