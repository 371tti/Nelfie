wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-tools-consumer;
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

async fn fetch_recent(after_cursor: Option<String>) -> Result<Value, CallError> {
    let mut body = json!({"channel_id": "10", "limit": 2});
    if let Some(cursor) = after_cursor {
        body["after_cursor"] = json!(cursor);
    }
    let result = lm_tool::invoke(
        ToolId {
            plugin: "discord-tools".to_owned(),
            name: "recent-messages".to_owned(),
        },
        ToolValue {
            body: body.to_string(),
            attachments: Vec::new(),
        },
        None,
    )
    .await?;
    if !result.attachments.is_empty() {
        return Err(CallError::InvalidResult);
    }
    serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)
}

async fn search_messages() -> Result<Value, CallError> {
    let result = lm_tool::invoke(
        ToolId {
            plugin: "discord-tools".to_owned(),
            name: "discord".to_owned(),
        },
        ToolValue {
            body: json!({
                "operation": "search_messages",
                "channel_id": "10",
                "query": "MESSAGE-21",
                "limit": 2
            })
            .to_string(),
            attachments: Vec::new(),
        },
        None,
    )
    .await?;
    if !result.attachments.is_empty() {
        return Err(CallError::InvalidResult);
    }
    serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)
}

async fn get_user_profile() -> Result<Value, CallError> {
    let result = lm_tool::invoke(
        ToolId {
            plugin: "discord-tools".to_owned(),
            name: "discord".to_owned(),
        },
        ToolValue {
            body: json!({
                "operation": "get_user_profile",
                "user_id": "200"
            })
            .to_string(),
            attachments: Vec::new(),
        },
        None,
    )
    .await?;
    let names = result
        .attachments
        .iter()
        .map(|file| file.name.as_str())
        .collect::<Vec<_>>();
    if [
        "user-200-avatar",
        "user-200-banner",
        "user-200-avatar-decoration",
        "user-200-guild-avatar",
        "user-200-guild-banner",
        "user-200-guild-avatar-decoration",
    ]
    .iter()
    .any(|name| !names.contains(name))
    {
        return Err(CallError::InvalidResult);
    }
    let body: Value = serde_json::from_str(&result.body).map_err(|_| CallError::InvalidResult)?;
    if body["profile_images"].as_array().map(Vec::len) != Some(6) {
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
    Ok(body)
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let tools = lm_tool::list().await?;
        if tools.len() != 2
            || !tools.iter().any(|tool| {
                tool.id.plugin == "discord-tools"
                    && tool.id.name == "recent-messages"
                    && !tool.accepts_attachments
            })
            || !tools.iter().any(|tool| {
                tool.id.plugin == "discord-tools"
                    && tool.id.name == "discord"
                    && !tool.accepts_attachments
            })
        {
            return Err(CallError::InvalidResult);
        }

        let first = fetch_recent(None).await?;
        let Some(cursor) = first["next_cursor"].as_str().map(str::to_owned) else {
            return Err(CallError::InvalidResult);
        };
        if first["channel_id"] != "10"
            || first["items"].as_array().map(Vec::len) != Some(2)
            || first["items"][0]["id"] != "21"
            || first["items"][0]["body"]["text"] != "message-21"
            || first["items"][0]["body"]["attachments"][0]["id"] != "501"
            || first["items"][1]["id"] != "20"
        {
            return Err(CallError::InvalidResult);
        }

        let second = fetch_recent(Some(cursor)).await?;
        if second["items"].as_array().map(Vec::len) != Some(1)
            || second["items"][0]["id"] != "19"
            || second["items"][0]["body"]["text"] != "message-19"
            || !second["next_cursor"].is_null()
        {
            return Err(CallError::InvalidResult);
        }

        let search = search_messages().await?;
        if search["items"].as_array().map(Vec::len) != Some(1)
            || search["items"][0]["id"] != "21"
            || search["scanned_message_count"] != 2
        {
            return Err(CallError::InvalidResult);
        }

        let profile = get_user_profile().await?;
        if profile["user_id"] != "200"
            || profile["global_name"] != "Profile 200"
            || profile["guild_profile"]["guild_id"] != "7"
            || profile["guild_profile"]["nickname"].as_str().is_some()
            || profile["guild_profile"]["display_name"] != "Profile 200"
            || profile["guild_profile"]["joined_at_ms"] != 1_600_000_000_000_u64
            || profile["guild_profile"]["role_ids"][0] != "80"
        {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
