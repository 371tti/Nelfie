wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:provider-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/dynamic-handler@0.2.0;
            export nelfie:api/lm-provider-catalog@0.2.0;
            export nelfie:api/lm-provider-generation@0.2.0;
            export nelfie:api/lm-provider-image-generate@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::{
    dynamic_handler, lm_provider_catalog, lm_provider_generation, lm_provider_image_generate,
    lm_tool_service,
};
use nelfie::api::{
    common::{CallError, Caller},
    dynamic_types::{Error, Request},
    lm_tool,
    lm_types::{
        Capability, Content, FinishReason, Generation, GenerationEvent, GenerationResult,
        ImageRequest, InputItem, Modality, Model, ModelPage, OutputItem, ProviderError, Task,
        ToolCall, ToolContext, ToolDefinition, ToolId, ToolValue,
    },
    plugin_config,
};

struct Probe;

fn config_flag(config: &str, key: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(config)
        .ok()
        .and_then(|value| value.get(key).and_then(serde_json::Value::as_bool))
        .unwrap_or_default()
}

fn fixture_model(id: &str, name: &str, rate_cost: u64) -> Model {
    Model {
        id: id.to_owned(),
        name: name.to_owned(),
        rate_cost,
        capabilities: vec![Capability {
            task: Task::Generate,
            inputs: vec![Modality::Text, Modality::File],
            outputs: vec![Modality::Text],
            native_streaming: false,
            tools: true,
            structured_output: true,
            max_input_tokens: None,
            max_output_tokens: None,
        }],
    }
}

fn fixture_image_model(id: &str, name: &str, rate_cost: u64) -> Model {
    Model {
        id: id.to_owned(),
        name: name.to_owned(),
        rate_cost,
        capabilities: vec![Capability {
            task: Task::ImageGenerate,
            inputs: vec![Modality::Text],
            outputs: vec![Modality::Image],
            native_streaming: false,
            tools: false,
            structured_output: false,
            max_input_tokens: None,
            max_output_tokens: None,
        }],
    }
}

fn attachment_file(name: &str, contents: &'static [u8]) -> nelfie::api::common::File {
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    let length = contents.len() as u64;
    let contents = contents.to_vec();
    wit_bindgen::spawn_local(async move {
        let written = writer.write_all(contents).await.is_empty();
        drop(writer);
        let _ = completion
            .write(if written {
                Ok(())
            } else {
                Err(CallError::Internal)
            })
            .await;
    });
    nelfie::api::common::File {
        name: name.to_owned(),
        data: nelfie::api::common::Binary {
            mime: "text/plain".to_owned(),
            length: Some(length),
            bytes,
            done,
        },
    }
}

async fn invoke_tool(
    plugin: &str,
    name: &str,
    body: impl Into<String>,
    context: &ToolContext,
) -> Result<ToolValue, CallError> {
    lm_tool::invoke(
        ToolId {
            plugin: plugin.to_owned(),
            name: name.to_owned(),
        },
        ToolValue {
            body: body.into(),
            attachments: Vec::new(),
        },
        Some(context.clone()),
    )
    .await
}

fn fixture_image() -> nelfie::api::common::Binary {
    let contents = b"\x89PNG\r\n\x1a\n".to_vec();
    let length = contents.len() as u64;
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let written = writer.write_all(contents).await.is_empty();
        drop(writer);
        let _ = completion
            .write(if written {
                Ok(())
            } else {
                Err(CallError::Internal)
            })
            .await;
    });
    nelfie::api::common::Binary {
        mime: "image/png".to_owned(),
        length: Some(length),
        bytes,
        done,
    }
}

impl dynamic_handler::Guest for Probe {
    async fn handle(requester: Caller, request: Request) -> Result<Vec<u8>, Error> {
        if requester.guild != 1
            || requester.plugin.id != "consumer"
            || requester.activation == 0
            || requester.plugin.wasm_sha256.len() != 64
        {
            return Err(Error::Call(CallError::InvalidArgument));
        }
        if nelfie_plugin_sdk::decode_cbor::<u64>(&request.payload)
            .map_err(|_| Error::InvalidPayload)?
            != 1
        {
            return Err(Error::Call(CallError::InvalidArgument));
        }
        if plugin_config::get().await.map_err(Error::Call)? == r#"{"route":"provider"}"# {
            nelfie_plugin_sdk::encode_cbor(&true).map_err(|_| Error::InvalidResponse)
        } else {
            Ok(vec![0x01])
        }
    }
}

impl lm_provider_catalog::Guest for Probe {
    async fn list_models(after: Option<String>, limit: u16) -> Result<ModelPage, ProviderError> {
        if !matches!(after.as_deref(), None | Some("first")) || !(1..=100).contains(&limit) {
            return Err(ProviderError::Call(CallError::InvalidArgument));
        }
        let config = plugin_config::get().await.map_err(ProviderError::Call)?;
        let mut models = vec![
            fixture_model("fixture-model", "Fixture Model", 1),
            fixture_model("fixture-model-alt", "Fixture Model Alt", 2),
        ];
        if config_flag(&config, "image_models") {
            models.extend([
                fixture_image_model("fixture-image-model", "Fixture Image Model", 2),
                fixture_image_model("fixture-image-model-alt", "Fixture Image Model Alt", 3),
            ]);
        }
        Ok(ModelPage { models, next: None })
    }
}

impl lm_provider_image_generate::Guest for Probe {
    async fn generate(request: ImageRequest) -> Result<nelfie::api::common::Binary, ProviderError> {
        if !matches!(
            request.model.as_str(),
            "fixture-image-model" | "fixture-image-model-alt"
        ) || request.prompt.trim().is_empty()
        {
            return Err(ProviderError::ModelNotFound);
        }
        Ok(fixture_image())
    }
}

impl lm_provider_generation::Guest for Probe {
    async fn generate(
        mut request: Generation,
    ) -> Result<
        (
            wit_bindgen::StreamReader<GenerationEvent>,
            wit_bindgen::FutureReader<Result<GenerationResult, ProviderError>>,
        ),
        ProviderError,
    > {
        let config = plugin_config::get().await.map_err(ProviderError::Call)?;
        let attachment_tool = config_flag(&config, "tool_attachments");
        let tool_path = config_flag(&config, "tool_path");
        if !matches!(
            request.model.as_str(),
            "fixture-model" | "fixture-model-alt"
        ) {
            return Err(ProviderError::ModelNotFound);
        }
        let generation_model = request.model.clone();
        if !request
            .input
            .iter()
            .any(|item| matches!(item, InputItem::User(_)))
        {
            return Err(ProviderError::CapabilityMismatch);
        }
        let has_tool_call = request
            .input
            .iter()
            .any(|item| matches!(item, InputItem::ToolCall(_)));
        let last_user = request.input.iter().rev().find_map(|item| match item {
            InputItem::User(parts) => parts.iter().rev().find_map(|part| match part {
                Content::Text(text) => Some(text.clone()),
                _ => None,
            }),
            _ => None,
        });
        let cron_tool_result = request.input.iter().any(|item| {
            matches!(item, InputItem::ToolResult(result)
                if result.id == "cron-probe-call"
                    && result.value.body.contains("\"operation\":\"create\""))
        });
        let cron_tool_call = last_user.as_deref() == Some("cron-tool-create") && !cron_tool_result;
        if attachment_tool
            && last_user.as_deref() == Some("tool-loop")
            && !request.input.iter().any(|item| {
                matches!(item, InputItem::Instruction(text) if text == "guild prompt fixture")
            })
        {
            return Err(ProviderError::Call(CallError::InvalidResult));
        }
        let mut tool_result = false;
        let mut tool_result_attachment = false;
        let mut user_attachment_count = 0;
        for item in &mut request.input {
            match item {
                InputItem::User(parts)
                    if attachment_tool
                        && last_user.as_deref() == Some("tool-loop")
                        && !has_tool_call =>
                {
                    for part in parts.iter_mut() {
                        if let Content::File(file) =
                            std::mem::replace(part, Content::Text(String::new()))
                        {
                            user_attachment_count += 1;
                            if file.name != "input.txt"
                                || file.data.mime != "text/plain"
                                || file.data.length != Some(15)
                            {
                                return Err(ProviderError::Call(CallError::InvalidResult));
                            }
                            if file.data.bytes.collect().await != b"tool-input-data" {
                                return Err(ProviderError::Call(CallError::InvalidResult));
                            }
                            if file.data.done.await.is_err() {
                                return Err(ProviderError::Call(CallError::InvalidResult));
                            }
                        }
                    }
                }
                InputItem::ToolResult(result) if result.value.body == r#"{"result":"found"}"# => {
                    tool_result = true;
                    if attachment_tool && last_user.as_deref() == Some("tool-loop") {
                        if result.value.attachments.len() != 1 {
                            return Err(ProviderError::Call(CallError::InvalidResult));
                        }
                        let file = result.value.attachments.remove(0);
                        let expected = if tool_path {
                            &b"abc"[..]
                        } else {
                            &b"tool-data"[..]
                        };
                        if file.name != "tool-result.txt"
                            || file.data.mime != "text/plain"
                            || file.data.length != Some(expected.len() as u64)
                            || file.data.bytes.collect().await != expected
                            || file.data.done.await.is_err()
                        {
                            return Err(ProviderError::Call(CallError::InvalidResult));
                        }
                        tool_result_attachment = true;
                    }
                }
                _ => {}
            }
        }
        if last_user.as_deref() == Some("tool-loop")
            && attachment_tool
            && !has_tool_call
            && user_attachment_count != 1
        {
            return Err(ProviderError::Call(CallError::InvalidResult));
        }
        let user_texts = request
            .input
            .iter()
            .filter_map(|item| match item {
                InputItem::User(parts) | InputItem::Assistant(parts) => Some(parts),
                _ => None,
            })
            .flat_map(|parts| parts.iter())
            .filter_map(|part| match part {
                Content::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        if let Some(modal) = last_user
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .filter(|input| input["type"] == "modal_submit")
            && (modal["modal_custom_id"] != "feedback"
                || modal["guild_id"] != "7"
                || modal["channel_id"] != "10"
                || modal["respondent_user_id"] != "100"
                || modal["fields"]["answer"] != "modal response fixture"
                || generation_model != "fixture-model-alt"
                || !user_texts.contains(&"seed")
                || !user_texts.contains(&"model-selection-check")
                || user_texts.contains(&"chat-isolation-check")
                || user_texts.contains(&"model-isolation-check"))
        {
            return Err(ProviderError::Call(CallError::InvalidResult));
        }
        if last_user.as_deref() == Some("tool-loop") && has_tool_call && !tool_result {
            return Err(ProviderError::Call(CallError::InvalidResult));
        }
        if last_user.as_deref() == Some("tool-loop")
            && attachment_tool
            && tool_result
            && !tool_result_attachment
        {
            return Err(ProviderError::Call(CallError::InvalidResult));
        }
        let chat_response = if request.input.iter().any(
            |item| matches!(item, InputItem::Instruction(text) if text.contains("Decide whether to respond")),
        ) {
            Some("respond")
        } else {
            match last_user.as_deref() {
            Some(text) if text.contains("reaction-context-check") => Some(
                if text.contains("added reaction") && text.contains("message 22") {
                    "reaction context used"
                } else {
                    "reaction context missing"
                },
            ),
            Some(text) if text.contains("reaction-context-after-clear") => {
                if text.contains("added reaction") {
                    Some("reaction remained after clear")
                } else {
                    Some("reaction cleared")
                }
            }
            Some("thread-delete-reset-check") => {
                if user_texts.contains(&"thread-session-seed") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("thread session reset")
            }
            Some("thread-session-seed") => Some("thread session seeded"),
            Some("seed") => Some("reply:seed"),
            Some("message-20") => Some("reply:message-20"),
            Some("parent-private") => {
                if user_texts.contains(&"child-private") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("reply:parent-private")
            }
            Some("child-private") => {
                if user_texts.contains(&"parent-private") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("reply:child-private")
            }
            Some("parent-check") => {
                if !user_texts.contains(&"parent-private") || user_texts.contains(&"child-private")
                {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("parent branch retained only its own turn")
            }
            Some("child-check") => {
                if !user_texts.contains(&"child-private") || user_texts.contains(&"parent-private")
                {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("child branch retained only its own turn")
            }
            Some("after-failure") => {
                if user_texts.contains(&"fail-turn") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("failed turn was not committed")
            }
            Some("after-cancel") => {
                if user_texts.contains(&"cancel-me") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("cancelled turn was not committed")
            }
            Some("chat-history-check") => {
                if !user_texts.contains(&"seed") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("conversation retained")
            }
            Some("chat-isolation-check") => {
                if user_texts.contains(&"seed") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("user isolated")
            }
            Some("model-isolation-check") => {
                if generation_model != "fixture-model" {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("user isolated model")
            }
            Some("chat-reset-check") => {
                if user_texts.contains(&"seed") {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("history reset")
            }
            Some("model-selection-check") => {
                if generation_model != "fixture-model-alt" {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("selected model used")
            }
            Some("prompt-selection-check") => {
                if !request.input.iter().any(
                    |item| matches!(item, InputItem::Instruction(text) if text == "channel prompt fixture"),
                ) {
                    return Err(ProviderError::Call(CallError::InvalidResult));
                }
                Some("channel prompt applied")
            }
            Some("tool-loop") if !tool_result => None,
            Some("tool-loop") => Some("tool loop completed"),
            Some("cron-tool-create") if cron_tool_result => Some("cron tool completed"),
            Some("cron-tool-create") => None,
            _ => None,
            }
        };
        if last_user.as_deref() == Some("fail-turn") {
            let (writer, events) = wit_stream::new::<GenerationEvent>();
            drop(writer);
            let (completion, done) = wit_future::new(|| Err(ProviderError::Upstream));
            wit_bindgen::spawn_local(async move {
                let _ = completion.write(Err(ProviderError::Upstream)).await;
            });
            return Ok((events, done));
        }
        if last_user.as_deref() == Some("cancel-me") {
            let (writer, events) = wit_stream::new::<GenerationEvent>();
            drop(writer);
            let (completion, done) = wit_future::new(|| Err(ProviderError::Upstream));
            wit_bindgen::spawn_local(async move {
                futures_util::future::pending::<()>().await;
                let _ = completion.write(Err(ProviderError::Upstream)).await;
            });
            return Ok((events, done));
        }
        let path_tool_call = match last_user.as_deref() {
            Some(
                query
                @ ("tool-path-denied-scope" | "tool-path-cross-guild" | "tool-path-oversized"),
            ) => Some(ToolCall {
                id: "fixture-call-1".to_owned(),
                tool: ToolId {
                    plugin: "fixture".to_owned(),
                    name: "lookup".to_owned(),
                },
                arguments: serde_json::json!({"query": query}).to_string(),
            }),
            _ => None,
        };
        let tool_call = (last_user.as_deref() == Some("tool-loop") && !tool_result)
            || cron_tool_call
            || path_tool_call.is_some();
        let binary_output = matches!(
            request.input.first(),
            Some(InputItem::User(parts))
                if matches!(parts.first(), Some(Content::Text(text)) if text == "binary-output")
        );
        let mut image_input = None;
        if let Some(InputItem::User(parts)) = request.input.first_mut()
            && matches!(parts.first(), Some(Content::Image(_)))
        {
            let Content::Image(binary) = parts.remove(0) else {
                unreachable!();
            };
            image_input = Some(binary);
        }
        if let Some(image) = image_input {
            let bytes = image.bytes.collect().await;
            if bytes != [0x89, b'P', b'N', b'G'] {
                return Err(ProviderError::Call(CallError::InvalidResult));
            }
            if image.done.await.is_err() {
                return Err(ProviderError::Call(CallError::InvalidResult));
            }
        }
        let output = if binary_output {
            let (mut writer, bytes) = wit_stream::new::<u8>();
            let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
            wit_bindgen::spawn_local(async move {
                let _ = writer.write_all(vec![0x89, b'P', b'N', b'G']).await;
                drop(writer);
                let _ = completion.write(Ok(())).await;
            });
            Content::Image(nelfie::api::common::Binary {
                mime: "image/png".to_owned(),
                length: Some(4),
                bytes,
                done,
            })
        } else {
            Content::Text(chat_response.unwrap_or("fixture response").to_owned())
        };
        let output_item = if tool_call {
            OutputItem::ToolCall(ToolCall {
                id: if let Some(call) = &path_tool_call {
                    call.id.clone()
                } else if cron_tool_call {
                    "cron-probe-call".to_owned()
                } else {
                    "fixture-call-1".to_owned()
                },
                tool: if let Some(call) = &path_tool_call {
                    call.tool.clone()
                } else if cron_tool_call {
                    ToolId {
                        plugin: "cron".to_owned(),
                        name: "cron-tool".to_owned(),
                    }
                } else {
                    ToolId {
                        plugin: "fixture".to_owned(),
                        name: "lookup".to_owned(),
                    }
                },
                arguments: if let Some(call) = &path_tool_call {
                    call.arguments.clone()
                } else if cron_tool_call {
                    r#"{"operation":"create","guild_id":"7","channel_id":"10","schedule":"0 0 1 1 *","prompt":"from cron tool"}"#.to_owned()
                } else {
                    r#"{"query":"fixture"}"#.to_owned()
                },
            })
        } else if let Some(text) = chat_response.as_ref() {
            OutputItem::Message(vec![Content::Text(text.to_string())])
        } else {
            OutputItem::Message(vec![output])
        };
        let output_events = if tool_call {
            Vec::new()
        } else if let Some(text) = chat_response.as_ref() {
            vec![GenerationEvent::TextDelta(text.to_string())]
        } else {
            vec![
                GenerationEvent::TextDelta("fixture ".to_owned()),
                GenerationEvent::TextDelta("response".to_owned()),
            ]
        };
        let reason = if tool_call {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };
        let (mut writer, events) = wit_stream::new::<GenerationEvent>();
        let (completion, done) = wit_future::new(|| Err(ProviderError::Upstream));
        wit_bindgen::spawn_local(async move {
            let written =
                output_events.is_empty() || writer.write_all(output_events).await.is_empty();
            drop(writer);
            let result = if written {
                Ok(GenerationResult {
                    model: generation_model,
                    output: vec![output_item],
                    reason,
                    usage: None,
                })
            } else {
                Err(ProviderError::Call(CallError::Cancelled))
            };
            let _ = completion.write(result).await;
        });
        Ok((events, done))
    }
}

impl lm_tool_service::Guest for Probe {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        let config = plugin_config::get().await?;
        let attachment_tool = config_flag(&config, "tool_attachments");
        Ok(vec![ToolDefinition {
            id: ToolId {
                plugin: "fixture".to_owned(),
                name: "lookup".to_owned(),
            },
            description: "Look up a fixture value".to_owned(),
            input_schema: r#"{"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}"#.to_owned(),
            accepts_attachments: attachment_tool,
        }])
    }

    async fn invoke(
        requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        let config = plugin_config::get().await?;
        let attachment_tool = config_flag(&config, "tool_attachments");
        let tool_path = config_flag(&config, "tool_path");
        let input: serde_json::Value =
            serde_json::from_str(&arguments.body).map_err(|_| CallError::InvalidArgument)?;
        let query = input["query"].as_str().ok_or(CallError::InvalidArgument)?;
        let expected_attachments = usize::from(attachment_tool && query == "fixture");
        if !matches!(requester.guild, 1 | 7)
            || !matches!(requester.plugin.id.as_str(), "consumer" | "lm-chat")
            || requester.activation == 0
            || id.plugin != "fixture"
            || id.name != "lookup"
            || (!tool_path && query != "fixture")
            || arguments.attachments.len() != expected_attachments
        {
            return Err(CallError::Conflict);
        }
        if config_flag(&config, "verify_tool_context")
            && !context.as_ref().is_some_and(|context| {
                context.channel == Some(10)
                    && context.message == Some(if tool_path { 21 } else { 11 })
                    && context.user == Some(12)
            })
        {
            return Err(CallError::Conflict);
        }
        let mut result_attachments = Vec::new();
        if expected_attachments == 1 {
            let file = arguments.attachments.into_iter().next().unwrap();
            if file.name != "input.txt"
                || file.data.mime != "text/plain"
                || file.data.length != Some(15)
                || file.data.bytes.collect().await != b"tool-input-data"
                || file.data.done.await.is_err()
            {
                return Err(CallError::Conflict);
            }
            result_attachments.push(attachment_file(
                "tool-result.txt",
                if tool_path { b"abc" } else { b"tool-data" },
            ));
        }
        if tool_path {
            let context = context.as_ref().ok_or(CallError::InvalidArgument)?;
            match query {
                "tool-path-denied-scope" => {
                    let result = invoke_tool(
                        "discord-tools",
                        "recent-messages",
                        r#"{"channel_id":"10","limit":1}"#,
                        context,
                    )
                    .await;
                    return if matches!(result, Err(CallError::PermissionDenied)) {
                        Err(CallError::PermissionDenied)
                    } else {
                        Err(CallError::InvalidResult)
                    };
                }
                "tool-path-cross-guild" => {
                    let result = invoke_tool(
                        "discord-tools",
                        "discord",
                        r#"{"operation":"fetch_message","channel_id":"88","message_id":"21"}"#,
                        context,
                    )
                    .await;
                    return if matches!(result, Err(CallError::NotFound)) {
                        Err(CallError::NotFound)
                    } else {
                        Err(CallError::InvalidResult)
                    };
                }
                "tool-path-oversized" => {
                    let result = invoke_tool(
                        "attachment-tools",
                        "file",
                        r#"{"operation":"attach","message_id":"22","attachment_id":"502"}"#,
                        context,
                    )
                    .await;
                    return if matches!(result, Err(CallError::LimitExceeded)) {
                        Err(CallError::LimitExceeded)
                    } else {
                        Err(CallError::InvalidResult)
                    };
                }
                "fixture" => {}
                _ => return Err(CallError::InvalidArgument),
            }

            let fetched = invoke_tool(
                "discord-tools",
                "discord",
                r#"{"operation":"fetch_message","message_id":"21"}"#,
                context,
            )
            .await?;
            let fetched: serde_json::Value =
                serde_json::from_str(&fetched.body).map_err(|_| CallError::InvalidResult)?;
            if fetched["operation"] != "fetch_message"
                || fetched["message"]["id"] != "21"
                || fetched["message"]["channel_id"] != "10"
                || fetched["message"]["body"]["attachments"][0]["id"] != "501"
            {
                return Err(CallError::InvalidResult);
            }

            let attached = invoke_tool(
                "attachment-tools",
                "file",
                r#"{"operation":"attach","message_id":"21","attachment_id":"501"}"#,
                context,
            )
            .await?;
            let metadata: serde_json::Value =
                serde_json::from_str(&attached.body).map_err(|_| CallError::InvalidResult)?;
            if metadata["status"] != "attached_to_next_request"
                || metadata["name"] != "existing.txt"
                || metadata["length"] != 3
                || metadata["mime"] != "text/plain"
                || attached.attachments.len() != 1
            {
                return Err(CallError::InvalidResult);
            }
            let file = attached.attachments.into_iter().next().unwrap();
            if file.name != "existing.txt"
                || file.data.mime != "text/plain"
                || file.data.length != Some(3)
                || file.data.bytes.collect().await != b"abc"
                || file.data.done.await.is_err()
            {
                return Err(CallError::InvalidResult);
            }

            let posted = invoke_tool(
                "discord-reply",
                "send",
                r#"{"content":"File reviewed.","reply_to":"request","mention":"request_author"}"#,
                context,
            )
            .await?;
            let posted: serde_json::Value =
                serde_json::from_str(&posted.body).map_err(|_| CallError::InvalidResult)?;
            if posted["status"] != "posted"
                || posted["channel_id"] != "10"
                || posted["reply_to"] != context.message.unwrap_or_default().to_string()
                || posted["mention_user_id"] != context.user.unwrap_or_default().to_string()
            {
                return Err(CallError::InvalidResult);
            }
        }
        Ok(ToolValue {
            body: r#"{"result":"found"}"#.to_owned(),
            attachments: result_attachments,
        })
    }
}

export!(Probe);
