wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-openai-provider;
        world guest {
            import nelfie:api/plugin-config@0.2.0;
            export nelfie:api/lm-provider-catalog@0.2.0;
            export nelfie:api/lm-provider-generation@0.2.0;
            export nelfie:api/lm-provider-image-generate@0.2.0;
        }
    "#,
});

use base64::Engine as _;
use exports::nelfie::api::{
    lm_provider_catalog, lm_provider_generation, lm_provider_image_generate,
};
use nelfie::api::{
    common::{Binary, CallError},
    lm_types::{
        Capability, Content, FinishReason, Generation as ApiGeneration, GenerationEvent,
        GenerationResult, ImageRequest, InputItem, Modality, Model, ModelPage, OutputFormat,
        OutputItem, ProviderError, Task, ToolCall, ToolDefinition, ToolId, Usage,
    },
};
nelfie_plugin_sdk::config_api!(
    PluginConfig,
    config_api_binding,
    nelfie::api::plugin_config,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::binary_api!(
    read_binary,
    nelfie::api::common::Binary,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::wasi_http_api!(wasi_http);
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;
use wasip3::http::types::{ErrorCode, Fields, Method};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const MAX_MODELS: usize = 128;
const MAX_BINARY_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTTP_REQUEST_BYTES: usize = MAX_BINARY_BYTES * 2;

struct Plugin;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(skip)]
    api_key: String,
    #[serde(default)]
    base_url: Option<String>,
    models: Vec<ModelConfig>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelConfig {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default = "default_rate_cost")]
    rate_cost: u64,
    #[serde(default)]
    image_input: bool,
    #[serde(default)]
    file_input: bool,
    #[serde(default)]
    tools: bool,
    #[serde(default)]
    structured_output: bool,
    #[serde(default)]
    image_generation: bool,
}

fn default_rate_cost() -> u64 {
    1
}

impl Config {
    fn validate(&self) -> Result<(), ProviderError> {
        if self.api_key.trim().is_empty()
            || self
                .api_key
                .bytes()
                .any(|byte| matches!(byte, b'\r' | b'\n'))
            || self.models.is_empty()
            || self.models.len() > MAX_MODELS
        {
            return Err(ProviderError::Call(CallError::InvalidArgument));
        }
        let mut ids = std::collections::BTreeSet::new();
        for model in &self.models {
            if model.id.trim().is_empty()
                || model.id.len() > 200
                || model
                    .name
                    .as_ref()
                    .is_some_and(|name| name.trim().is_empty())
                || model.rate_cost == 0
                || !ids.insert(model.id.as_str())
            {
                return Err(ProviderError::Call(CallError::InvalidArgument));
            }
        }
        let base_url = self.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL);
        let parsed =
            Url::parse(base_url).map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            return Err(ProviderError::Call(CallError::InvalidArgument));
        }
        Ok(())
    }

    fn model(&self, id: &str) -> Result<&ModelConfig, ProviderError> {
        self.models
            .iter()
            .find(|model| model.id == id)
            .ok_or(ProviderError::ModelNotFound)
    }

    fn endpoint(&self, path: &str) -> Result<Url, ProviderError> {
        let mut url = Url::parse(self.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL))
            .map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
        let path = format!("{}/{}", url.path().trim_end_matches('/'), path);
        url.set_path(&path);
        Ok(url)
    }
}

async fn config() -> Result<Config, ProviderError> {
    let mut config = PluginConfig::get::<Config>()
        .await
        .map_err(ProviderError::Call)?;
    config.api_key = package_api_key().await?;
    config.validate()?;
    Ok(config)
}

async fn package_api_key() -> Result<String, ProviderError> {
    use wasip3::filesystem::{
        preopens,
        types::{DescriptorFlags, OpenFlags, PathFlags},
    };

    let (directory, _) = preopens::get_directories()
        .into_iter()
        .find(|(_, path)| path == "/package")
        .ok_or(ProviderError::Call(CallError::NotFound))?;
    let descriptor = directory
        .open_at(
            PathFlags::empty(),
            "secrets/openai_api_key".to_owned(),
            OpenFlags::empty(),
            DescriptorFlags::READ,
        )
        .await
        .map_err(|_| ProviderError::Call(CallError::NotFound))?;
    let (reader, done) = descriptor.read_via_stream(0);
    let bytes = reader.collect().await;
    done.await
        .map_err(|_| ProviderError::Call(CallError::Unavailable))?;
    if bytes.len() > 4096 {
        return Err(ProviderError::Call(CallError::LimitExceeded));
    }
    let key =
        String::from_utf8(bytes).map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
    Ok(key.trim().to_owned())
}

impl lm_provider_catalog::Guest for Plugin {
    async fn list_models(after: Option<String>, limit: u16) -> Result<ModelPage, ProviderError> {
        let config = config().await?;
        if limit == 0 || limit > 100 {
            return Err(ProviderError::Call(CallError::InvalidArgument));
        }
        let start = match after {
            None => 0,
            Some(cursor) => config
                .models
                .iter()
                .position(|model| model.id == cursor)
                .map(|position| position + 1)
                .ok_or(ProviderError::Call(CallError::InvalidArgument))?,
        };
        let end = start
            .saturating_add(usize::from(limit))
            .min(config.models.len());
        let models = config.models[start..end].iter().map(model_info).collect();
        let next = (end < config.models.len()).then(|| config.models[end - 1].id.clone());
        Ok(ModelPage { models, next })
    }
}

fn model_info(config: &ModelConfig) -> Model {
    let mut capabilities = Vec::new();
    let mut inputs = vec![Modality::Text];
    if config.image_input {
        inputs.push(Modality::Image);
    }
    if config.file_input {
        inputs.push(Modality::File);
    }
    capabilities.push(Capability {
        task: Task::Generate,
        inputs,
        outputs: vec![Modality::Text],
        native_streaming: false,
        tools: config.tools,
        structured_output: config.structured_output,
        max_input_tokens: None,
        max_output_tokens: None,
    });
    if config.image_generation {
        capabilities.push(Capability {
            task: Task::ImageGenerate,
            inputs: vec![Modality::Text],
            outputs: vec![Modality::Image],
            native_streaming: false,
            tools: false,
            structured_output: false,
            max_input_tokens: None,
            max_output_tokens: None,
        });
    }
    Model {
        id: config.id.clone(),
        name: config.name.clone().unwrap_or_else(|| config.id.clone()),
        rate_cost: config.rate_cost,
        capabilities,
    }
}

impl lm_provider_generation::Guest for Plugin {
    async fn generate(
        request: ApiGeneration,
    ) -> Result<
        (
            wit_bindgen::StreamReader<GenerationEvent>,
            wit_bindgen::FutureReader<Result<GenerationResult, ProviderError>>,
        ),
        ProviderError,
    > {
        let config = config().await?;
        let ApiGeneration {
            model: model_id,
            input,
            max_output_tokens,
            temperature,
            format,
            tools,
            choice,
        } = request;
        let model = config.model(&model_id)?;
        let tool_names = tool_names(&tools)?;
        if (!tools.is_empty() || !matches!(choice, nelfie::api::lm_types::ToolChoice::Disabled))
            && !model.tools
        {
            return Err(ProviderError::CapabilityMismatch);
        }
        if matches!(format, OutputFormat::Structured(_)) && !model.structured_output {
            return Err(ProviderError::CapabilityMismatch);
        }
        if temperature.is_some_and(|temperature| {
            !temperature.is_finite() || !(0.0..=2.0).contains(&temperature)
        }) {
            return Err(ProviderError::Call(CallError::InvalidArgument));
        }
        let input = generation_input(input, &tool_names, model).await?;
        let api_tools = tools
            .iter()
            .enumerate()
            .map(|(index, tool)| {
                let parameters = serde_json::from_str::<Value>(&tool.input_schema)
                    .map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
                Ok(json!({
                    "type": "function",
                    "name": tool_names[index].0,
                    "description": tool.description,
                    "parameters": parameters,
                    "strict": false
                }))
            })
            .collect::<Result<Vec<_>, ProviderError>>()?;
        let mut body = json!({
            "model": model_id,
            "input": input,
            "store": false,
            "stream": false
        });
        if !api_tools.is_empty() {
            body["tools"] = Value::Array(api_tools);
        }
        if let Some(max_output_tokens) = max_output_tokens {
            body["max_output_tokens"] = json!(max_output_tokens);
        }
        if let Some(temperature) = temperature {
            body["temperature"] = json!(temperature);
        }
        if !tools.is_empty() {
            body["tool_choice"] = tool_choice(&choice, &tools, &tool_names)?;
        } else if !matches!(choice, nelfie::api::lm_types::ToolChoice::Disabled) {
            return Err(ProviderError::CapabilityMismatch);
        }
        if let OutputFormat::Structured(schema) = format {
            let schema = serde_json::from_str::<Value>(&schema)
                .map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
            body["text"] = json!({
                "format": {
                    "type": "json_schema",
                    "name": "nelfie_output",
                    "schema": schema,
                    "strict": true
                }
            });
        }

        let response = post_json(&config, "responses", body).await?;
        let result = parse_generation(response, &model_id, &tool_names)?;
        let (mut writer, stream) = wit_stream::new::<GenerationEvent>();
        let (completion, done) = wit_future::new(|| Err(ProviderError::Upstream));
        let events = generation_events(&result);
        wit_bindgen::spawn_local(async move {
            let events_written = events.is_empty() || writer.write_all(events).await.is_empty();
            drop(writer);
            let result = if events_written {
                Ok(result)
            } else {
                Err(ProviderError::Call(CallError::Cancelled))
            };
            let _ = completion.write(result).await;
        });
        Ok((stream, done))
    }
}

impl lm_provider_image_generate::Guest for Plugin {
    async fn generate(request: ImageRequest) -> Result<Binary, ProviderError> {
        let config = config().await?;
        let model = config.model(&request.model)?;
        if !model.image_generation {
            return Err(ProviderError::CapabilityMismatch);
        }
        let size = match (request.width, request.height) {
            (None, None) => None,
            (Some(width), Some(height)) if width > 0 && height > 0 => {
                Some(format!("{width}x{height}"))
            }
            _ => return Err(ProviderError::Call(CallError::InvalidArgument)),
        };
        let mut body = json!({
            "model": request.model,
            "prompt": request.prompt,
            "n": 1,
            "output_format": "png"
        });
        if let Some(size) = size {
            body["size"] = json!(size);
        }
        let response = post_json(&config, "images/generations", body).await?;
        let encoded = response["data"]
            .as_array()
            .and_then(|images| images.first())
            .and_then(|image| image["b64_json"].as_str())
            .ok_or(ProviderError::Upstream)?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| ProviderError::Upstream)?;
        if bytes.is_empty() || bytes.len() > MAX_BINARY_BYTES {
            return Err(ProviderError::Call(CallError::LimitExceeded));
        }
        Ok(binary("image/png", bytes))
    }
}

fn tool_names(tools: &[ToolDefinition]) -> Result<Vec<(String, ToolId)>, ProviderError> {
    if tools.len() > 128 {
        return Err(ProviderError::Call(CallError::LimitExceeded));
    }
    Ok(tools
        .iter()
        .enumerate()
        .map(|(index, tool)| (format!("nelfie_tool_{index}"), tool.id.clone()))
        .collect())
}

fn tool_choice(
    choice: &nelfie::api::lm_types::ToolChoice,
    tools: &[ToolDefinition],
    names: &[(String, ToolId)],
) -> Result<Value, ProviderError> {
    use nelfie::api::lm_types::ToolChoice;
    Ok(match choice {
        ToolChoice::Disabled => json!("none"),
        ToolChoice::Auto => json!("auto"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Named(id) => {
            let index = tools
                .iter()
                .position(|tool| tool.id.plugin == id.plugin && tool.id.name == id.name)
                .ok_or(ProviderError::CapabilityMismatch)?;
            json!({"type":"function", "name":names[index].0})
        }
    })
}

async fn generation_input(
    input: Vec<InputItem>,
    names: &[(String, ToolId)],
    model: &ModelConfig,
) -> Result<Vec<Value>, ProviderError> {
    let mut output = Vec::with_capacity(input.len());
    for item in input {
        output.push(match item {
            InputItem::Instruction(text) => json!({"role":"developer", "content":text}),
            InputItem::User(content) => json!({
                "role":"user",
                "content": content_json(content, true, model).await?
            }),
            InputItem::Assistant(content) => json!({
                "role":"assistant",
                "content": content_json(content, false, model).await?
            }),
            InputItem::ToolCall(call) => {
                let name = names
                    .iter()
                    .find(|(_, id)| id.plugin == call.tool.plugin && id.name == call.tool.name)
                    .map(|(name, _)| name)
                    .ok_or(ProviderError::CapabilityMismatch)?;
                serde_json::from_str::<Value>(&call.arguments)
                    .map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
                json!({
                    "type":"function_call",
                    "call_id": call.id,
                    "name": name,
                    "arguments": call.arguments
                })
            }
            InputItem::ToolResult(result) => {
                let mut content = vec![json!({"type":"input_text", "text":result.value.body})];
                for attachment in result.value.attachments {
                    let file = binary_data(attachment.data).await?;
                    let encoded = base64::engine::general_purpose::STANDARD.encode(file.bytes);
                    if let Some(mime) = supported_image_mime(&file.mime) {
                        if !model.image_input {
                            return Err(ProviderError::CapabilityMismatch);
                        }
                        content.push(json!({
                            "type":"input_image",
                            "detail":"auto",
                            "image_url":format!("data:{mime};base64,{encoded}")
                        }));
                    } else {
                        if !model.file_input {
                            return Err(ProviderError::CapabilityMismatch);
                        }
                        content.push(json!({
                            "type":"input_file",
                            "filename": attachment.name,
                            "file_data": format!("data:{};base64,{encoded}", file.mime)
                        }));
                    }
                }
                json!({
                    "type":"function_call_output",
                    "call_id": result.id,
                    "output": content
                })
            }
        });
    }
    Ok(output)
}

async fn content_json(
    content: Vec<Content>,
    user: bool,
    model: &ModelConfig,
) -> Result<Vec<Value>, ProviderError> {
    let mut output = Vec::with_capacity(content.len());
    for part in content {
        match part {
            Content::Text(text) => output.push(json!({
                "type": if user { "input_text" } else { "output_text" },
                "text": text
            })),
            Content::Image(binary) if model.image_input => {
                let file = binary_data(binary).await?;
                let mime =
                    supported_image_mime(&file.mime).ok_or(ProviderError::CapabilityMismatch)?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(file.bytes);
                output.push(json!({
                    "type":"input_image",
                    "image_url":format!("data:{mime};base64,{encoded}")
                }));
            }
            Content::File(file) if model.file_input => {
                let file_data = binary_data(file.data).await?;
                let encoded = base64::engine::general_purpose::STANDARD.encode(file_data.bytes);
                output.push(json!({
                    "type":"input_file",
                    "filename":file.name,
                    "file_data":format!("data:{};base64,{encoded}", file_data.mime)
                }));
            }
            Content::Image(_) | Content::Audio(_) | Content::Video(_) | Content::File(_) => {
                return Err(ProviderError::CapabilityMismatch);
            }
        }
    }
    Ok(output)
}

fn supported_image_mime(value: &str) -> Option<&'static str> {
    match value
        .split(';')
        .next()?
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/webp" => Some("image/webp"),
        "image/gif" => Some("image/gif"),
        _ => None,
    }
}

async fn binary_data(binary: Binary) -> Result<nelfie_plugin_sdk::BinaryData, ProviderError> {
    read_binary(binary, MAX_BINARY_BYTES)
        .await
        .map_err(ProviderError::Call)
}

fn parse_generation(
    response: Value,
    requested_model: &str,
    names: &[(String, ToolId)],
) -> Result<GenerationResult, ProviderError> {
    let status = response["status"].as_str().ok_or(ProviderError::Upstream)?;
    if status != "completed" && status != "incomplete" {
        return Err(ProviderError::Upstream);
    }
    let output = response["output"]
        .as_array()
        .ok_or(ProviderError::Upstream)?;
    let mut items = Vec::new();
    let mut reason = if status == "incomplete" {
        FinishReason::Length
    } else {
        FinishReason::Stop
    };
    for item in output {
        match item["type"].as_str() {
            Some("message") => {
                let mut content = Vec::new();
                for part in item["content"].as_array().ok_or(ProviderError::Upstream)? {
                    match part["type"].as_str() {
                        Some("output_text") => {
                            content.push(Content::Text(
                                part["text"]
                                    .as_str()
                                    .ok_or(ProviderError::Upstream)?
                                    .to_owned(),
                            ));
                        }
                        Some("refusal") => {
                            reason = FinishReason::Filtered;
                            content.push(Content::Text(
                                part["refusal"]
                                    .as_str()
                                    .ok_or(ProviderError::Upstream)?
                                    .to_owned(),
                            ));
                        }
                        _ => return Err(ProviderError::Upstream),
                    }
                }
                if !content.is_empty() {
                    items.push(OutputItem::Message(content));
                }
            }
            Some("function_call") => {
                let name = item["name"].as_str().ok_or(ProviderError::Upstream)?;
                let index = names
                    .iter()
                    .position(|(tool_name, _)| tool_name == name)
                    .ok_or(ProviderError::Upstream)?;
                let id = item["call_id"].as_str().ok_or(ProviderError::Upstream)?;
                let arguments = item["arguments"].as_str().ok_or(ProviderError::Upstream)?;
                let arguments = serde_json::from_str::<Value>(arguments)
                    .map_err(|_| ProviderError::Upstream)?;
                let call = ToolCall {
                    id: id.to_owned(),
                    tool: names[index].1.clone(),
                    arguments: serde_json::to_string(&arguments)
                        .map_err(|_| ProviderError::Upstream)?,
                };
                items.push(OutputItem::ToolCall(call.clone()));
                reason = FinishReason::ToolCalls;
            }
            Some("reasoning") => {}
            Some(_) => return Err(ProviderError::Upstream),
            None => return Err(ProviderError::Upstream),
        }
    }
    if items.is_empty() {
        return Err(ProviderError::Upstream);
    }
    let usage = response.get("usage").and_then(parse_usage);
    let model = response["model"]
        .as_str()
        .unwrap_or(requested_model)
        .to_owned();
    Ok(GenerationResult {
        model,
        output: items,
        reason,
        usage,
    })
}

fn parse_usage(value: &Value) -> Option<Usage> {
    Some(Usage {
        input_tokens: value.get("input_tokens")?.as_u64(),
        output_tokens: value.get("output_tokens")?.as_u64(),
        cached_input_tokens: value
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_u64),
        reasoning_tokens: value
            .get("output_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_u64),
    })
}

fn generation_events(result: &GenerationResult) -> Vec<GenerationEvent> {
    let mut events = Vec::new();
    for item in &result.output {
        match item {
            OutputItem::Message(content) => {
                for part in content {
                    if let Content::Text(text) = part {
                        events.push(GenerationEvent::TextDelta(text.clone()));
                    }
                }
            }
            OutputItem::ToolCall(call) => events.push(GenerationEvent::ToolCall(call.clone())),
        }
    }
    if let Some(usage) = result.usage.clone() {
        events.push(GenerationEvent::Usage(usage));
    }
    events
}

async fn post_json(config: &Config, path: &str, body: Value) -> Result<Value, ProviderError> {
    let url = config.endpoint(path)?;
    let body = serde_json::to_vec(&body).map_err(|_| ProviderError::Upstream)?;
    let headers = Fields::new();
    headers
        .set(
            "authorization",
            &[format!("Bearer {}", config.api_key).into_bytes()],
        )
        .map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
    headers
        .set("content-type", &[b"application/json".to_vec()])
        .map_err(|_| ProviderError::Call(CallError::InvalidArgument))?;
    let reply = wasi_http::send(
        Method::Post,
        url,
        headers,
        Some(body),
        Some(MAX_HTTP_REQUEST_BYTES),
        MAX_BINARY_BYTES,
    )
    .await
    .map_err(map_wasi_http_error)?;
    let retry_after = wasi_http::header(&reply.headers, "retry-after")
        .and_then(|value| value.parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1000));
    if reply.status == 429 {
        return Err(ProviderError::RateLimited(retry_after));
    }
    if !(200..300).contains(&reply.status) {
        return Err(ProviderError::Upstream);
    }
    serde_json::from_slice(&reply.bytes).map_err(|_| ProviderError::Upstream)
}

fn http_error(error: ErrorCode) -> ProviderError {
    match error {
        ErrorCode::HttpRequestDenied => ProviderError::Call(CallError::PermissionDenied),
        ErrorCode::ConnectionReadTimeout => ProviderError::Call(CallError::Timeout),
        ErrorCode::ConnectionLimitReached => ProviderError::Call(CallError::Busy),
        ErrorCode::HttpResponseBodySize(_) | ErrorCode::HttpRequestBodySize(_) => {
            ProviderError::Call(CallError::LimitExceeded)
        }
        _ => ProviderError::Call(CallError::Unavailable),
    }
}

fn map_wasi_http_error(error: wasi_http::Error) -> ProviderError {
    match error {
        wasi_http::Error::Request => ProviderError::Call(CallError::InvalidArgument),
        wasi_http::Error::Send(error) | wasi_http::Error::Body(error) => http_error(error),
        wasi_http::Error::LimitExceeded => ProviderError::Call(CallError::LimitExceeded),
    }
}

fn binary(mime: &str, bytes: Vec<u8>) -> Binary {
    let length = bytes.len() as u64;
    let (mut writer, stream) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let result = if writer.write_all(bytes).await.is_empty() {
            Ok(())
        } else {
            Err(CallError::Cancelled)
        };
        drop(writer);
        let _ = completion.write(result).await;
    });
    Binary {
        mime: mime.to_owned(),
        length: Some(length),
        bytes: stream,
        done,
    }
}

export!(Plugin);
