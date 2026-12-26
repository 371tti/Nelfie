wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:consumer-probe;
        world probe {
            import nelfie:api/dynamic-dispatcher@0.2.0;
            import nelfie:api/lm-provider-catalog@0.2.0;
            import nelfie:api/lm-provider-generation@0.2.0;
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    common::Binary,
    dynamic_dispatcher,
    dynamic_types::{Error, Request},
    lm_provider_catalog, lm_provider_generation, lm_tool,
    lm_types::{
        Content, FinishReason, Generation, GenerationEvent, InputItem, OutputItem, ProviderError,
        ToolId, ToolValue,
    },
};

nelfie_plugin_sdk::dynamic_api!(
    FixtureApi,
    dynamic_dispatcher,
    Request,
    Error,
    "extension.custom.fixture.probe",
    "1.0.0"
);

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let models = lm_provider_catalog::list_models(Some("first".to_owned()), 1)
            .await
            .map_err(|error| match error {
                ProviderError::Call(error) => error,
                _ => CallError::InvalidResult,
            })?;
        if models.models.first().map(|model| model.id.as_str()) != Some("fixture-model") {
            return Err(CallError::InvalidResult);
        }

        let (events, done) = lm_provider_generation::generate(Generation {
            model: "fixture-model".to_owned(),
            input: vec![InputItem::User(vec![Content::Text("hello".to_owned())])],
            max_output_tokens: Some(32),
            temperature: None,
            format: nelfie::api::lm_types::OutputFormat::Text,
            tools: Vec::new(),
            choice: nelfie::api::lm_types::ToolChoice::Disabled,
        })
        .await
        .map_err(|error| match error {
            ProviderError::Call(error) => error,
            _ => CallError::InvalidResult,
        })?;
        let events = events.collect().await;
        let result = done.await.map_err(|error| match error {
            ProviderError::Call(error) => error,
            _ => CallError::InvalidResult,
        })?;
        let events_match = matches!(
            events.as_slice(),
            [
                GenerationEvent::TextDelta(first),
                GenerationEvent::TextDelta(second)
            ] if first == "fixture " && second == "response"
        );
        let output_match = matches!(
            result.output.as_slice(),
            [OutputItem::Message(parts)]
                if matches!(parts.as_slice(), [Content::Text(text)] if text == "fixture response")
        );
        if !events_match
            || result.model != "fixture-model"
            || result.reason != FinishReason::Stop
            || !output_match
        {
            return Err(CallError::InvalidResult);
        }

        let (events, done) = lm_provider_generation::generate(Generation {
            model: "fixture-model".to_owned(),
            input: vec![InputItem::User(vec![Content::Text("cancel".to_owned())])],
            max_output_tokens: Some(32),
            temperature: None,
            format: nelfie::api::lm_types::OutputFormat::Text,
            tools: Vec::new(),
            choice: nelfie::api::lm_types::ToolChoice::Disabled,
        })
        .await
        .map_err(|error| match error {
            ProviderError::Call(error) => error,
            _ => CallError::InvalidResult,
        })?;
        drop(events);
        if !matches!(done.await, Err(ProviderError::Call(CallError::Cancelled))) {
            return Err(CallError::InvalidResult);
        }

        let (mut image_writer, image_bytes) = wit_stream::new::<u8>();
        let (image_completion, image_done) = wit_future::new(|| Err(CallError::Cancelled));
        wit_bindgen::spawn_local(async move {
            let _ = image_writer.write_all(vec![0x89, b'P', b'N', b'G']).await;
            drop(image_writer);
            let _ = image_completion.write(Ok(())).await;
        });
        let input_binary = Binary {
            mime: "image/png".to_owned(),
            length: Some(4),
            bytes: image_bytes,
            done: image_done,
        };
        let (events, done) = match lm_provider_generation::generate(Generation {
            model: "fixture-model".to_owned(),
            input: vec![InputItem::User(vec![Content::Image(input_binary)])],
            max_output_tokens: Some(32),
            temperature: None,
            format: nelfie::api::lm_types::OutputFormat::Text,
            tools: Vec::new(),
            choice: nelfie::api::lm_types::ToolChoice::Disabled,
        })
        .await
        {
            Ok(value) => value,
            Err(ProviderError::Call(error)) => return Err(error),
            Err(_) => return Err(CallError::InvalidResult),
        };
        let event_count = events.collect().await.len();
        if event_count != 2 {
            return Err(CallError::InvalidResult);
        }
        let result = done.await.map_err(|error| match error {
            ProviderError::Call(error) => error,
            _ => CallError::InvalidResult,
        })?;
        if !matches!(
            result.output.as_slice(),
            [OutputItem::Message(parts)]
                if matches!(parts.as_slice(), [Content::Text(text)] if text == "fixture response")
        ) {
            return Err(CallError::InvalidResult);
        }

        let (events, done) = lm_provider_generation::generate(Generation {
            model: "fixture-model".to_owned(),
            input: vec![InputItem::User(vec![Content::Text(
                "binary-output".to_owned(),
            )])],
            max_output_tokens: Some(32),
            temperature: None,
            format: nelfie::api::lm_types::OutputFormat::Text,
            tools: Vec::new(),
            choice: nelfie::api::lm_types::ToolChoice::Disabled,
        })
        .await
        .map_err(|error| match error {
            ProviderError::Call(error) => error,
            _ => CallError::InvalidResult,
        })?;
        if events.collect().await.len() != 2 {
            return Err(CallError::InvalidResult);
        }
        let result = done.await.map_err(|error| match error {
            ProviderError::Call(error) => error,
            _ => CallError::InvalidResult,
        })?;
        let mut output = result.output.into_iter();
        let Some(OutputItem::Message(parts)) = output.next() else {
            return Err(CallError::InvalidResult);
        };
        let mut contents = parts.into_iter();
        let Some(Content::Image(image)) = contents.next() else {
            return Err(CallError::InvalidResult);
        };
        if output.next().is_some() || contents.next().is_some() {
            return Err(CallError::InvalidResult);
        }
        let Binary {
            mime,
            length,
            bytes,
            done,
        } = image;
        if mime != "image/png" || length != Some(4) {
            return Err(CallError::InvalidResult);
        }
        let received = bytes.collect().await;
        if received != [0x89, b'P', b'N', b'G'] || done.await.is_err() {
            return Err(CallError::InvalidResult);
        }

        let invoke = |version: &str, bytes: Vec<u8>| Request {
            scope: "extension.custom.fixture.probe".to_owned(),
            version: version.to_owned(),
            payload: bytes,
        };
        if !matches!(
            dynamic_dispatcher::invoke(invoke("2.0.0", vec![1])).await,
            Err(Error::SchemaVersion)
        ) {
            return Err(CallError::InvalidResult);
        }
        if !matches!(
            dynamic_dispatcher::invoke(invoke("1.0.0", vec![1, 0])).await,
            Err(Error::InvalidPayload)
        ) {
            return Err(CallError::InvalidResult);
        }
        let result =
            FixtureApi::new()
                .call::<_, bool>(&1_u64)
                .await
                .map_err(|error| match error {
                    Error::Call(error) => error,
                    Error::InvalidResponse => CallError::Unsupported,
                    _ => CallError::InvalidResult,
                })?;
        if !result {
            return Err(CallError::InvalidResult);
        }

        let tools = lm_tool::list().await?;
        if tools.len() != 1
            || tools[0].id.plugin != "fixture"
            || tools[0].id.name != "lookup"
            || tools[0].accepts_attachments
        {
            return Err(CallError::InvalidResult);
        }

        let ungranted = lm_tool::invoke(
            ToolId {
                plugin: "fixture".to_owned(),
                name: "not-granted".to_owned(),
            },
            ToolValue {
                body: r#"{"query":"fixture"}"#.to_owned(),
                attachments: Vec::new(),
            },
            None,
        )
        .await;
        if !matches!(ungranted, Err(CallError::PermissionDenied)) {
            return Err(CallError::InvalidResult);
        }

        let invalid_arguments = lm_tool::invoke(
            ToolId {
                plugin: "fixture".to_owned(),
                name: "lookup".to_owned(),
            },
            ToolValue {
                body: r#"{"query":42}"#.to_owned(),
                attachments: Vec::new(),
            },
            None,
        )
        .await;
        if !matches!(invalid_arguments, Err(CallError::InvalidArgument)) {
            return Err(CallError::InvalidResult);
        }

        let value = lm_tool::invoke(
            ToolId {
                plugin: "fixture".to_owned(),
                name: "lookup".to_owned(),
            },
            ToolValue {
                body: r#"{"query":"fixture"}"#.to_owned(),
                attachments: Vec::new(),
            },
            None,
        )
        .await?;
        if value.body != r#"{"result":"found"}"# || !value.attachments.is_empty() {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
