wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:openai-provider-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/lm-provider-catalog@0.2.0;
            import nelfie:api/lm-provider-generation@0.2.0;
            import nelfie:api/lm-provider-image-generate@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::{Binary, CallError as ProviderCallError, File};
use nelfie::api::lm_types::{
    Content, FinishReason, Generation, GenerationEvent, ImageRequest, InputItem, ModelPage,
    OutputFormat, OutputItem, ProviderError, ToolCall, ToolChoice, ToolDefinition, ToolId,
    ToolOutput, ToolValue,
};
use nelfie::api::{
    lm_provider_catalog, lm_provider_generation, lm_provider_image_generate, plugin_config,
};

struct Probe;

fn image_file() -> File {
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(ProviderCallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let written = writer.write_all(b"image".to_vec()).await.is_empty();
        drop(writer);
        let _ = completion
            .write(if written {
                Ok(())
            } else {
                Err(ProviderCallError::Internal)
            })
            .await;
    });
    File {
        name: "fixture.png".to_owned(),
        data: Binary {
            mime: "image/png".to_owned(),
            length: Some(5),
            bytes,
            done,
        },
    }
}

fn invalid() -> CallError {
    CallError::InvalidResult
}

fn generation(format: OutputFormat, tools: Vec<ToolDefinition>, choice: ToolChoice) -> Generation {
    Generation {
        model: "text-model".to_owned(),
        input: vec![
            InputItem::Instruction("Return the requested result.".to_owned()),
            InputItem::User(vec![Content::Text("test input".to_owned())]),
        ],
        max_output_tokens: Some(64),
        temperature: Some(0.2),
        format,
        tools,
        choice,
    }
}

async fn expect_http_denial() -> Result<(), CallError> {
    let request = generation(OutputFormat::Text, Vec::new(), ToolChoice::Disabled);
    let error = match lm_provider_generation::generate(request).await {
        Err(error) => error,
        Ok((events, done)) => {
            let _ = events.collect().await;
            match done.await {
                Err(error) => error,
                Ok(_) => return Err(CallError::Conflict),
            }
        }
    };
    match error {
        ProviderError::Call(ProviderCallError::PermissionDenied) => {}
        ProviderError::Call(error) => return Err(error),
        ProviderError::ModelNotFound => return Err(CallError::NotFound),
        ProviderError::CapabilityMismatch => return Err(CallError::Unsupported),
        ProviderError::RateLimited(_) => return Err(CallError::Busy),
        ProviderError::Upstream => return Err(CallError::Unavailable),
    }
    match lm_provider_image_generate::generate(ImageRequest {
        model: "image-model".to_owned(),
        prompt: "local grant check".to_owned(),
        width: None,
        height: None,
    })
    .await
    {
        Err(ProviderError::Call(ProviderCallError::PermissionDenied)) => {}
        Err(ProviderError::Call(error)) => return Err(error),
        Err(ProviderError::ModelNotFound) => return Err(CallError::NotFound),
        Err(ProviderError::CapabilityMismatch) => return Err(CallError::Unsupported),
        Err(ProviderError::RateLimited(_)) => return Err(CallError::Busy),
        Err(ProviderError::Upstream) => return Err(CallError::Unavailable),
        Ok(_) => return Err(CallError::Conflict),
    }
    Ok(())
}

async fn expect_provider_calls() -> Result<(), CallError> {
    let ModelPage { models, next } = lm_provider_catalog::list_models(None, 10)
        .await
        .map_err(|_| invalid())?;
    if next.is_some()
        || models.len() != 2
        || models[0].id != "text-model"
        || models[1].id != "image-model"
    {
        return Err(invalid());
    }

    let tool = ToolDefinition {
        id: ToolId {
            plugin: "sample-tools".to_owned(),
            name: "lookup".to_owned(),
        },
        description: "Look up a sample value".to_owned(),
        input_schema: r#"{"type":"object","properties":{"query":{"type":"string"}},"required":["query"],"additionalProperties":false}"#.to_owned(),
        accepts_attachments: false,
    };
    let (events, done) = lm_provider_generation::generate(generation(
        OutputFormat::Text,
        vec![tool],
        ToolChoice::Auto,
    ))
    .await
    .map_err(|_| invalid())?;
    let events = events.collect().await;
    let result = done.await.map_err(|_| invalid())?;
    let Some(OutputItem::ToolCall(ToolCall {
        tool, arguments, ..
    })) = result.output.first()
    else {
        return Err(invalid());
    };
    if tool.plugin != "sample-tools"
        || tool.name != "lookup"
        || arguments != r#"{"query":"sample"}"#
        || result.reason != FinishReason::ToolCalls
        || !events
            .iter()
            .any(|event| matches!(event, GenerationEvent::ToolCall(_)))
    {
        return Err(invalid());
    }

    let schema = r#"{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}"#;
    let (events, done) = lm_provider_generation::generate(generation(
        OutputFormat::Structured(schema.to_owned()),
        Vec::new(),
        ToolChoice::Disabled,
    ))
    .await
    .map_err(|_| invalid())?;
    let events = events.collect().await;
    let result = done.await.map_err(|_| invalid())?;
    let Some(OutputItem::Message(content)) = result.output.first() else {
        return Err(invalid());
    };
    if !content
        .iter()
        .any(|part| matches!(part, Content::Text(text) if text == r#"{"ok":true}"#))
        || !events
            .iter()
            .any(|event| matches!(event, GenerationEvent::TextDelta(_)))
    {
        return Err(invalid());
    }

    let image = lm_provider_image_generate::generate(ImageRequest {
        model: "image-model".to_owned(),
        prompt: "a tiny local fixture".to_owned(),
        width: Some(256),
        height: Some(256),
    })
    .await
    .map_err(|_| invalid())?;
    if image.mime != "image/png"
        || image.length != Some(5)
        || image.bytes.collect().await != b"image"
        || image.done.await.is_err()
    {
        return Err(invalid());
    }

    let mut image_tool_result = generation(OutputFormat::Text, Vec::new(), ToolChoice::Disabled);
    image_tool_result
        .input
        .push(InputItem::ToolResult(ToolOutput {
            id: "call-image-1".to_owned(),
            value: ToolValue {
                body: r#"{"status":"attached_to_next_request"}"#.to_owned(),
                attachments: vec![image_file()],
            },
            failed: false,
        }));
    let (events, done) = lm_provider_generation::generate(image_tool_result)
        .await
        .map_err(|_| invalid())?;
    let _ = events.collect().await;
    let result = done.await.map_err(|_| invalid())?;
    if result.reason != FinishReason::Stop
        || !matches!(result.output.first(), Some(OutputItem::Message(content))
            if content.iter().any(|part| matches!(part, Content::Text(text) if text == "tool image received")))
    {
        return Err(invalid());
    }
    Ok(())
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        match plugin_config::get().await? {
            value if value == r#"{"expect_http_denial":true}"# => expect_http_denial().await,
            value if value == r#"{"expect_http_denial":false}"# => expect_provider_calls().await,
            _ => Err(CallError::InvalidArgument),
        }
    }
}

export!(Probe);
