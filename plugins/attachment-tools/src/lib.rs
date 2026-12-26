wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-attachment-tools;
        world guest {
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/discord-attachment@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lm_tool_service::Guest;
use nelfie::api::{
    common::{CallError, Caller, File},
    discord_attachment, discord_message, discord_types,
    discord_types::{Attachment, AttachmentRef, DiscordError, MessageRef, PageRequest},
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
use nelfie_plugin_sdk::{AttachmentId, ChannelId, MessageId};
nelfie_plugin_sdk::binary_api!(
    read_binary,
    nelfie::api::common::Binary,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::attachment_api!(
    DiscordAttachments,
    discord_attachment,
    discord_types,
    nelfie::api::common::Binary,
    DiscordError,
    read_binary
);
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

struct Plugin;

const TOOL_NAME: &str = "file";
const MAX_LISTED_ATTACHMENTS: usize = 256;
const MAX_SCANNED_MESSAGES: usize = 400;
const MAX_TEXT_READ_BYTES: usize = 32 * 1024;
const MAX_ATTACHMENT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    operation: String,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    attachment_id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    offset: Option<u64>,
}

fn tool_id() -> ToolId {
    ToolId {
        plugin: "attachment-tools".to_owned(),
        name: TOOL_NAME.to_owned(),
    }
}

fn parse_snowflake(value: &str) -> Result<u64, CallError> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CallError::InvalidArgument);
    }
    let value = value.parse().map_err(|_| CallError::InvalidArgument)?;
    if value == 0 {
        return Err(CallError::InvalidArgument);
    }
    Ok(value)
}

fn extension(name: &str) -> &str {
    name.rsplit_once('.').map_or("", |(_, extension)| extension)
}

fn is_text_attachment(name: &str) -> bool {
    matches!(
        extension(name).to_ascii_lowercase().as_str(),
        "txt" | "md" | "csv" | "json" | "yaml" | "yml" | "toml" | "typ"
    )
}

fn is_image_attachment(name: &str, mime: Option<&str>) -> bool {
    mime.and_then(|value| value.split(';').next())
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "image/png" | "image/jpeg" | "image/jpg" | "image/webp" | "image/gif"
            )
        })
        || matches!(
            extension(name).to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "webp" | "gif"
        )
}

fn is_provider_file(name: &str) -> bool {
    matches!(
        extension(name).to_ascii_lowercase().as_str(),
        "pdf"
            | "xla"
            | "xlb"
            | "xlc"
            | "xlm"
            | "xls"
            | "xlsx"
            | "xlt"
            | "xlw"
            | "csv"
            | "tsv"
            | "iif"
            | "doc"
            | "docx"
            | "dot"
            | "odt"
            | "rtf"
            | "ppt"
            | "pptx"
            | "pot"
            | "ppa"
            | "pps"
            | "pwz"
            | "wiz"
            | "asm"
            | "bat"
            | "c"
            | "cc"
            | "conf"
            | "cpp"
            | "cxx"
            | "def"
            | "dic"
            | "eml"
            | "h"
            | "hh"
            | "htm"
            | "html"
            | "ics"
            | "ifb"
            | "in"
            | "ksh"
            | "list"
            | "log"
            | "markdown"
            | "mht"
            | "mhtml"
            | "mime"
            | "mjs"
            | "nws"
            | "pl"
            | "rst"
            | "s"
            | "srt"
            | "text"
            | "vcf"
            | "vtt"
            | "yaml"
            | "yml"
            | "toml"
            | "txt"
            | "md"
            | "json"
            | "xml"
            | "py"
            | "js"
            | "css"
            | "sh"
            | "sql"
    )
}

fn attachment_json(channel: u64, message: u64, attachment: Attachment) -> Value {
    json!({
        "channel_id": channel.to_string(),
        "message_id": message.to_string(),
        "attachment_id": attachment.id.to_string(),
        "name": attachment.name,
        "length": attachment.length,
        "mime": attachment.mime
    })
}

struct AttachmentRefInfo {
    reference: AttachmentRef,
    metadata: Attachment,
}

async fn list_attachments(channel: u64) -> Result<(Vec<AttachmentRefInfo>, bool), CallError> {
    let mut attachments = Vec::new();
    let mut scanned = 0usize;
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();

    while scanned < MAX_SCANNED_MESSAGES && attachments.len() < MAX_LISTED_ATTACHMENTS {
        let page = discord_message::list(
            channel,
            PageRequest {
                after: cursor.clone(),
                limit: 100,
            },
        )
        .await
        .map_err(map_discord_error)?;
        if page.items.is_empty() && page.next.is_some() {
            return Err(CallError::InvalidResult);
        }
        scanned += page.items.len();
        for message in page.items {
            if message.id == 0 || message.channel != channel {
                return Err(CallError::InvalidResult);
            }
            let body = message.body.ok_or(CallError::Unavailable)?;
            for metadata in body.attachments {
                if metadata.id == 0 {
                    return Err(CallError::InvalidResult);
                }
                attachments.push(AttachmentRefInfo {
                    reference: AttachmentRef {
                        message: MessageRef {
                            channel,
                            message: message.id,
                        },
                        attachment: metadata.id,
                    },
                    metadata,
                });
                if attachments.len() == MAX_LISTED_ATTACHMENTS {
                    break;
                }
            }
            if attachments.len() == MAX_LISTED_ATTACHMENTS {
                break;
            }
        }

        if attachments.len() == MAX_LISTED_ATTACHMENTS {
            return Ok((attachments, true));
        }
        if scanned >= MAX_SCANNED_MESSAGES {
            return Ok((attachments, page.next.is_some()));
        }
        let Some(next) = page.next else {
            return Ok((attachments, false));
        };
        if !seen_cursors.insert(next.clone()) {
            return Err(CallError::InvalidResult);
        }
        cursor = Some(next);
    }

    Ok((attachments, false))
}

async fn resolve_attachment(
    target: MessageRef,
    attachment_id: u64,
) -> Result<AttachmentRefInfo, CallError> {
    let message = discord_message::get(target.clone())
        .await
        .map_err(map_discord_error)?;
    if message.id != target.message || message.channel != target.channel {
        return Err(CallError::InvalidResult);
    }
    let metadata = message
        .body
        .ok_or(CallError::Unavailable)?
        .attachments
        .into_iter()
        .find(|attachment| attachment.id == attachment_id)
        .ok_or(CallError::NotFound)?;
    Ok(AttachmentRefInfo {
        reference: AttachmentRef {
            message: target,
            attachment: attachment_id,
        },
        metadata,
    })
}

async fn read_attachment(
    reference: AttachmentRef,
    expected_length: u64,
) -> Result<Vec<u8>, CallError> {
    if expected_length > MAX_ATTACHMENT_BYTES {
        return Err(CallError::LimitExceeded);
    }
    let bytes = attachment_client(&reference)
        .read_bytes(
            AttachmentId::new(reference.attachment),
            MAX_ATTACHMENT_BYTES as usize,
        )
        .await
        .map_err(map_discord_error)?
        .bytes;
    if bytes.len() as u64 != expected_length {
        return Err(CallError::InvalidResult);
    }
    Ok(bytes)
}

fn attachment_client(reference: &AttachmentRef) -> DiscordAttachments {
    DiscordAttachments::new(
        ChannelId::new(reference.message.channel),
        MessageId::new(reference.message.message),
    )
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

impl Guest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![ToolDefinition {
            id: tool_id(),
            description: "listで会話Channelの最近の添付を探し、readでUTF-8テキストを最大32 KiBずつ読み、attachで対応ファイルまたは画像を次のLM入力へ渡します。readとattachにはlistが返すChannel ID・Message ID・添付IDを指定します。".to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "operation": {"type": "string", "enum": ["list", "read", "attach"]},
                    "channel_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "省略時は会話Channel。"},
                    "message_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "readとattachで必要。listの結果から使う。"},
                    "attachment_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "readとattachで必要。listの結果から使う。"},
                    "offset": {"type": "integer", "minimum": 0, "description": "readで使うUTF-8バイト位置。前の結果のnext_offsetを指定。"}
                },
                "required": ["operation"],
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
        if id.plugin != "attachment-tools"
            || id.name != TOOL_NAME
            || !arguments.attachments.is_empty()
        {
            return Err(CallError::InvalidArgument);
        }
        let input: Input =
            serde_json::from_str(&arguments.body).map_err(|_| CallError::InvalidArgument)?;
        let context = context.ok_or(CallError::InvalidArgument)?;
        let default_channel = context.channel.ok_or(CallError::InvalidArgument)?;
        let channel = input
            .channel_id
            .as_deref()
            .map(parse_snowflake)
            .transpose()?
            .unwrap_or(default_channel);
        match input.operation.as_str() {
            "list"
                if input.attachment_id.is_none()
                    && input.message_id.is_none()
                    && input.offset.is_none() =>
            {
                let (references, truncated) = list_attachments(channel).await?;
                Ok(ToolValue {
                    body: json!({
                        "channel_id": channel.to_string(),
                        "attachments": references.iter().map(|item| attachment_json(
                            channel,
                            item.reference.message.message,
                            item.metadata.clone(),
                        )).collect::<Vec<_>>(),
                        "truncated": truncated
                    })
                    .to_string(),
                    attachments: Vec::new(),
                })
            }
            "read" if input.attachment_id.is_some() && input.message_id.is_some() => {
                let attachment_id = parse_snowflake(input.attachment_id.as_deref().unwrap())?;
                let message_id = parse_snowflake(input.message_id.as_deref().unwrap())?;
                let item = resolve_attachment(
                    MessageRef {
                        channel,
                        message: message_id,
                    },
                    attachment_id,
                )
                .await?;
                if !is_text_attachment(&item.metadata.name) {
                    return Err(CallError::Unsupported);
                }
                let name = item.metadata.name;
                let bytes = read_attachment(item.reference, item.metadata.length).await?;
                let text = std::str::from_utf8(&bytes).map_err(|_| CallError::InvalidResult)?;
                let offset = usize::try_from(input.offset.unwrap_or(0))
                    .map_err(|_| CallError::InvalidArgument)?;
                if offset > text.len() || !text.is_char_boundary(offset) {
                    return Err(CallError::InvalidArgument);
                }
                let mut end = offset.saturating_add(MAX_TEXT_READ_BYTES).min(text.len());
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                Ok(ToolValue {
                    body: json!({
                        "channel_id": channel.to_string(),
                        "message_id": message_id.to_string(),
                        "name": name,
                        "attachment_id": attachment_id.to_string(),
                        "offset": offset,
                        "next_offset": (end < text.len()).then_some(end),
                        "content": &text[offset..end]
                    })
                    .to_string(),
                    attachments: Vec::new(),
                })
            }
            "attach"
                if input.attachment_id.is_some()
                    && input.message_id.is_some()
                    && input.offset.is_none() =>
            {
                let attachment_id = parse_snowflake(input.attachment_id.as_deref().unwrap())?;
                let message_id = parse_snowflake(input.message_id.as_deref().unwrap())?;
                let item = resolve_attachment(
                    MessageRef {
                        channel,
                        message: message_id,
                    },
                    attachment_id,
                )
                .await?;
                if !is_image_attachment(&item.metadata.name, item.metadata.mime.as_deref())
                    && !is_provider_file(&item.metadata.name)
                {
                    return Err(CallError::Unsupported);
                }
                let metadata = item.metadata;
                let filename = metadata.name;
                if metadata.length > MAX_ATTACHMENT_BYTES {
                    return Err(CallError::LimitExceeded);
                }
                let data = attachment_client(&item.reference)
                    .read(AttachmentId::new(item.reference.attachment))
                    .await
                    .map_err(map_discord_error)?;
                if data.length.is_some_and(|length| length != metadata.length) {
                    return Err(CallError::InvalidResult);
                }
                Ok(ToolValue {
                    body: json!({
                        "status": "attached_to_next_request",
                        "channel_id": channel.to_string(),
                        "message_id": message_id.to_string(),
                        "attachment_id": attachment_id.to_string(),
                        "name": filename,
                        "length": metadata.length,
                        "mime": data.mime,
                        "note": "attachment_will_be_provided_to_the_model"
                    })
                    .to_string(),
                    attachments: vec![File {
                        name: filename,
                        data,
                    }],
                })
            }
            _ => Err(CallError::InvalidArgument),
        }
    }
}

export!(Plugin);
