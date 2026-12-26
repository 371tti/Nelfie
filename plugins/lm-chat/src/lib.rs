wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-lm-chat;
        world guest {
            import nelfie:api/lm-provider-catalog@0.2.0;
            import nelfie:api/lm-provider-generation@0.2.0;
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/lm-chat-session-service@0.2.0;
        }
    "#,
});

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

use exports::nelfie::api::lm_chat_session_service::Guest;
use futures_channel::oneshot;
use futures_util::future::Either;
use nelfie::api::{
    common::{Binary, CallError, Caller, File},
    lm_chat_types::{
        ChatError, ForkSource, Session, SessionOptions, Tools, Turn, TurnEvent, TurnInput,
        TurnResult,
    },
    lm_provider_catalog, lm_provider_generation, lm_tool,
    lm_types::{
        Content, FinishReason, Generation, GenerationEvent, InputItem, Modality, Model,
        OutputFormat, OutputItem, ProviderError, Task, ToolCall, ToolContext, ToolDefinition,
        ToolId, ToolOutput, ToolValue, Usage,
    },
};

nelfie_plugin_sdk::stream_api!(
    LmProviderEvents,
    wit_bindgen::StreamReader<GenerationEvent>,
    GenerationEvent
);
nelfie_plugin_sdk::clock_api!(
    PluginClock,
    wasip3::clocks::system_clock::now,
    wasip3::clocks::monotonic_clock::now,
    wasip3::clocks::monotonic_clock::wait_for
);

const SESSION_IDLE_TTL_MS: u64 = 30 * 60 * 1000;
const SESSION_IDLE_TTL_NS: u64 = SESSION_IDLE_TTL_MS * 1_000_000;
const MAX_SESSIONS: usize = 4096;
const MAX_HISTORY_ITEMS: usize = 256;
const MAX_HISTORY_BYTES: usize = 512 * 1024;
const MAX_TURN_PARTS: usize = 128;
const MAX_TURN_BINARY_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOOL_ATTACHMENTS: usize = 16;
const MAX_TOOL_ROUNDS: usize = 8;
const MAX_TOOL_DEFINITIONS: usize = 128;
const MAX_INSTRUCTION_BYTES: usize = 16 * 1024;
const MAX_CATALOG_MODELS: usize = 512;

thread_local! {
    static SESSIONS: RefCell<BTreeMap<String, ChatSession>> = const { RefCell::new(BTreeMap::new()) };
    static NEXT_ID: Cell<u64> = const { Cell::new(0) };
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ToolKey {
    plugin: String,
    name: String,
}

impl From<ToolId> for ToolKey {
    fn from(value: ToolId) -> Self {
        Self {
            plugin: value.plugin,
            name: value.name,
        }
    }
}

impl ToolKey {
    fn to_wit(&self) -> ToolId {
        ToolId {
            plugin: self.plugin.clone(),
            name: self.name.clone(),
        }
    }
}

#[derive(Clone)]
enum ToolPolicy {
    Disabled,
    Configured,
    Allow(BTreeSet<ToolKey>),
}

impl TryFrom<Tools> for ToolPolicy {
    type Error = ChatError;

    fn try_from(value: Tools) -> Result<Self, Self::Error> {
        Ok(match value {
            Tools::Disabled => Self::Disabled,
            Tools::Configured => Self::Configured,
            Tools::Allow(ids) => {
                if ids.len() > MAX_TOOL_DEFINITIONS {
                    return Err(ChatError::Call(CallError::LimitExceeded));
                }
                Self::Allow(ids.into_iter().map(ToolKey::from).collect())
            }
        })
    }
}

#[derive(Clone)]
struct Owner {
    guild: u64,
    plugin_id: String,
    plugin_version: String,
    plugin_hash: String,
    activation: u64,
}

impl From<&Caller> for Owner {
    fn from(caller: &Caller) -> Self {
        Self {
            guild: caller.guild,
            plugin_id: caller.plugin.id.clone(),
            plugin_version: caller.plugin.version.clone(),
            plugin_hash: caller.plugin.wasm_sha256.clone(),
            activation: caller.activation,
        }
    }
}

impl Owner {
    fn matches(&self, caller: &Caller) -> bool {
        self.guild == caller.guild
            && self.plugin_id == caller.plugin.id
            && self.plugin_version == caller.plugin.version
            && self.plugin_hash == caller.plugin.wasm_sha256
            && self.activation == caller.activation
    }
}

struct ActiveTurn {
    id: String,
    cancel: Option<oneshot::Sender<()>>,
}

struct ChatSession {
    owner: Owner,
    instruction: Option<String>,
    model: Option<String>,
    tools: ToolPolicy,
    history: Rc<Vec<HistoryItem>>,
    last_activity_ns: u64,
    active: Option<ActiveTurn>,
}

#[derive(Clone)]
enum HistoryItem {
    User(String),
    Assistant(String),
    ToolCall {
        id: String,
        tool: ToolKey,
        arguments: String,
    },
    ToolResult {
        id: String,
        body: String,
        failed: bool,
        cached_files: Option<String>,
    },
}

#[derive(Clone)]
enum StoredContent {
    Text(String),
    Image(StoredBinary),
    Audio(StoredBinary),
    Video(StoredBinary),
    File(String, StoredBinary),
}

#[derive(Clone)]
struct StoredBinary {
    mime: String,
    length: Option<u64>,
    bytes: Vec<u8>,
}

#[derive(Clone)]
struct StoredFile {
    name: String,
    data: StoredBinary,
}

#[derive(Clone)]
struct StoredToolValue {
    body: String,
    attachments: Vec<StoredFile>,
}

struct Probe;

impl Guest for Probe {
    async fn create(requester: Caller, options: SessionOptions) -> Result<Session, ChatError> {
        prune_expired();
        let (instruction, model, tools) = parse_options(options)?;
        if let Some(model) = &model {
            ensure_model_available(model).await?;
        }
        if session_count() >= MAX_SESSIONS {
            return Err(ChatError::Call(CallError::LimitExceeded));
        }
        let id = next_id("session")?;
        let now = PluginClock::monotonic_ns();
        SESSIONS.with(|sessions| {
            sessions.borrow_mut().insert(
                id.clone(),
                ChatSession {
                    owner: Owner::from(&requester),
                    instruction,
                    model,
                    tools,
                    history: Rc::new(Vec::new()),
                    last_activity_ns: now,
                    active: None,
                },
            );
        });
        Ok(Session {
            id,
            idle_ttl_ms: SESSION_IDLE_TTL_MS,
        })
    }

    async fn fork(
        requester: Caller,
        source: ForkSource,
        options: SessionOptions,
    ) -> Result<Session, ChatError> {
        prune_expired();
        let (instruction, model, tools) = parse_options(options)?;
        let owner = Owner::from(&requester);
        let (history, inherited_instruction, inherited_model) = match source {
            ForkSource::Session(source_id) => {
                let (history, instruction, inherited_model) = SESSIONS
                    .with(|sessions| {
                        let mut sessions = sessions.borrow_mut();
                        let source = sessions.get_mut(&source_id).ok_or(CallError::NotFound)?;
                        if !source.owner.matches(&requester) {
                            return Err(CallError::NotFound);
                        }
                        if source.active.is_some() {
                            return Err(CallError::Busy);
                        }
                        source.last_activity_ns = PluginClock::monotonic_ns();
                        Ok((
                            Rc::clone(&source.history),
                            source.instruction.clone(),
                            source.model.clone(),
                        ))
                    })
                    .map_err(ChatError::Call)?;
                (history, instruction, inherited_model)
            }
            ForkSource::Channel(_) => return Err(ChatError::Call(CallError::Unsupported)),
        };
        let model = model.or(inherited_model);
        if let Some(model) = &model {
            ensure_model_available(model).await?;
        }
        if session_count() >= MAX_SESSIONS {
            return Err(ChatError::Call(CallError::LimitExceeded));
        }
        let id = next_id("session")?;
        SESSIONS.with(|sessions| {
            sessions.borrow_mut().insert(
                id.clone(),
                ChatSession {
                    owner,
                    instruction: instruction.or(inherited_instruction),
                    model,
                    tools,
                    history,
                    last_activity_ns: PluginClock::monotonic_ns(),
                    active: None,
                },
            );
        });
        Ok(Session {
            id,
            idle_ttl_ms: SESSION_IDLE_TTL_MS,
        })
    }

    async fn run_turn(
        requester: Caller,
        session_id: String,
        input: TurnInput,
    ) -> Result<Turn, ChatError> {
        prune_expired();
        let turn_id = next_id("turn")?;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let (history, instruction, model, tools) = SESSIONS
            .with(|sessions| {
                let mut sessions = sessions.borrow_mut();
                let session = sessions.get_mut(&session_id).ok_or(CallError::NotFound)?;
                if !session.owner.matches(&requester) {
                    return Err(CallError::NotFound);
                }
                if session.active.is_some() {
                    return Err(CallError::Busy);
                }
                session.last_activity_ns = PluginClock::monotonic_ns();
                session.active = Some(ActiveTurn {
                    id: turn_id.clone(),
                    cancel: Some(cancel_tx),
                });
                Ok((
                    Rc::clone(&session.history),
                    session.instruction.clone(),
                    session.model.clone(),
                    session.tools.clone(),
                ))
            })
            .map_err(ChatError::Call)?;

        let (events_writer, events) = wit_stream::new::<TurnEvent>();
        let (done_writer, done) = wit_future::new(|| Err(ChatError::Call(CallError::Cancelled)));
        let id = turn_id.clone();
        wit_bindgen::spawn_local(async move {
            let task = async move {
                run_turn_transaction(history, instruction, model, tools, input, events_writer).await
            };
            let result =
                match futures_util::future::select(Box::pin(task), Box::pin(cancel_rx)).await {
                    Either::Left((result, _)) => result,
                    Either::Right((_, _)) => Err(ChatError::Call(CallError::Cancelled)),
                };
            finish_turn(&session_id, &turn_id, &result);
            let result = result.map(|(turn, _)| turn);
            let _ = done_writer.write(result).await;
        });

        Ok(Turn { id, events, done })
    }

    async fn cancel_turn(
        requester: Caller,
        session_id: String,
        turn_id: String,
    ) -> Result<bool, ChatError> {
        prune_expired();
        SESSIONS
            .with(|sessions| {
                let mut sessions = sessions.borrow_mut();
                let session = sessions.get_mut(&session_id).ok_or(CallError::NotFound)?;
                if !session.owner.matches(&requester) {
                    return Err(CallError::NotFound);
                }
                let Some(active) = session.active.as_mut() else {
                    return Ok(false);
                };
                if active.id != turn_id {
                    return Ok(false);
                }
                let Some(cancel) = active.cancel.take() else {
                    return Ok(false);
                };
                Ok(cancel.send(()).is_ok())
            })
            .map_err(ChatError::Call)
    }

    async fn close(requester: Caller, session_id: String) -> Result<(), ChatError> {
        let removed = SESSIONS.with(|sessions| {
            let mut sessions = sessions.borrow_mut();
            let session = sessions.get(&session_id).ok_or(CallError::NotFound)?;
            if !session.owner.matches(&requester) {
                return Err(CallError::NotFound);
            }
            let mut session = sessions.remove(&session_id).ok_or(CallError::NotFound)?;
            if let Some(active) = session.active.as_mut()
                && let Some(cancel) = active.cancel.take()
            {
                let _ = cancel.send(());
            }
            Ok(())
        });
        removed.map_err(ChatError::Call)
    }
}

fn parse_options(
    options: SessionOptions,
) -> Result<(Option<String>, Option<String>, ToolPolicy), ChatError> {
    if options
        .instruction
        .as_ref()
        .is_some_and(|instruction| instruction.len() > MAX_INSTRUCTION_BYTES)
    {
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    if options
        .model
        .as_ref()
        .is_some_and(|model| model.is_empty() || model.len() > 200)
    {
        return Err(ChatError::Call(CallError::InvalidArgument));
    }
    Ok((
        options.instruction,
        options.model,
        ToolPolicy::try_from(options.tools)?,
    ))
}

async fn ensure_model_available(model_id: &str) -> Result<(), ChatError> {
    let found = nelfie_plugin_sdk::find_page(
        MAX_CATALOG_MODELS,
        nelfie_plugin_sdk::DEFAULT_MAX_PAGES,
        nelfie_plugin_sdk::DEFAULT_PAGE_SIZE,
        |after, limit| async move {
            let page = lm_provider_catalog::list_models(after, limit)
                .await
                .map_err(provider_error)?;
            Ok((page.models, page.next))
        },
        |model: &Model| model.id == model_id && supports_text_generation(model),
    )
    .await
    .map_err(catalog_page_error)?;
    if found.is_some() {
        return Ok(());
    }
    Err(ChatError::Call(CallError::InvalidArgument))
}

fn supports_text_generation(model: &Model) -> bool {
    model.capabilities.iter().any(|capability| {
        capability.task == Task::Generate
            && capability.inputs.contains(&Modality::Text)
            && capability.outputs.contains(&Modality::Text)
    })
}

fn catalog_page_error(error: nelfie_plugin_sdk::PageError<ChatError>) -> ChatError {
    match error {
        nelfie_plugin_sdk::PageError::Fetch(error) => error,
        nelfie_plugin_sdk::PageError::CursorCycle => ChatError::Call(CallError::InvalidResult),
        nelfie_plugin_sdk::PageError::LimitExceeded => ChatError::Call(CallError::LimitExceeded),
    }
}

fn next_id(prefix: &str) -> Result<String, ChatError> {
    NEXT_ID.with(|counter| {
        let current = counter.get();
        let next = current
            .checked_add(1)
            .ok_or(ChatError::Call(CallError::LimitExceeded))?;
        counter.set(next);
        Ok(format!("{prefix}-{next}"))
    })
}

fn session_count() -> usize {
    SESSIONS.with(|sessions| sessions.borrow().len())
}

fn prune_expired() {
    let now = PluginClock::monotonic_ns();
    SESSIONS.with(|sessions| {
        sessions.borrow_mut().retain(|_, session| {
            let expired = now.saturating_sub(session.last_activity_ns) >= SESSION_IDLE_TTL_NS;
            if expired
                && let Some(active) = session.active.as_mut()
                && let Some(cancel) = active.cancel.take()
            {
                let _ = cancel.send(());
            }
            !expired
        });
    });
}

fn finish_turn(
    session_id: &str,
    turn_id: &str,
    result: &Result<(TurnResult, Rc<Vec<HistoryItem>>), ChatError>,
) {
    SESSIONS.with(|sessions| {
        let mut sessions = sessions.borrow_mut();
        let Some(session) = sessions.get_mut(session_id) else {
            return;
        };
        if !session
            .active
            .as_ref()
            .is_some_and(|active| active.id == turn_id)
        {
            return;
        }
        if let Ok((_, history)) = result {
            session.history = Rc::clone(history);
        }
        session.active = None;
        session.last_activity_ns = PluginClock::monotonic_ns();
    });
}

async fn run_turn_transaction(
    mut history: Rc<Vec<HistoryItem>>,
    instruction: Option<String>,
    requested_model: Option<String>,
    tools: ToolPolicy,
    input: TurnInput,
    mut events: wit_bindgen::StreamWriter<TurnEvent>,
) -> Result<(TurnResult, Rc<Vec<HistoryItem>>), ChatError> {
    let tool_context = input.context.clone();
    let (user_parts, user_files) = store_turn_input(input).await?;
    let text = user_parts
        .iter()
        .filter_map(|part| match part {
            StoredContent::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    Rc::make_mut(&mut history).push(HistoryItem::User(text));
    trim_history(&mut history)?;

    let model = match requested_model {
        Some(model) => model,
        None => default_model().await?.id,
    };
    let mut cached_tool_values = BTreeMap::<String, StoredToolValue>::new();
    let mut output = Vec::new();
    let mut usage = None;

    for round in 0..=MAX_TOOL_ROUNDS {
        let definitions = available_tools(&tools).await?;
        let request = Generation {
            model: model.clone(),
            input: generation_input(
                &history,
                instruction.as_deref(),
                Some(user_parts.as_slice()),
                &cached_tool_values,
            ),
            max_output_tokens: Some(2048),
            temperature: None,
            format: OutputFormat::Text,
            choice: if definitions.is_empty() {
                nelfie::api::lm_types::ToolChoice::Disabled
            } else {
                nelfie::api::lm_types::ToolChoice::Auto
            },
            tools: definitions,
        };
        let (stream, done) = lm_provider_generation::generate(request)
            .await
            .map_err(provider_error)?;
        let result = nelfie_plugin_sdk::finish_stream(
            LmProviderEvents::new(stream),
            async { done.await.map_err(provider_error) },
            async |event| {
                if let GenerationEvent::TextDelta(text) = event
                    && !events
                        .write_all(vec![TurnEvent::TextDelta(text)])
                        .await
                        .is_empty()
                {
                    return Err(ChatError::Call(CallError::Cancelled));
                }
                Ok(())
            },
        )
        .await?;
        usage = add_usage(usage, result.usage);

        let mut calls = Vec::new();
        for item in result.output {
            match item {
                OutputItem::Message(content) => {
                    if output.len().saturating_add(content.len()) > MAX_TURN_PARTS {
                        return Err(ChatError::Call(CallError::LimitExceeded));
                    }
                    let text = content_text(&content);
                    if !text.is_empty() {
                        Rc::make_mut(&mut history).push(HistoryItem::Assistant(text));
                    }
                    output.extend(content);
                }
                OutputItem::ToolCall(call) => {
                    let key = ToolKey::from(call.tool.clone());
                    Rc::make_mut(&mut history).push(HistoryItem::ToolCall {
                        id: call.id.clone(),
                        tool: key,
                        arguments: call.arguments.clone(),
                    });
                    calls.push(call);
                }
            }
        }
        if calls.is_empty() {
            if result.reason == FinishReason::ToolCalls {
                return Err(ChatError::ProviderFailed);
            }
            trim_history(&mut history)?;
            clear_transient_tool_files(&mut history);
            return Ok((
                TurnResult {
                    output,
                    reason: result.reason,
                    usage,
                },
                history,
            ));
        }
        if round == MAX_TOOL_ROUNDS {
            return Err(ChatError::Call(CallError::LimitExceeded));
        }

        let definitions = available_tools(&tools).await?;
        for (index, call) in calls.into_iter().enumerate() {
            execute_tool(
                &mut history,
                &mut cached_tool_values,
                &mut events,
                &definitions,
                call,
                &user_files,
                tool_context.clone(),
                index,
            )
            .await?;
        }
        trim_history(&mut history)?;
    }
    Err(ChatError::ProviderFailed)
}

async fn default_model() -> Result<Model, ChatError> {
    nelfie_plugin_sdk::find_page(
        MAX_CATALOG_MODELS,
        nelfie_plugin_sdk::DEFAULT_MAX_PAGES,
        nelfie_plugin_sdk::DEFAULT_PAGE_SIZE,
        |after, limit| async move {
            let page = lm_provider_catalog::list_models(after, limit)
                .await
                .map_err(provider_error)?;
            Ok((page.models, page.next))
        },
        supports_text_generation,
    )
    .await
    .map_err(catalog_page_error)?
    .ok_or(ChatError::ProviderUnavailable)
}

async fn available_tools(policy: &ToolPolicy) -> Result<Vec<ToolDefinition>, ChatError> {
    if matches!(policy, ToolPolicy::Disabled) {
        return Ok(Vec::new());
    }
    let tools = lm_tool::list().await.map_err(ChatError::Call)?;
    let filtered = tools
        .into_iter()
        .filter(|tool| match policy {
            ToolPolicy::Disabled => false,
            ToolPolicy::Configured => true,
            ToolPolicy::Allow(allowed) => allowed.contains(&ToolKey {
                plugin: tool.id.plugin.clone(),
                name: tool.id.name.clone(),
            }),
        })
        .take(MAX_TOOL_DEFINITIONS + 1)
        .collect::<Vec<_>>();
    if filtered.len() > MAX_TOOL_DEFINITIONS {
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    Ok(filtered)
}

async fn execute_tool(
    history: &mut Rc<Vec<HistoryItem>>,
    cached_values: &mut BTreeMap<String, StoredToolValue>,
    events: &mut wit_bindgen::StreamWriter<TurnEvent>,
    definitions: &[ToolDefinition],
    call: ToolCall,
    user_files: &[StoredFile],
    tool_context: Option<ToolContext>,
    call_index: usize,
) -> Result<(), ChatError> {
    let key = ToolKey::from(call.tool);
    let Some(definition) = definitions
        .iter()
        .find(|tool| tool.id.plugin == key.plugin && tool.id.name == key.name)
    else {
        return Err(ChatError::ToolFailed(key.to_wit()));
    };
    let id = key.to_wit();
    write_turn_event(events, TurnEvent::ToolStarted(id.clone())).await?;
    let arguments = ToolValue {
        body: call.arguments.clone(),
        attachments: if definition.accepts_attachments {
            user_files.iter().map(restore_file).collect()
        } else {
            Vec::new()
        },
    };
    let value = lm_tool::invoke(id.clone(), arguments, tool_context)
        .await
        .map_err(|_| ChatError::ToolFailed(id.clone()))?;
    let (body, attachments) = store_tool_value(value).await?;
    write_turn_event(events, TurnEvent::ToolFinished(id)).await?;

    let cache_key = format!("{}:{}", call.id, call_index);
    Rc::make_mut(history).push(HistoryItem::ToolResult {
        id: call.id,
        body: body.clone(),
        failed: false,
        cached_files: Some(cache_key.clone()),
    });
    cached_values.insert(cache_key, StoredToolValue { body, attachments });
    Ok(())
}

async fn write_turn_event(
    events: &mut wit_bindgen::StreamWriter<TurnEvent>,
    event: TurnEvent,
) -> Result<(), ChatError> {
    if events.write_all(vec![event]).await.is_empty() {
        Ok(())
    } else {
        Err(ChatError::Call(CallError::Cancelled))
    }
}

fn generation_input(
    history: &[HistoryItem],
    instruction: Option<&str>,
    current_parts: Option<&[StoredContent]>,
    cached_tool_values: &BTreeMap<String, StoredToolValue>,
) -> Vec<InputItem> {
    let mut input = Vec::with_capacity(history.len() + usize::from(instruction.is_some()));
    if let Some(instruction) = instruction {
        input.push(InputItem::Instruction(instruction.to_owned()));
    }
    for (index, item) in history.iter().enumerate() {
        match item {
            HistoryItem::User(text) if index + 1 == history.len() && current_parts.is_some() => {
                input.push(InputItem::User(
                    current_parts
                        .unwrap()
                        .iter()
                        .cloned()
                        .map(restore_content)
                        .collect(),
                ));
            }
            HistoryItem::User(text) => {
                input.push(InputItem::User(vec![Content::Text(text.clone())]))
            }
            HistoryItem::Assistant(text) => {
                input.push(InputItem::Assistant(vec![Content::Text(text.clone())]));
            }
            HistoryItem::ToolCall {
                id,
                tool,
                arguments,
            } => input.push(InputItem::ToolCall(ToolCall {
                id: id.clone(),
                tool: tool.to_wit(),
                arguments: arguments.clone(),
            })),
            HistoryItem::ToolResult {
                id,
                body,
                failed,
                cached_files,
            } => {
                let value = cached_files
                    .as_ref()
                    .and_then(|key| cached_tool_values.get(key));
                input.push(InputItem::ToolResult(ToolOutput {
                    id: id.clone(),
                    value: ToolValue {
                        body: value.map_or_else(|| body.clone(), |value| value.body.clone()),
                        attachments: value.map_or_else(Vec::new, |value| {
                            value.attachments.iter().map(restore_file).collect()
                        }),
                    },
                    failed: *failed,
                }));
            }
        }
    }
    input
}

fn content_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|part| match part {
            Content::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

fn add_usage(current: Option<Usage>, next: Option<Usage>) -> Option<Usage> {
    match (current, next) {
        (None, None) => None,
        (Some(value), None) | (None, Some(value)) => Some(value),
        (Some(mut current), Some(next)) => {
            current.input_tokens = sum_usage(current.input_tokens, next.input_tokens);
            current.output_tokens = sum_usage(current.output_tokens, next.output_tokens);
            current.cached_input_tokens =
                sum_usage(current.cached_input_tokens, next.cached_input_tokens);
            current.reasoning_tokens = sum_usage(current.reasoning_tokens, next.reasoning_tokens);
            Some(current)
        }
    }
}

fn sum_usage(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.saturating_add(right)),
        (Some(value), None) | (None, Some(value)) => Some(value),
        (None, None) => None,
    }
}

fn provider_error(error: ProviderError) -> ChatError {
    match error {
        ProviderError::Call(error) => ChatError::Call(error),
        _ => ChatError::ProviderFailed,
    }
}

fn trim_history(history: &mut Rc<Vec<HistoryItem>>) -> Result<(), ChatError> {
    let items = Rc::make_mut(history);
    while items.len() > MAX_HISTORY_ITEMS || history_size(items) > MAX_HISTORY_BYTES {
        let Some(next_turn) = items
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(index, item)| matches!(item, HistoryItem::User(_)).then_some(index))
        else {
            return Err(ChatError::Call(CallError::LimitExceeded));
        };
        items.drain(..next_turn);
    }
    Ok(())
}

fn history_size(history: &[HistoryItem]) -> usize {
    history.iter().fold(0usize, |size, item| {
        size.saturating_add(match item {
            HistoryItem::User(text) | HistoryItem::Assistant(text) => text.len(),
            HistoryItem::ToolCall {
                id,
                tool,
                arguments,
            } => id
                .len()
                .saturating_add(tool.plugin.len())
                .saturating_add(tool.name.len())
                .saturating_add(arguments.len()),
            HistoryItem::ToolResult { id, body, .. } => id.len().saturating_add(body.len()),
        })
    })
}

fn clear_transient_tool_files(history: &mut Rc<Vec<HistoryItem>>) {
    for item in Rc::make_mut(history) {
        if let HistoryItem::ToolResult { cached_files, .. } = item {
            *cached_files = None;
        }
    }
}

async fn store_turn_input(
    input: TurnInput,
) -> Result<(Vec<StoredContent>, Vec<StoredFile>), ChatError> {
    if input.parts.len() > MAX_TURN_PARTS {
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    let mut total = 0usize;
    let mut parts = Vec::with_capacity(input.parts.len());
    let mut files = Vec::new();
    for part in input.parts {
        let stored = store_content(part, &mut total).await?;
        if let StoredContent::File(name, data) = &stored {
            files.push(StoredFile {
                name: name.clone(),
                data: data.clone(),
            });
        }
        parts.push(stored);
    }
    if files.len() > MAX_TOOL_ATTACHMENTS {
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    Ok((parts, files))
}

async fn store_content(content: Content, total: &mut usize) -> Result<StoredContent, ChatError> {
    Ok(match content {
        Content::Text(text) => StoredContent::Text(text),
        Content::Image(binary) => StoredContent::Image(store_binary(binary, total).await?),
        Content::Audio(binary) => StoredContent::Audio(store_binary(binary, total).await?),
        Content::Video(binary) => StoredContent::Video(store_binary(binary, total).await?),
        Content::File(file) => {
            let data = store_binary(file.data, total).await?;
            StoredContent::File(file.name, data)
        }
    })
}

async fn store_tool_value(value: ToolValue) -> Result<(String, Vec<StoredFile>), ChatError> {
    if value.attachments.len() > MAX_TOOL_ATTACHMENTS {
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    let mut total = 0usize;
    let mut attachments = Vec::with_capacity(value.attachments.len());
    for file in value.attachments {
        attachments.push(store_file(file, &mut total).await?);
    }
    Ok((value.body, attachments))
}

async fn store_file(file: File, total: &mut usize) -> Result<StoredFile, ChatError> {
    Ok(StoredFile {
        name: file.name,
        data: store_binary(file.data, total).await?,
    })
}

async fn store_binary(binary: Binary, total: &mut usize) -> Result<StoredBinary, ChatError> {
    let Binary {
        mime,
        length,
        bytes,
        done,
    } = binary;
    let bytes = bytes.collect().await;
    done.await.map_err(ChatError::Call)?;
    *total = total
        .checked_add(bytes.len())
        .filter(|total| *total <= MAX_TURN_BINARY_BYTES)
        .ok_or(ChatError::Call(CallError::LimitExceeded))?;
    if length.is_some_and(|length| length != bytes.len() as u64) {
        return Err(ChatError::Call(CallError::InvalidArgument));
    }
    Ok(StoredBinary {
        mime,
        length,
        bytes,
    })
}

fn restore_content(content: StoredContent) -> Content {
    match content {
        StoredContent::Text(text) => Content::Text(text),
        StoredContent::Image(binary) => Content::Image(restore_binary(binary)),
        StoredContent::Audio(binary) => Content::Audio(restore_binary(binary)),
        StoredContent::Video(binary) => Content::Video(restore_binary(binary)),
        StoredContent::File(name, data) => Content::File(File {
            name,
            data: restore_binary(data),
        }),
    }
}

fn restore_file(file: &StoredFile) -> File {
    File {
        name: file.name.clone(),
        data: restore_binary(file.data.clone()),
    }
}

fn restore_binary(binary: StoredBinary) -> Binary {
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let remainder = writer.write_all(binary.bytes).await;
        drop(writer);
        let result = if remainder.is_empty() {
            Ok(())
        } else {
            Err(CallError::Cancelled)
        };
        let _ = completion.write(result).await;
    });
    Binary {
        mime: binary.mime,
        length: binary.length,
        bytes,
        done,
    }
}

export!(Probe);
