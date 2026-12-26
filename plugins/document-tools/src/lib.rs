wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-document-tools;
        world guest {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            import nelfie:api/discord-interaction-attachment@0.2.0;
            export nelfie:api/command-service@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use base64::Engine as _;
use exports::nelfie::api::{
    command_service::Guest as CommandGuest, lm_tool_service::Guest as ToolGuest,
};
use nelfie::api::{
    common::{Binary, CallError, Caller, File},
    discord_interaction, discord_interaction_attachment, discord_message,
    discord_types::{ArgumentValue, DiscordError, Draft, EditMessage, Invocation, SendMessage},
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
use nelfie_plugin_sdk::ToolInput;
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
nelfie_plugin_sdk::interaction_attachment_api!(
    InteractionAttachments,
    discord_interaction_attachment,
    Binary,
    DiscordError,
    read_binary
);
nelfie_plugin_sdk::tool_value_api!(nelfie::api::lm_types::ToolValue, nelfie::api::common::File);
nelfie_plugin_sdk::wasi_http_api!(wasi_http);
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
};
use url::Url;
use wasip3::{
    clocks::monotonic_clock,
    http::types::{ErrorCode, Fields, Method},
};

const PLUGIN_ID: &str = "document-tools";
const DEFAULT_WORKER_ORIGIN: &str = "http://127.0.0.1:50022";
const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_TYPST_FILES: usize = 65;
const MAX_EXPRESSION_BYTES: usize = 32 * 1024;
const MAX_TYPST_PAGES: usize = 50;
const MAX_OUTPUT_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_TOTAL_BYTES: u64 = 18 * 1024 * 1024;
const MAX_OUTPUT_FILES: usize = 50;
const MAX_DISCORD_FILES_PER_MESSAGE: usize = 10;
const RENDER_DEADLINE_NS: u64 = 120_000_000_000;
const DRAFT_TTL_NS: u64 = 600_000_000_000;
const MAX_DRAFTS: usize = 4;
const MAX_WARNINGS: usize = 64;
const MAX_WARNING_BYTES: usize = 64 * 1024;

struct Plugin;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    worker_origin: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            worker_origin: DEFAULT_WORKER_ORIGIN.to_owned(),
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct TypstInput {
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LatexInput {
    channel_id: String,
    expression: String,
    #[serde(default)]
    reply_to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishInput {
    draft_id: String,
}

#[derive(Serialize)]
struct TypstJobRequest {
    engine: &'static str,
    source: EncodedFile,
    assets: Vec<EncodedFile>,
    format: String,
}

#[derive(Serialize)]
struct LatexJobRequest {
    engine: &'static str,
    expression: String,
}

#[derive(Serialize)]
struct EncodedFile {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    mime: Option<String>,
    data: String,
}

#[derive(Deserialize)]
struct AcceptedJob {
    job_id: String,
}

#[derive(Clone, Deserialize)]
struct FileMetadata {
    index: u16,
    name: String,
    mime: String,
    length: u64,
}

#[derive(Clone, Deserialize)]
struct PreviewMetadata {
    mime: String,
    length: u64,
}

#[derive(Deserialize)]
struct JobState {
    status: String,
    #[serde(default)]
    page_count: Option<usize>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    preview: Option<PreviewMetadata>,
    #[serde(default)]
    files: Vec<FileMetadata>,
    #[serde(default)]
    error_code: Option<String>,
}

struct RenderedFile {
    name: String,
    mime: String,
    bytes: Vec<u8>,
}

struct InputAsset {
    name: String,
    mime: Option<String>,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct PendingDraft {
    guild: u64,
    channel: u64,
    user: u64,
    created_at: u64,
}

thread_local! {
    static DRAFTS: RefCell<BTreeMap<String, PendingDraft>> =
        const { RefCell::new(BTreeMap::new()) };
}

fn tool_id(name: &str) -> ToolId {
    ToolId {
        plugin: PLUGIN_ID.to_owned(),
        name: name.to_owned(),
    }
}

fn tool_definition(
    name: &str,
    description: &str,
    schema: Value,
    accepts_attachments: bool,
) -> ToolDefinition {
    ToolDefinition {
        id: tool_id(name),
        description: description.to_owned(),
        input_schema: schema.to_string(),
        accepts_attachments,
    }
}

fn worker_origin(config: Config) -> Result<Url, CallError> {
    let url = Url::parse(&config.worker_origin).map_err(|_| CallError::InvalidArgument)?;
    let host = url.host_str().ok_or(CallError::InvalidArgument)?;
    let loopback = matches!(host, "127.0.0.1" | "::1");
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || (url.scheme() == "http" && !loopback)
    {
        return Err(CallError::InvalidArgument);
    }
    Ok(url)
}

async fn client_origin() -> Result<Url, CallError> {
    let config = PluginConfig::get_or_default::<Config>().await?;
    worker_origin(config)
}

async fn http_request(
    origin: &Url,
    method: Method,
    route: &str,
    body: Option<Vec<u8>>,
) -> Result<HttpReply, CallError> {
    let mut url = origin.clone();
    url.set_path(route);
    let headers = Fields::new();
    if body.is_some() {
        headers
            .set("content-type", &[b"application/json".to_vec()])
            .map_err(|_| CallError::InvalidArgument)?;
    }
    let response = wasi_http::send(
        method,
        url,
        headers,
        body,
        Some(MAX_HTTP_BODY_BYTES),
        MAX_HTTP_BODY_BYTES,
    )
    .await
    .map_err(map_wasi_http_error)?;
    let status = response.status;
    let mime = wasi_http::header(&response.headers, "content-type")
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if status == 404 {
        return Err(CallError::NotFound);
    }
    if status == 429 || status == 503 {
        return Err(CallError::Busy);
    }
    if status == 400 {
        return Err(CallError::InvalidArgument);
    }
    if status == 413 {
        return Err(CallError::LimitExceeded);
    }
    if status == 422 {
        return Err(CallError::Unsupported);
    }
    if !(200..300).contains(&status) {
        return Err(CallError::Unavailable);
    }
    Ok(HttpReply {
        status,
        mime,
        bytes: response.bytes,
    })
}

struct HttpReply {
    status: u16,
    mime: String,
    bytes: Vec<u8>,
}

fn http_call_error(error: ErrorCode) -> CallError {
    match error {
        ErrorCode::HttpRequestDenied => CallError::PermissionDenied,
        ErrorCode::ConnectionReadTimeout | ErrorCode::ConnectionWriteTimeout => CallError::Timeout,
        ErrorCode::ConnectionLimitReached => CallError::Busy,
        ErrorCode::HttpResponseBodySize(_) | ErrorCode::HttpRequestBodySize(_) => {
            CallError::LimitExceeded
        }
        _ => CallError::Unavailable,
    }
}

fn map_wasi_http_error(error: wasi_http::Error) -> CallError {
    match error {
        wasi_http::Error::Request => CallError::InvalidArgument,
        wasi_http::Error::Send(error) | wasi_http::Error::Body(error) => http_call_error(error),
        wasi_http::Error::LimitExceeded => CallError::LimitExceeded,
    }
}

async fn submit_job(origin: &Url, request: Value) -> Result<String, CallError> {
    let body = serde_json::to_vec(&request).map_err(|_| CallError::InvalidArgument)?;
    let reply = http_request(origin, Method::Post, "/v1/jobs", Some(body)).await?;
    if reply.status != 202 {
        return Err(CallError::InvalidResult);
    }
    let accepted: AcceptedJob =
        serde_json::from_slice(&reply.bytes).map_err(|_| CallError::InvalidResult)?;
    validate_job_id(&accepted.job_id)?;
    Ok(accepted.job_id)
}

async fn wait_for_job(origin: &Url, id: &str) -> Result<JobState, CallError> {
    validate_job_id(id)?;
    let deadline = monotonic_clock::now().saturating_add(RENDER_DEADLINE_NS);
    let mut delay_ns = 250_000_000_u64;
    loop {
        let route = format!("/v1/jobs/{id}");
        let reply = http_request(origin, Method::Get, &route, None).await?;
        let state: JobState =
            serde_json::from_slice(&reply.bytes).map_err(|_| CallError::InvalidResult)?;
        match state.status.as_str() {
            "completed" => {
                validate_job_state(&state)?;
                return Ok(state);
            }
            "failed" => return Err(job_failure(&state)),
            "queued" | "running" => {}
            _ => return Err(CallError::InvalidResult),
        }
        if monotonic_clock::now() >= deadline {
            return Err(CallError::Timeout);
        }
        monotonic_clock::wait_until(monotonic_clock::now().saturating_add(delay_ns)).await;
        delay_ns = delay_ns.saturating_mul(2).min(2_000_000_000);
    }
}

fn job_failure(state: &JobState) -> CallError {
    match state.error_code.as_deref() {
        Some("invalid_input" | "compile_error" | "unsupported_format") => {
            CallError::InvalidArgument
        }
        Some("queue_full") => CallError::Busy,
        Some("timeout") => CallError::Timeout,
        Some("output_limit") => CallError::LimitExceeded,
        Some("unsupported") => CallError::Unsupported,
        _ => CallError::Unavailable,
    }
}

fn validate_job_state(state: &JobState) -> Result<(), CallError> {
    let page_count = state.page_count.ok_or(CallError::InvalidResult)?;
    let preview = state.preview.as_ref().ok_or(CallError::InvalidResult)?;
    let output_bytes = state
        .files
        .iter()
        .fold(0_u64, |total, file| total.saturating_add(file.length));
    if page_count == 0
        || page_count > MAX_TYPST_PAGES
        || state.files.is_empty()
        || state.files.len() > MAX_OUTPUT_FILES
        || output_bytes > MAX_OUTPUT_TOTAL_BYTES
        || state.warnings.len() > MAX_WARNINGS
        || state.warnings.iter().map(String::len).sum::<usize>() > MAX_WARNING_BYTES
        || state.files.iter().enumerate().any(|(index, file)| {
            usize::from(file.index) != index
                || file.length == 0
                || file.length > MAX_OUTPUT_FILE_BYTES as u64
                || !safe_filename(&file.name)
        })
    {
        return Err(CallError::InvalidResult);
    }
    if preview.length == 0
        || preview.length > MAX_OUTPUT_FILE_BYTES as u64
        || (preview.mime != "application/pdf" && preview.mime != "image/png")
    {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

fn validate_job_id(id: &str) -> Result<(), CallError> {
    if id.len() != 32
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

fn safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && name.chars().all(|character| {
            !character.is_control() && !matches!(character, '/' | '\\' | ':' | '\0')
        })
}

fn parse_format(value: Option<&str>) -> Result<String, CallError> {
    let format = value.unwrap_or("pdf").trim().to_ascii_lowercase();
    if matches!(format.as_str(), "pdf" | "png" | "svg") {
        Ok(format)
    } else {
        Err(CallError::InvalidArgument)
    }
}

async fn fetch_binary(
    origin: &Url,
    route: &str,
    expected_mime: &str,
    expected_length: u64,
) -> Result<Vec<u8>, CallError> {
    let reply = http_request(origin, Method::Get, route, None).await?;
    if reply.mime != expected_mime
        || reply.bytes.len() as u64 != expected_length
        || reply.bytes.is_empty()
    {
        return Err(CallError::InvalidResult);
    }
    Ok(reply.bytes)
}

async fn render_job(request: Value) -> Result<(Url, JobState, String), CallError> {
    let origin = client_origin().await?;
    let id = submit_job(&origin, request).await?;
    match wait_for_job(&origin, &id).await {
        Ok(state) => Ok((origin, state, id)),
        Err(error) => {
            let _ = delete_job(&origin, &id).await;
            Err(error)
        }
    }
}

async fn delete_job(origin: &Url, id: &str) -> Result<(), CallError> {
    validate_job_id(id)?;
    let route = format!("/v1/jobs/{id}");
    let _ = http_request(origin, Method::Delete, &route, None).await?;
    Ok(())
}

fn raw_file(name: String, mime: String, bytes: Vec<u8>) -> File {
    File {
        name,
        data: binary(&mime, bytes),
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

fn validate_input_total(
    source_name: &str,
    source: &[u8],
    assets: &[InputAsset],
) -> Result<(), CallError> {
    if source.is_empty() {
        return Err(CallError::InvalidArgument);
    }
    if !safe_filename(source_name) || !is_typst_source(source_name) {
        return Err(CallError::InvalidArgument);
    }
    let mut names = BTreeSet::from([source_name.to_ascii_lowercase()]);
    let total = assets.iter().try_fold(source.len(), |sum, asset| {
        sum.checked_add(asset.bytes.len())
    });
    if total.is_none_or(|sum| sum > MAX_INPUT_BYTES) || assets.len() + 1 > MAX_TYPST_FILES {
        return Err(CallError::LimitExceeded);
    }
    for asset in assets {
        if !safe_filename(&asset.name)
            || asset.bytes.is_empty()
            || !names.insert(asset.name.to_ascii_lowercase())
        {
            return Err(CallError::InvalidArgument);
        }
    }
    Ok(())
}

fn is_typst_source(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("typ"))
}

async fn typst_request_from_tool(
    input: TypstInput,
    attachments: Vec<File>,
) -> Result<Value, CallError> {
    if attachments.len() > MAX_TYPST_FILES {
        return Err(CallError::LimitExceeded);
    }
    let format = parse_format(input.format.as_deref())?;
    let source_text_bytes = input.source.as_ref().map_or(0, String::len);
    if source_text_bytes > MAX_INPUT_BYTES {
        return Err(CallError::LimitExceeded);
    }
    let mut input_bytes = source_text_bytes;
    let mut uploaded = Vec::with_capacity(attachments.len());
    for file in attachments {
        let name = file.name;
        let mime = file.data.mime.clone();
        let remaining = MAX_INPUT_BYTES.saturating_sub(input_bytes);
        let bytes = read_binary(file.data, remaining).await?.bytes;
        input_bytes = input_bytes.saturating_add(bytes.len());
        uploaded.push(InputAsset {
            name,
            mime: Some(mime),
            bytes,
        });
    }

    let (source_name, source) = match input.source {
        Some(source) if !source.trim().is_empty() => ("main.typ".to_owned(), source.into_bytes()),
        Some(_) => return Err(CallError::InvalidArgument),
        None => {
            let sources = uploaded
                .iter()
                .enumerate()
                .filter(|(_, file)| is_typst_source(&file.name))
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            if sources.len() != 1 {
                return Err(CallError::InvalidArgument);
            }
            let source_file = uploaded.remove(sources[0]);
            if source_file.bytes.is_empty() {
                return Err(CallError::InvalidArgument);
            }
            (source_file.name, source_file.bytes)
        }
    };

    validate_input_total(&source_name, &source, &uploaded)?;
    let request = TypstJobRequest {
        engine: "typst",
        source: EncodedFile {
            name: source_name,
            mime: Some("text/plain".to_owned()),
            data: base64::engine::general_purpose::STANDARD.encode(source),
        },
        assets: uploaded
            .into_iter()
            .map(|asset| EncodedFile {
                name: asset.name,
                mime: asset.mime,
                data: base64::engine::general_purpose::STANDARD.encode(asset.bytes),
            })
            .collect(),
        format,
    };
    serde_json::to_value(request).map_err(|_| CallError::InvalidArgument)
}

async fn typst_request_from_command(event: &Invocation) -> Result<Value, CallError> {
    check_arguments(event, &["source", "source_file", "asset", "format"])?;
    let source_text = text_argument(event, "source")?;
    let source_file = attachment_argument(event, "source_file")?;
    let asset_file = attachment_argument(event, "asset")?;
    let format = parse_format(text_argument(event, "format")?.as_deref())?;
    if source_text.is_some() == source_file.is_some() {
        return Err(CallError::InvalidArgument);
    }

    let (source_name, source_bytes) = if let Some(source) = source_text {
        if source.trim().is_empty() {
            return Err(CallError::InvalidArgument);
        }
        ("main.typ".to_owned(), source.into_bytes())
    } else {
        let attachment = source_file.expect("exactly one source selected");
        if !is_typst_source(&attachment.name) {
            return Err(CallError::InvalidArgument);
        }
        let data = InteractionAttachments::new(event.id.clone())
            .read_bytes(
                nelfie_plugin_sdk::AttachmentId::new(attachment.id),
                MAX_INPUT_BYTES,
            )
            .await
            .map_err(discord_call_error)?;
        let bytes = data.bytes;
        (attachment.name, bytes)
    };

    let mut assets = Vec::new();
    if let Some(attachment) = asset_file {
        let data = InteractionAttachments::new(event.id.clone())
            .read_bytes(
                nelfie_plugin_sdk::AttachmentId::new(attachment.id),
                MAX_INPUT_BYTES,
            )
            .await
            .map_err(discord_call_error)?;
        let bytes = data.bytes;
        assets.push(InputAsset {
            name: attachment.name,
            mime: attachment.mime,
            bytes,
        });
    }
    validate_input_total(&source_name, &source_bytes, &assets)?;
    let request = TypstJobRequest {
        engine: "typst",
        source: EncodedFile {
            name: source_name,
            mime: Some("text/plain".to_owned()),
            data: base64::engine::general_purpose::STANDARD.encode(source_bytes),
        },
        assets: assets
            .into_iter()
            .map(|asset| EncodedFile {
                name: asset.name,
                mime: asset.mime,
                data: base64::engine::general_purpose::STANDARD.encode(asset.bytes),
            })
            .collect(),
        format,
    };
    serde_json::to_value(request).map_err(|_| CallError::InvalidArgument)
}

fn check_arguments(event: &Invocation, allowed: &[&str]) -> Result<(), CallError> {
    let mut names = std::collections::BTreeSet::new();
    if event
        .arguments
        .iter()
        .any(|argument| !allowed.contains(&argument.name.as_str()) || !names.insert(&argument.name))
    {
        return Err(CallError::InvalidArgument);
    }
    Ok(())
}

fn text_argument(event: &Invocation, name: &str) -> Result<Option<String>, CallError> {
    match event
        .arguments
        .iter()
        .find(|argument| argument.name == name)
    {
        None => Ok(None),
        Some(argument) => match &argument.value {
            ArgumentValue::Text(value) => Ok(Some(value.clone())),
            _ => Err(CallError::InvalidArgument),
        },
    }
}

fn attachment_argument(
    event: &Invocation,
    name: &str,
) -> Result<Option<nelfie::api::discord_types::Attachment>, CallError> {
    match event
        .arguments
        .iter()
        .find(|argument| argument.name == name)
    {
        None => Ok(None),
        Some(argument) => match &argument.value {
            ArgumentValue::Attachment(value) => Ok(Some(value.clone())),
            _ => Err(CallError::InvalidArgument),
        },
    }
}

fn check_draft_capacity() -> Result<(), CallError> {
    let now = monotonic_clock::now();
    DRAFTS.with(|drafts| {
        let mut drafts = drafts.borrow_mut();
        drafts.retain(|_, draft| now.saturating_sub(draft.created_at) < DRAFT_TTL_NS);
        if drafts.len() >= MAX_DRAFTS {
            Err(CallError::Busy)
        } else {
            Ok(())
        }
    })
}

fn remember_draft(id: &str, guild: u64, channel: u64, user: u64) -> Result<(), CallError> {
    validate_job_id(id)?;
    let now = monotonic_clock::now();
    DRAFTS.with(|drafts| {
        let mut drafts = drafts.borrow_mut();
        drafts.retain(|_, draft| now.saturating_sub(draft.created_at) < DRAFT_TTL_NS);
        if drafts.len() >= MAX_DRAFTS {
            return Err(CallError::Busy);
        }
        drafts.insert(
            id.to_owned(),
            PendingDraft {
                guild,
                channel,
                user,
                created_at: now,
            },
        );
        Ok(())
    })
}

fn get_draft(id: &str, guild: u64, context: &ToolContext) -> Result<PendingDraft, CallError> {
    validate_job_id(id)?;
    let now = monotonic_clock::now();
    DRAFTS.with(|drafts| {
        let mut drafts = drafts.borrow_mut();
        drafts.retain(|_, draft| now.saturating_sub(draft.created_at) < DRAFT_TTL_NS);
        let draft = drafts.get(id).cloned().ok_or(CallError::NotFound)?;
        if draft.guild != guild
            || context.channel != Some(draft.channel)
            || context.user != Some(draft.user)
        {
            return Err(CallError::PermissionDenied);
        }
        Ok(draft)
    })
}

fn forget_draft(id: &str) {
    DRAFTS.with(|drafts| {
        drafts.borrow_mut().remove(id);
    });
}

fn error_name(error: CallError) -> &'static str {
    match error {
        CallError::NotDeclared => "権限が宣言されていません",
        CallError::PermissionDenied => "WorkerのHTTP Origin承認を確認してください",
        CallError::NotFound => "JobまたはDraftが見つかりません",
        CallError::InvalidArgument => "入力を確認してください",
        CallError::Unavailable => "Renderer Workerへ接続できません",
        CallError::Unsupported => "この入力形式には対応していません",
        CallError::Conflict => "状態が競合しました",
        CallError::Busy => "Renderer Workerが混雑しています",
        CallError::LimitExceeded => "入力または生成物が上限を超えています",
        CallError::Timeout => "レンダーが期限を超えました",
        CallError::Cancelled => "処理がキャンセルされました",
        CallError::InvalidResult => "Renderer Workerの応答が不正です",
        CallError::Internal => "内部エラーが発生しました",
    }
}

fn discord_call_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
        DiscordError::InteractionExpired | DiscordError::AlreadyResponded => {
            CallError::InvalidResult
        }
    }
}

async fn render_latex(expression: &str) -> Result<(Url, JobState, String), CallError> {
    if expression.trim().is_empty() || expression.len() > MAX_EXPRESSION_BYTES {
        return Err(CallError::InvalidArgument);
    }
    let request = serde_json::to_value(LatexJobRequest {
        engine: "tex-expression",
        expression: expression.to_owned(),
    })
    .map_err(|_| CallError::InvalidArgument)?;
    render_job(request).await
}

async fn render_typst(request: Value) -> Result<(Url, JobState, String), CallError> {
    render_job(request).await
}

async fn output_files(
    origin: &Url,
    id: &str,
    state: &JobState,
    format: &str,
) -> Result<Vec<RenderedFile>, CallError> {
    validate_job_state(state)?;
    let expected_mime = match format {
        "pdf" => "application/pdf",
        "png" => "image/png",
        "svg" => "image/svg+xml",
        _ => return Err(CallError::InvalidArgument),
    };
    if (format == "pdf" && state.files.len() != 1)
        || (format != "pdf" && state.files.len() != state.page_count.unwrap_or_default())
    {
        return Err(CallError::InvalidResult);
    }
    let mut files = Vec::with_capacity(state.files.len());
    for metadata in &state.files {
        if metadata.mime != expected_mime {
            return Err(CallError::InvalidResult);
        }
        let route = format!("/v1/jobs/{id}/files/{}", metadata.index);
        let reply = http_request(origin, Method::Get, &route, None).await?;
        if reply.mime != expected_mime
            || reply.bytes.len() as u64 != metadata.length
            || reply.bytes.is_empty()
        {
            return Err(CallError::InvalidResult);
        }
        files.push(RenderedFile {
            name: metadata.name.clone(),
            mime: metadata.mime.clone(),
            bytes: reply.bytes,
        });
    }
    Ok(files)
}

async fn send_files_to_channel(
    channel: u64,
    files: &[RenderedFile],
    label: &str,
) -> Result<Vec<u64>, CallError> {
    if files.is_empty() || files.len() > MAX_OUTPUT_FILES {
        return Err(CallError::InvalidResult);
    }
    let mut message_ids = Vec::new();
    for (batch_index, batch) in files.chunks(MAX_DISCORD_FILES_PER_MESSAGE).enumerate() {
        let start = batch_index * MAX_DISCORD_FILES_PER_MESSAGE + 1;
        let end = start + batch.len() - 1;
        let text = if files.len() == 1 {
            label.to_owned()
        } else {
            format!("{label}（{start}–{end} / {}ページ）", files.len())
        };
        let attachments = batch
            .iter()
            .map(|file| raw_file(file.name.clone(), file.mime.clone(), file.bytes.clone()))
            .collect();
        let message = discord_message::send(
            channel,
            SendMessage {
                body: Draft {
                    text,
                    embeds: Vec::new(),
                    attachments,
                    buttons: Vec::new(),
                    mentions: None,
                },
                reply: None,
                tts: false,
                poll: None,
                stickers: Vec::new(),
            },
        )
        .await
        .map_err(discord_call_error)?;
        message_ids.push(message.id);
    }
    Ok(message_ids)
}

async fn reply_interaction(
    event: &Invocation,
    text: String,
    files: &[RenderedFile],
) -> Result<(), CallError> {
    if files.is_empty() {
        return Err(CallError::InvalidResult);
    }
    let first = files.len().min(MAX_DISCORD_FILES_PER_MESSAGE);
    let attachments = files[..first]
        .iter()
        .map(|file| raw_file(file.name.clone(), file.mime.clone(), file.bytes.clone()))
        .collect();
    let response = discord_interaction::original_edit(
        event.id.clone(),
        EditMessage {
            text: Some(text),
            embeds: None,
            keep_attachments: None,
            add_attachments: attachments,
            buttons: None,
            mentions: None,
            suppress_embeds: None,
        },
    )
    .await
    .map_err(discord_call_error)?;
    if response.channel != event.channel {
        return Err(CallError::InvalidResult);
    }
    for (batch_index, batch) in files[first..]
        .chunks(MAX_DISCORD_FILES_PER_MESSAGE)
        .enumerate()
    {
        let start = first + batch_index * MAX_DISCORD_FILES_PER_MESSAGE + 1;
        let end = start + batch.len() - 1;
        let attachments = batch
            .iter()
            .map(|file| raw_file(file.name.clone(), file.mime.clone(), file.bytes.clone()))
            .collect();
        discord_interaction::followup_send(
            event.id.clone(),
            Draft {
                text: format!("追加ページ（{start}–{end} / {}ページ）", files.len()),
                embeds: Vec::new(),
                attachments,
                buttons: Vec::new(),
                mentions: None,
            },
            false,
        )
        .await
        .map_err(discord_call_error)?;
    }
    Ok(())
}

async fn execute_command(
    event: &Invocation,
) -> Result<(String, Vec<RenderedFile>, Url, String), CallError> {
    if event.root != PLUGIN_ID {
        return Err(CallError::InvalidArgument);
    }
    match event.path.as_slice() {
        [path] if path == "tex" => {
            check_arguments(event, &["expression"])?;
            let expression =
                text_argument(event, "expression")?.ok_or(CallError::InvalidArgument)?;
            let (origin, state, id) = render_latex(&expression).await?;
            let files = match output_files(&origin, &id, &state, "png").await {
                Ok(files) => files,
                Err(error) => {
                    let _ = delete_job(&origin, &id).await;
                    return Err(error);
                }
            };
            if files.len() != 1 || files[0].mime != "image/png" {
                return Err(CallError::InvalidResult);
            }
            Ok(("LaTeX数式を生成しました。".to_owned(), files, origin, id))
        }
        [path] if path == "typst" => {
            let request = typst_request_from_command(event).await?;
            let format = request
                .get("format")
                .and_then(Value::as_str)
                .ok_or(CallError::InvalidArgument)?
                .to_owned();
            let (origin, state, id) = render_typst(request).await?;
            let files = match output_files(&origin, &id, &state, &format).await {
                Ok(files) => files,
                Err(error) => {
                    let _ = delete_job(&origin, &id).await;
                    return Err(error);
                }
            };
            Ok((
                format!("Typst文書を生成しました（{format}）。"),
                files,
                origin,
                id,
            ))
        }
        _ => Err(CallError::InvalidArgument),
    }
}

impl CommandGuest for Plugin {
    async fn execute(event: Invocation) -> Result<(), CallError> {
        discord_interaction::defer(event.id.clone(), false)
            .await
            .map_err(discord_call_error)?;
        match execute_command(&event).await {
            Ok((text, files, origin, id)) => {
                let result = reply_interaction(&event, text, &files).await;
                let _ = delete_job(&origin, &id).await;
                result
            }
            Err(error) => {
                discord_interaction::original_edit(
                    event.id,
                    EditMessage {
                        text: Some(format!("文書を生成できませんでした: {}", error_name(error))),
                        embeds: None,
                        keep_attachments: None,
                        add_attachments: Vec::new(),
                        buttons: None,
                        mentions: None,
                        suppress_embeds: None,
                    },
                )
                .await
                .map_err(discord_call_error)?;
                Ok(())
            }
        }
    }
}

impl ToolGuest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![
            tool_definition(
                "latex-expr-render",
                "Render a LaTeX mathematical expression to PNG and post it once to the specified channel. Do not duplicate the post after success.",
                json!({
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "pattern": "^[0-9]{1,20}$" },
                        "reply_to": { "type": "string", "pattern": "^[0-9]{1,20}$" },
                        "expression": { "type": "string", "minLength": 1, "maxLength": MAX_EXPRESSION_BYTES }
                    },
                    "required": ["expression", "channel_id"],
                    "additionalProperties": false
                }),
                false,
            ),
            tool_definition(
                "typst-render",
                "Render Typst and return a PDF containing every page as a preview. This does not post the final document. For an uploaded .typ attachment, omit source and provide that attachment. Review the preview and warnings, then use typst-publish with the exact draft_id only when the user asks to publish. format selects pdf, png, or svg final output.",
                json!({
                    "type": "object",
                    "properties": {
                        "source": {
                            "type": "string",
                            "description": "Typst source. Omit when the user supplied a .typ attachment."
                        },
                        "format": {
                            "type": "string",
                            "enum": ["pdf", "png", "svg"]
                        }
                    },
                    "required": [],
                    "additionalProperties": false
                }),
                true,
            ),
            tool_definition(
                "typst-publish",
                "Publish the exact Typst draft returned by an earlier typst-render call to the current Discord channel. Use only after the preview was returned and the user asks to post it.",
                json!({
                    "type": "object",
                    "properties": {
                        "draft_id": { "type": "string", "pattern": "^[0-9a-f]{32}$" }
                    },
                    "required": ["draft_id"],
                    "additionalProperties": false
                }),
                false,
            ),
        ])
    }

    async fn invoke(
        requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        if id.plugin != PLUGIN_ID {
            return Err(CallError::NotFound);
        }
        match id.name.as_str() {
            "latex-expr-render" => {
                let input = ToolInput::<LatexInput, File>::decode(arguments)
                    .map_err(|_| CallError::InvalidArgument)?;
                if !input.attachments.is_empty() {
                    return Err(CallError::InvalidArgument);
                }
                let input = input.body;
                let channel = parse_snowflake(&input.channel_id)?;
                let reply = input
                    .reply_to
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .map(parse_snowflake)
                    .transpose()?;
                let (origin, state, job_id) = render_latex(&input.expression).await?;
                let files = match output_files(&origin, &job_id, &state, "png").await {
                    Ok(files) => files,
                    Err(error) => {
                        let _ = delete_job(&origin, &job_id).await;
                        return Err(error);
                    }
                };
                if files.len() != 1 || files[0].mime != "image/png" {
                    let _ = delete_job(&origin, &job_id).await;
                    return Err(CallError::InvalidResult);
                }
                let posted = match discord_message::send(
                    channel,
                    SendMessage {
                        body: Draft {
                            text: String::new(),
                            embeds: Vec::new(),
                            attachments: vec![raw_file(
                                "latex.png".to_owned(),
                                "image/png".to_owned(),
                                files[0].bytes.clone(),
                            )],
                            buttons: Vec::new(),
                            mentions: None,
                        },
                        reply,
                        tts: false,
                        poll: None,
                        stickers: Vec::new(),
                    },
                )
                .await
                {
                    Ok(posted) => posted,
                    Err(error) => {
                        let _ = delete_job(&origin, &job_id).await;
                        return Err(discord_call_error(error));
                    }
                };
                let _ = delete_job(&origin, &job_id).await;
                Ok(ToolValue {
                    body: json!({
                        "status": "posted",
                        "channel_id": channel.to_string(),
                        "message_id": posted.id.to_string(),
                        "expression": input.expression,
                        "note": "already_posted_to_discord_do_not_repeat"
                    })
                    .to_string(),
                    attachments: Vec::new(),
                })
            }
            "typst-render" => {
                let context = context.ok_or(CallError::InvalidArgument)?;
                let channel = context.channel.ok_or(CallError::InvalidArgument)?;
                let user = context.user.ok_or(CallError::InvalidArgument)?;
                check_draft_capacity()?;
                let input = ToolInput::<TypstInput, File>::decode(arguments)
                    .map_err(|_| CallError::InvalidArgument)?;
                let requested_format = parse_format(input.body.format.as_deref())?;
                let request = typst_request_from_tool(input.body, input.attachments).await?;
                let (origin, state, job_id) = render_typst(request).await?;
                let preview_meta = match state.preview.as_ref() {
                    Some(preview) if preview.mime == "application/pdf" => preview,
                    _ => {
                        let _ = delete_job(&origin, &job_id).await;
                        return Err(CallError::InvalidResult);
                    }
                };
                let preview = match fetch_binary(
                    &origin,
                    &format!("/v1/jobs/{job_id}/preview"),
                    &preview_meta.mime,
                    preview_meta.length,
                )
                .await
                {
                    Ok(preview) if preview.starts_with(b"%PDF-") => preview,
                    Ok(_) => {
                        let _ = delete_job(&origin, &job_id).await;
                        return Err(CallError::InvalidResult);
                    }
                    Err(error) => {
                        let _ = delete_job(&origin, &job_id).await;
                        return Err(error);
                    }
                };
                if remember_draft(&job_id, requester.guild, channel, user).is_err() {
                    let _ = delete_job(&origin, &job_id).await;
                    return Err(CallError::Busy);
                }
                Ok(ToolValue {
                    body: json!({
                        "status": "preview_ready",
                        "draft_id": job_id,
                        "format": requested_format,
                        "page_count": state.page_count,
                        "warning_count": state.warnings.len(),
                        "warnings": state.warnings,
                        "note": "All pages are included in the attached PDF preview. This draft has not been posted. Review it and call typst-publish with this exact draft_id only if the user asks to publish."
                    })
                    .to_string(),
                    attachments: vec![File {
                        name: "typst-preview.pdf".to_owned(),
                        data: binary("application/pdf", preview),
                    }],
                })
            }
            "typst-publish" => {
                let input = ToolInput::<PublishInput, File>::decode(arguments)
                    .map_err(|_| CallError::InvalidArgument)?;
                if !input.attachments.is_empty() {
                    return Err(CallError::InvalidArgument);
                }
                let context = context.ok_or(CallError::InvalidArgument)?;
                let input = input.body;
                get_draft(&input.draft_id, requester.guild, &context)?;
                let origin = client_origin().await?;
                let state = wait_for_job(&origin, &input.draft_id).await?;
                let format = state
                    .files
                    .first()
                    .and_then(|file| {
                        file.name
                            .rsplit_once('.')
                            .map(|(_, ext)| ext.to_ascii_lowercase())
                    })
                    .ok_or(CallError::InvalidResult)?;
                if !matches!(format.as_str(), "pdf" | "png" | "svg") {
                    return Err(CallError::InvalidResult);
                }
                let files = output_files(&origin, &input.draft_id, &state, &format).await?;
                let channel = context.channel.ok_or(CallError::InvalidArgument)?;
                let message_ids =
                    send_files_to_channel(channel, &files, "レビュー済みのTypst出力です。").await?;
                let _ = delete_job(&origin, &input.draft_id).await;
                forget_draft(&input.draft_id);
                Ok(ToolValue {
                    body: json!({
                        "status": "published",
                        "format": format,
                        "channel_id": channel.to_string(),
                        "message_ids": message_ids.iter().map(ToString::to_string).collect::<Vec<_>>(),
                        "page_count": state.page_count,
                        "note": "already_published_to_discord_do_not_repeat"
                    })
                    .to_string(),
                    attachments: Vec::new(),
                })
            }
            _ => Err(CallError::NotFound),
        }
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

export!(Plugin);
