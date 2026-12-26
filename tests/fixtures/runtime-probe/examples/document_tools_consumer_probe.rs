wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:document-tools-consumer;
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

fn tool(
    name: &str,
    body: Value,
    user: u64,
) -> impl std::future::Future<Output = Result<ToolValue, CallError>> {
    lm_tool::invoke(
        ToolId {
            plugin: "document-tools".to_owned(),
            name: name.to_owned(),
        },
        ToolValue {
            body: body.to_string(),
            attachments: Vec::new(),
        },
        Some(ToolContext {
            channel: Some(10),
            message: Some(21),
            user: Some(user),
        }),
    )
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let tools = lm_tool::list().await.map_err(|_| CallError::Internal)?;
        if tools.len() != 2
            || tools
                .iter()
                .filter(|tool| tool.id.plugin == "document-tools")
                .count()
                != 2
            || !tools
                .iter()
                .any(|tool| tool.id.plugin == "document-tools" && tool.id.name == "typst-render")
            || !tools
                .iter()
                .any(|tool| tool.id.plugin == "document-tools" && tool.id.name == "typst-publish")
        {
            return Err(CallError::InvalidResult);
        }

        let preview = tool(
            "typst-render",
            json!({"source": "= Preview before publish", "format": "pdf"}),
            100,
        )
        .await?;
        let preview_body: Value =
            serde_json::from_str(&preview.body).map_err(|_| CallError::InvalidResult)?;
        if preview_body["status"] != "preview_ready"
            || preview_body["format"] != "pdf"
            || preview_body["page_count"] != 1
            || preview.attachments.len() != 1
            || preview.attachments[0].name != "typst-preview.pdf"
            || preview.attachments[0].data.mime != "application/pdf"
        {
            return Err(CallError::InvalidResult);
        }
        let attachment = preview.attachments.into_iter().next().unwrap();
        let preview_bytes = attachment.data.bytes.collect().await;
        attachment.data.done.await?;
        if !preview_bytes.starts_with(b"%PDF-") {
            return Err(CallError::InvalidResult);
        }

        let draft_id = preview_body["draft_id"]
            .as_str()
            .ok_or(CallError::InvalidResult)?;
        if !matches!(
            tool("typst-publish", json!({"draft_id": draft_id}), 101).await,
            Err(CallError::PermissionDenied)
        ) {
            return Err(CallError::InvalidResult);
        }
        let published = tool("typst-publish", json!({"draft_id": draft_id}), 100).await?;
        let published_body: Value =
            serde_json::from_str(&published.body).map_err(|_| CallError::InvalidResult)?;
        if published_body["status"] != "published"
            || published_body["channel_id"] != "10"
            || published_body["page_count"] != 1
            || published.attachments.len() != 0
        {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
