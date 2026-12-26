wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-discord-reply;
        world guest {
            import nelfie:api/discord-message@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lm_tool_service::Guest;
use nelfie::api::{
    common::{CallError, Caller},
    discord_message,
    discord_types::{Button, DiscordError, Draft, Embed, MentionPolicy, SendMessage},
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
nelfie_plugin_sdk::draft_api!(
    MessageDraft,
    Draft,
    Embed,
    nelfie::api::common::File,
    Button,
    MentionPolicy
);
use serde::Deserialize;
use serde_json::json;

const TOOL_NAME: &str = "send";
const MAX_MESSAGE_CHARS: usize = 2_000;

struct Plugin;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    content: String,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default)]
    mention: Option<String>,
}

fn tool_id() -> ToolId {
    ToolId {
        plugin: "discord-reply".to_owned(),
        name: TOOL_NAME.to_owned(),
    }
}

fn parse_snowflake(value: &str) -> Result<u64, CallError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CallError::InvalidArgument);
    }
    let id = value.parse().map_err(|_| CallError::InvalidArgument)?;
    if id == 0 {
        return Err(CallError::InvalidArgument);
    }
    Ok(id)
}

fn map_discord_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
        DiscordError::InteractionExpired | DiscordError::AlreadyResponded => {
            CallError::InvalidResult
        }
    }
}

fn render_content(content: &str, mention: Option<u64>) -> Result<String, CallError> {
    if content.trim().is_empty() {
        return Err(CallError::InvalidArgument);
    }
    let content = match mention {
        Some(user) => {
            let mention_text = format!("<@{user}>");
            if content.trim_start().starts_with(&mention_text) {
                content.to_owned()
            } else {
                format!("{mention_text} {content}")
            }
        }
        None => content.to_owned(),
    };
    if content.chars().count() > MAX_MESSAGE_CHARS {
        return Err(CallError::LimitExceeded);
    }
    Ok(content)
}

async fn send(input: Input, context: ToolContext) -> Result<ToolValue, CallError> {
    let explicit_channel = input
        .channel_id
        .as_deref()
        .map(parse_snowflake)
        .transpose()?;
    let channel = explicit_channel
        .or(context.channel)
        .ok_or(CallError::InvalidArgument)?;
    let same_context_channel = context.channel == Some(channel);
    let request_message = same_context_channel.then_some(context.message).flatten();
    let reply = match input.reply_to.as_deref() {
        None if explicit_channel.is_none() || same_context_channel => request_message,
        None => None,
        Some("request") if same_context_channel => request_message,
        Some("request") => return Err(CallError::InvalidArgument),
        Some("none") => None,
        Some(value) => Some(parse_snowflake(value)?),
    };
    if input.reply_to.as_deref() == Some("request") && request_message.is_none() {
        return Err(CallError::InvalidArgument);
    }
    let mention_user = match input.mention.as_deref() {
        None => None,
        Some("request_author") => Some(context.user.ok_or(CallError::InvalidArgument)?),
        Some(value) => Some(parse_snowflake(value)?),
    };
    let content = render_content(&input.content, mention_user)?;

    // Allow only the selected user. Other mention syntax cannot ping roles,
    // everyone, or additional users.
    let mentions = MentionPolicy {
        users: mention_user.into_iter().collect(),
        roles: Vec::new(),
        everyone: false,
        replied_user: false,
    };
    let posted = discord_message::send(
        channel,
        SendMessage {
            body: MessageDraft::new(content).mentions(mentions).build(),
            reply,
            tts: false,
            poll: None,
            stickers: Vec::new(),
        },
    )
    .await
    .map_err(map_discord_error)?;

    Ok(ToolValue {
        body: json!({
            "status": "posted",
            "channel_id": channel.to_string(),
            "message_id": posted.id.to_string(),
            "reply_to": reply.map(|id| id.to_string()),
            "mention_user_id": mention_user.map(|id| id.to_string()),
            "note": "already_posted_to_discord_do_not_repeat_body"
        })
        .to_string(),
        attachments: Vec::new(),
    })
}

impl Guest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![ToolDefinition {
            id: tool_id(),
            description: "会話Channelまたは指定したGuild内Channelへ完成済みメッセージを1件投稿します。通常のLM応答は自動送信されるため、返信先・UserへのPing・明示的な別投稿が必要な場合だけ使用してください。投稿成功時はMessage IDを返し、本文は再投稿しないよう示します。"
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": MAX_MESSAGE_CHARS,
                        "description": "Discordへ投稿する1件分の本文"
                    },
                    "channel_id": {
                        "type": "string",
                        "pattern": "^[0-9]{1,20}$",
                        "description": "省略時は会話Channel。指定時も同じGuild内でCoreが権限を確認"
                    },
                    "reply_to": {
                        "type": "string",
                        "description": "省略またはrequestなら会話元Messageへの返信、noneなら単独投稿、数値なら同じChannelのMessage IDへ返信"
                    },
                    "mention": {
                        "type": "string",
                        "description": "省略時はPingなし。request_authorまたはPingするDiscord User IDを1人だけ指定"
                    }
                },
                "required": ["content"],
                "additionalProperties": false
            })
            .to_string(),
            accepts_attachments: false,
        }])
    }

    async fn invoke(
        _requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        if id.plugin != "discord-reply" || id.name != TOOL_NAME || !arguments.attachments.is_empty()
        {
            return Err(CallError::InvalidArgument);
        }
        let input: Input =
            serde_json::from_str(&arguments.body).map_err(|_| CallError::InvalidArgument)?;
        send(input, context.ok_or(CallError::InvalidArgument)?).await
    }
}

export!(Plugin);
