wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-modal-builder;
        world guest {
            import nelfie:api/discord-event@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::{
    lifecycle::Guest as LifecycleGuest, lm_tool_service::Guest as ToolGuest,
};
use nelfie::api::{
    common::{CallError, Caller},
    discord_event, discord_interaction, discord_message,
    discord_types::{
        Button, ButtonTarget, DiscordError, Draft, Event, EventFilter, EventKind, Modal,
        SendMessage, TextField,
    },
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
use serde::Deserialize;
use serde_json::{Value, json};

nelfie_plugin_sdk::interaction_api!(
    ModalInteraction,
    discord_interaction,
    Draft,
    nelfie::api::discord_types::EditMessage,
    nelfie::api::discord_types::Message,
    Modal,
    DiscordError
);

const TOOL_NAME: &str = "modal-builder";
const TRIGGER_PREFIX: &str = "modal_builder:open:v1:";
const SUBMIT_PREFIX: &str = "modal_builder:submit:";
const CUSTOM_ID_LIMIT: usize = 100;
const TITLE_LIMIT: usize = 45;
const LABEL_LIMIT: usize = 45;
const INPUT_LIMIT: usize = 5;
const INPUT_LENGTH_LIMIT: u16 = 4_000;
const BUTTON_LABEL_LIMIT: usize = 80;
const MESSAGE_LIMIT: usize = 2_000;

struct Plugin;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolInput {
    operation: String,
    title: String,
    custom_id: String,
    inputs: Vec<InputSpec>,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    trigger_label: Option<String>,
    #[serde(default)]
    trigger_message: Option<String>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputSpec {
    label: String,
    custom_id: String,
    #[serde(default)]
    style: Option<String>,
    #[serde(default)]
    required: Option<bool>,
    #[serde(default)]
    max_length: Option<u16>,
}

#[derive(Clone)]
struct ModalSpec {
    title: String,
    custom_id: String,
    inputs: Vec<InputSpec>,
}

impl ModalSpec {
    fn parse(input: ToolInput) -> Result<Self, CallError> {
        let spec = Self {
            title: input.title,
            custom_id: input.custom_id,
            inputs: input.inputs,
        };
        spec.validate()?;
        Ok(spec)
    }

    fn validate(&self) -> Result<(), CallError> {
        validate_len(&self.title, TITLE_LIMIT, false)?;
        validate_len(&self.custom_id, CUSTOM_ID_LIMIT, false)?;
        if self.inputs.is_empty() || self.inputs.len() > INPUT_LIMIT {
            return Err(CallError::InvalidArgument);
        }
        for input in &self.inputs {
            validate_len(&input.label, LABEL_LIMIT, false)?;
            validate_len(&input.custom_id, CUSTOM_ID_LIMIT, false)?;
            if input
                .style
                .as_deref()
                .is_some_and(|style| style != "short" && style != "paragraph")
                || input
                    .max_length
                    .is_some_and(|length| length == 0 || length > INPUT_LENGTH_LIMIT)
            {
                return Err(CallError::InvalidArgument);
            }
        }
        Ok(())
    }

    fn stateless_trigger(&self) -> Result<String, CallError> {
        if self.inputs.iter().any(|input| input.max_length.is_some()) {
            return Err(CallError::InvalidArgument);
        }
        let fields = self
            .inputs
            .iter()
            .map(|input| {
                format!(
                    "{}{}{}{}",
                    encode_len_token(&input.label),
                    encode_len_token(&input.custom_id),
                    if input.style.as_deref() == Some("paragraph") {
                        "p"
                    } else {
                        "s"
                    },
                    if input.required.unwrap_or(true) {
                        "1"
                    } else {
                        "0"
                    }
                )
            })
            .collect::<String>();
        let trigger = format!(
            "{TRIGGER_PREFIX}{}{}{}:{fields}",
            encode_len_token(&self.title),
            encode_len_token(&self.custom_id),
            self.inputs.len()
        );
        validate_len(&trigger, CUSTOM_ID_LIMIT, false)?;
        Ok(trigger)
    }

    fn submit_id(&self) -> Result<String, CallError> {
        let id = format!("{SUBMIT_PREFIX}{}", self.custom_id);
        validate_len(&id, CUSTOM_ID_LIMIT, false)?;
        Ok(id)
    }

    fn fields_json(&self) -> Vec<Value> {
        self.inputs
            .iter()
            .map(|input| {
                json!({
                    "id": input.custom_id,
                    "label": input.label,
                    "required": input.required.unwrap_or(true),
                    "paragraph": input.style.as_deref() == Some("paragraph"),
                    "max_length": input.max_length,
                })
            })
            .collect()
    }

    fn modal(&self, id: String) -> Modal {
        Modal {
            id,
            title: self.title.clone(),
            fields: self
                .inputs
                .iter()
                .map(|input| TextField {
                    id: input.custom_id.clone(),
                    label: input.label.clone(),
                    required: input.required.unwrap_or(true),
                    paragraph: input.style.as_deref() == Some("paragraph"),
                    max_length: input.max_length,
                })
                .collect(),
        }
    }
}

fn validate_len(value: &str, maximum: usize, allow_empty: bool) -> Result<(), CallError> {
    let length = value.chars().count();
    if (!allow_empty && length == 0) || length > maximum {
        Err(CallError::InvalidArgument)
    } else {
        Ok(())
    }
}

fn encode_len_token(value: &str) -> String {
    format!("{}:{value}", value.chars().count())
}

fn decode_len_token(input: &str, offset: &mut usize) -> Result<String, ()> {
    let rest = input.get(*offset..).ok_or(())?;
    let separator = rest.find(':').ok_or(())?;
    let length = rest[..separator].parse::<usize>().map_err(|_| ())?;
    let start = (*offset).checked_add(separator + 1).ok_or(())?;
    let remaining = input.get(start..).ok_or(())?;
    let end = if length == 0 {
        start
    } else {
        let mut count = 0;
        let mut end = start;
        for (index, character) in remaining.char_indices() {
            count += 1;
            end = start + index + character.len_utf8();
            if count == length {
                break;
            }
        }
        if count != length {
            return Err(());
        }
        end
    };
    *offset = end;
    Ok(input[start..end].to_owned())
}

fn decode_trigger(value: &str) -> Result<Option<(ModalSpec, String)>, ()> {
    let Some(body) = value.strip_prefix(TRIGGER_PREFIX) else {
        return Ok(None);
    };
    if value.chars().count() > CUSTOM_ID_LIMIT {
        return Err(());
    }
    let mut offset = 0;
    let title = decode_len_token(body, &mut offset)?;
    let custom_id = decode_len_token(body, &mut offset)?;
    let rest = body.get(offset..).ok_or(())?;
    let separator = rest.find(':').ok_or(())?;
    let count = rest[..separator].parse::<usize>().map_err(|_| ())?;
    offset = offset.checked_add(separator + 1).ok_or(())?;
    if !(1..=INPUT_LIMIT).contains(&count) {
        return Err(());
    }

    let mut inputs = Vec::with_capacity(count);
    for _ in 0..count {
        let label = decode_len_token(body, &mut offset)?;
        let input_id = decode_len_token(body, &mut offset)?;
        let style = match body.get(offset..offset + 1).ok_or(())? {
            "s" => "short",
            "p" => "paragraph",
            _ => return Err(()),
        };
        offset += 1;
        let required = match body.get(offset..offset + 1).ok_or(())? {
            "1" => true,
            "0" => false,
            _ => return Err(()),
        };
        offset += 1;
        inputs.push(InputSpec {
            label,
            custom_id: input_id,
            style: Some(style.to_owned()),
            required: Some(required),
            max_length: None,
        });
    }
    if offset != body.len() {
        return Err(());
    }
    let spec = ModalSpec {
        title,
        custom_id,
        inputs,
    };
    spec.validate().map_err(|_| ())?;
    let submit_id = spec.submit_id().map_err(|_| ())?;
    Ok(Some((spec, submit_id)))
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

fn discord_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
        DiscordError::InteractionExpired | DiscordError::AlreadyResponded => {
            CallError::InvalidResult
        }
    }
}

fn optional_event_error(error: &DiscordError) -> bool {
    matches!(
        error,
        DiscordError::Call(
            CallError::NotDeclared
                | CallError::PermissionDenied
                | CallError::NotFound
                | CallError::Unavailable
        )
    )
}

fn tool_id() -> ToolId {
    ToolId {
        plugin: "modal-builder".to_owned(),
        name: TOOL_NAME.to_owned(),
    }
}

fn tool_schema() -> String {
    json!({
        "type": "object",
        "properties": {
            "operation": {"type": "string", "enum": ["build_modal", "build_and_send_trigger"]},
            "channel_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "build_and_send_trigger の送信先。省略時は会話Channel。"},
            "title": {"type": "string", "maxLength": TITLE_LIMIT},
            "custom_id": {"type": "string", "maxLength": CUSTOM_ID_LIMIT, "description": "回答を chat に渡すModal ID。"},
            "inputs": {
                "type": "array",
                "minItems": 1,
                "maxItems": INPUT_LIMIT,
                "items": {
                    "type": "object",
                    "properties": {
                        "label": {"type": "string", "maxLength": LABEL_LIMIT},
                        "custom_id": {"type": "string", "maxLength": CUSTOM_ID_LIMIT},
                        "style": {"type": "string", "enum": ["short", "paragraph"]},
                        "required": {"type": "boolean"},
                        "max_length": {"type": "integer", "minimum": 1, "maximum": INPUT_LENGTH_LIMIT, "description": "build_modalのみ。無状態Triggerではcustom_idのサイズ制限のため利用できません。"}
                    },
                    "required": ["label", "custom_id"],
                    "additionalProperties": false
                }
            },
            "trigger_label": {"type": "string", "maxLength": BUTTON_LABEL_LIMIT},
            "trigger_message": {"type": "string", "maxLength": MESSAGE_LIMIT}
        },
        "required": ["operation", "title", "custom_id", "inputs"],
        "additionalProperties": false
    })
    .to_string()
}

async fn invoke_tool(
    input: ToolInput,
    context: Option<ToolContext>,
) -> Result<ToolValue, CallError> {
    let operation = input.operation.clone();
    if operation != "build_modal" && operation != "build_and_send_trigger" {
        return Err(CallError::InvalidArgument);
    }
    let channel_id = input.channel_id.clone();
    let trigger_label = input
        .trigger_label
        .clone()
        .unwrap_or_else(|| "Open modal".to_owned());
    let trigger_message = input
        .trigger_message
        .clone()
        .unwrap_or_else(|| "フォームを入力するには、下のボタンを押してください。".to_owned());
    let spec = ModalSpec::parse(input)?;

    let result = match operation.as_str() {
        "build_modal" => json!({
            "status": "ok",
            "operation": operation,
            "modal": {
                "id": spec.custom_id,
                "title": spec.title,
                "fields": spec.fields_json(),
            },
            "note": "フォーム定義のみです。Discordで開くには build_and_send_trigger を使ってください。"
        }),
        "build_and_send_trigger" => {
            validate_len(&trigger_label, BUTTON_LABEL_LIMIT, false)?;
            validate_len(&trigger_message, MESSAGE_LIMIT, true)?;
            let channel = channel_id
                .as_deref()
                .map(parse_snowflake)
                .transpose()?
                .or_else(|| context.as_ref().and_then(|context| context.channel))
                .ok_or(CallError::InvalidArgument)?;
            let button_id = spec.stateless_trigger()?;
            let submit_id = spec.submit_id()?;
            let message = discord_message::send(
                channel,
                SendMessage {
                    body: Draft {
                        text: trigger_message,
                        embeds: Vec::new(),
                        attachments: Vec::new(),
                        buttons: vec![vec![Button {
                            label: trigger_label,
                            target: ButtonTarget::CustomId(button_id.clone()),
                            disabled: false,
                        }]],
                        mentions: None,
                    },
                    reply: None,
                    tts: false,
                    poll: None,
                    stickers: Vec::new(),
                },
            )
            .await
            .map_err(discord_error)?;
            json!({
                "status": "posted",
                "operation": operation,
                "channel_id": message.channel.to_string(),
                "message_id": message.id.to_string(),
                "trigger_custom_id": button_id,
                "modal_custom_id": submit_id,
                "note": "ボタンを押すと入力フォームが開き、送信後に回答が会話へ渡されます。"
            })
        }
        _ => return Err(CallError::InvalidArgument),
    };
    Ok(ToolValue {
        body: result.to_string(),
        attachments: Vec::new(),
    })
}

impl LifecycleGuest for Plugin {
    async fn run() -> Result<(), CallError> {
        let mut subscription = match discord_event::subscribe(EventFilter {
            kinds: vec![EventKind::ButtonInvoked],
            channels: Vec::new(),
        })
        .await
        {
            Ok(subscription) => subscription,
            Err(error) if optional_event_error(&error) => return Ok(()),
            Err(error) => return Err(discord_error(error)),
        };

        while let Some(event) = subscription.events.next().await {
            let Event::ButtonInvoked(event) = event else {
                continue;
            };
            let interaction = ModalInteraction::new(event.id.clone());
            let decoded = match decode_trigger(&event.custom_id) {
                Ok(Some(decoded)) => decoded,
                Ok(None) => continue,
                Err(()) => {
                    let _ = interaction
                        .respond(
                            Draft {
                                text:
                                    "このフォームは開けません。新しいフォームを作成してください。"
                                        .to_owned(),
                                embeds: Vec::new(),
                                attachments: Vec::new(),
                                buttons: Vec::new(),
                                mentions: None,
                            },
                            true,
                        )
                        .await;
                    continue;
                }
            };
            let (spec, submit_id) = decoded;
            if interaction.modal_open(spec.modal(submit_id)).await.is_err() {
                let _ = interaction
                    .respond(
                        Draft {
                            text:
                                "フォームを開けませんでした。PluginのScope承認を確認してください。"
                                    .to_owned(),
                            embeds: Vec::new(),
                            attachments: Vec::new(),
                            buttons: Vec::new(),
                            mentions: None,
                        },
                        true,
                    )
                    .await;
            }
        }
        Ok(())
    }
}

impl ToolGuest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![ToolDefinition {
            id: tool_id(),
            description: "Discordの入力フォームを組み立てます。build_modalは定義だけを返し、build_and_send_triggerは短い無状態ボタンを投稿します。回答は送信後に会話へ渡されます。Triggerではmax_lengthを指定できません。"
                .to_owned(),
            input_schema: tool_schema(),
            accepts_attachments: false,
        }])
    }

    async fn invoke(
        _requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        if id.plugin != "modal-builder" || id.name != TOOL_NAME || !arguments.attachments.is_empty()
        {
            return Err(CallError::InvalidArgument);
        }
        let input: ToolInput =
            serde_json::from_str(&arguments.body).map_err(|_| CallError::InvalidArgument)?;
        invoke_tool(input, context).await
    }
}

export!(Plugin);
