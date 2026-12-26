use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use semver::Version;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use twilight_model::application::interaction::Interaction as GatewayInteraction;
use wasmtime::component::ResourceTable;
use wasmtime::component::{
    Accessor, Component, ComponentNamedList, Destination, FutureConsumer, FutureProducer,
    FutureReader, Instance, Lift, Linker, Lower, Source, StreamConsumer, StreamProducer,
    StreamReader, StreamResult, TaskGroupHook, TaskGroupId, TypedFunc,
};
use wasmtime::{AsContextMut, Store, StoreContextMut, StoreLimits, StoreLimitsBuilder};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};

use super::catalog::{DYNAMIC_HANDLER, LIFECYCLE};
use super::{AccessError, CallContext, Identity, Registry, Route};

pub(super) mod wit {
    wasmtime::component::bindgen!({
        path: "docs/wasi-api-scopes/wit",
        world: "contract-client",
    });
}
use wit::nelfie::api::common::{Binary, File};
use wit::nelfie::api::common::{CallError, Caller, PluginId};
use wit::nelfie::api::discord_types::{
    AutocompleteInvocation, Button, CommandChoice, Draft, Embed, Invocation, MentionPolicy,
};
use wit::nelfie::api::dynamic_types::{Error as DynamicError, Request};
use wit::nelfie::api::lm_chat_types::{
    ChatError, ForkSource, Session, SessionOptions, Turn, TurnEvent, TurnInput, TurnResult,
};
use wit::nelfie::api::lm_types::{
    Content, FinishReason, Generation, GenerationEvent, GenerationResult, ImageRequest, InputItem,
    ModelPage, OutputFormat, OutputItem, ProviderError, ToolCall, ToolChoice, ToolContext,
    ToolDefinition, ToolId, ToolOutput, ToolValue, Usage,
};

impl From<CallError> for ChatError {
    fn from(error: CallError) -> Self {
        Self::Call(error)
    }
}

const MAX_MEMORY_BYTES: usize = 256 * 1024 * 1024;
const MAX_PENDING: usize = 16;
const BINARY_BRIDGE_CHUNKS: usize = 1;
const BINARY_BRIDGE_CHUNK_BYTES: usize = 64 * 1024;
const MAX_GENERATION_BINARY_PARTS: usize = 16;
const MAX_CHAT_CONTENT_PARTS: usize = 128;
const MAX_TOOL_ATTACHMENTS: usize = 16;
const MAX_TOOL_DEFINITIONS: usize = 256;
const MAX_TOOL_DESCRIPTION_BYTES: usize = 4096;
const MAX_TOOL_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_TOOL_VALUE_BYTES: usize = 64 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const PLUGIN_STARTUP_TIMEOUT: Duration = Duration::from_secs(2 * 60);
const COMMAND_EXECUTION_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const COMMAND_AUTOCOMPLETE_TIMEOUT: Duration = Duration::from_millis(2_200);
const TOOL_INVOKE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

const CONFIG: &str = "nelfie:api/plugin-config@0.2.0";
const DISPATCHER: &str = "nelfie:api/dynamic-dispatcher@0.2.0";
const PROVIDER: &str = "nelfie:api/lm-provider-catalog@0.2.0";
const PROVIDER_GENERATION: &str = "nelfie:api/lm-provider-generation@0.2.0";
const PROVIDER_IMAGE_GENERATION: &str = "nelfie:api/lm-provider-image-generate@0.2.0";
const LM_TOOL_SERVICE: &str = "nelfie:api/lm-tool-service@0.2.0";
const LM_CHAT_SESSION: &str = "nelfie:api/lm-chat-session@0.2.0";
const LM_CHAT_SESSION_SERVICE: &str = "nelfie:api/lm-chat-session-service@0.2.0";
const LIST_MODELS: &str = "extension.lm.provider.list-models";
const GENERATE: &str = "extension.lm.provider.generate";
const IMAGE_GENERATE: &str = "extension.lm.provider.image.generate";
const COMMAND_SERVICE: &str = "nelfie:api/command-service@0.2.0";
const COMMAND_AUTOCOMPLETE_SERVICE: &str = "nelfie:api/command-autocomplete-service@0.2.0";
const DISCORD_FORMAT: &str = "nelfie:api/discord-format@0.2.0";
const FORMAT_MESSAGE: &str = "extension.discord.format.message";
const MAX_FORMAT_ATTACHMENTS: usize = 16;

pub(super) enum Job {
    Custom {
        context: CallContext,
        arguments: (Caller, Request),
        done: oneshot::Sender<Result<Vec<u8>, DynamicError>>,
    },
    ListModels {
        context: CallContext,
        arguments: (Option<String>, u16),
        done: oneshot::Sender<Result<ModelPage, ProviderError>>,
    },
    ListTools {
        context: CallContext,
        done: oneshot::Sender<Result<Vec<ToolDefinition>, CallError>>,
    },
    InvokeTool {
        context: CallContext,
        requester: Caller,
        id: ToolId,
        arguments: ToolValueRelay,
        tool_context: Option<ToolContext>,
        input_cancel: CancellationToken,
        call_cancel: CancellationToken,
        output_cancel: CancellationToken,
        done: oneshot::Sender<Result<ToolValueRelay, CallError>>,
    },
    ChatCreate {
        context: CallContext,
        requester: Caller,
        options: SessionOptions,
        done: oneshot::Sender<Result<Session, ChatError>>,
    },
    ChatFork {
        context: CallContext,
        requester: Caller,
        source: ForkSource,
        options: SessionOptions,
        done: oneshot::Sender<Result<Session, ChatError>>,
    },
    ChatRunTurn {
        context: CallContext,
        requester: Caller,
        session: String,
        input: TurnInputRelay,
        cancel: CancellationToken,
        done: oneshot::Sender<Result<TurnRelay, ChatError>>,
    },
    ChatCancelTurn {
        context: CallContext,
        requester: Caller,
        session: String,
        turn: String,
        done: oneshot::Sender<Result<bool, ChatError>>,
    },
    ChatClose {
        context: CallContext,
        requester: Caller,
        session: String,
        done: oneshot::Sender<Result<(), ChatError>>,
    },
    Generate {
        context: CallContext,
        cancel: CancellationToken,
        arguments: GenerationRelay,
        events: mpsc::Sender<GenerationEvent>,
        done: oneshot::Sender<Result<GenerationResultRelay, ProviderError>>,
    },
    ImageGenerate {
        context: CallContext,
        cancel: CancellationToken,
        arguments: ImageRequest,
        done: oneshot::Sender<Result<BinaryRelay, ProviderError>>,
    },
    CommandExecute {
        context: CallContext,
        interaction: GatewayInteraction,
        received_at: tokio::time::Instant,
        arguments: Invocation,
        done: oneshot::Sender<Result<(), CallError>>,
    },
    CommandAutocomplete {
        context: CallContext,
        interaction: GatewayInteraction,
        received_at: tokio::time::Instant,
        arguments: AutocompleteInvocation,
        done: oneshot::Sender<Result<Vec<CommandChoice>, CallError>>,
    },
    FormatDraft {
        context: CallContext,
        draft: DraftRelay,
        cancel: CancellationToken,
        done: oneshot::Sender<Result<DraftRelay, CallError>>,
    },
}

impl Job {
    fn context(&self) -> &CallContext {
        match self {
            Self::Custom { context, .. }
            | Self::ListModels { context, .. }
            | Self::ListTools { context, .. }
            | Self::InvokeTool { context, .. }
            | Self::ChatCreate { context, .. }
            | Self::ChatFork { context, .. }
            | Self::ChatRunTurn { context, .. }
            | Self::ChatCancelTurn { context, .. }
            | Self::ChatClose { context, .. }
            | Self::Generate { context, .. }
            | Self::ImageGenerate { context, .. }
            | Self::CommandExecute { context, .. }
            | Self::CommandAutocomplete { context, .. }
            | Self::FormatDraft { context, .. } => context,
        }
    }
}

#[derive(Default)]
struct Tasks {
    next: Option<CallContext>,
    current: Option<TaskGroupId>,
    active: BTreeMap<TaskGroupId, CallContext>,
    lifecycle_ready: Option<oneshot::Sender<()>>,
}

struct TaskContexts(Arc<Mutex<Tasks>>);

impl TaskGroupHook for TaskContexts {
    fn handle_start(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        let mut tasks = self.0.lock().unwrap();
        if let Some(context) = tasks.next.take() {
            tasks.active.insert(id, context);
        }
        Ok(())
    }

    fn handle_enter(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.0.lock().unwrap().current = Some(id);
        Ok(())
    }

    fn handle_exit(&mut self, _: TaskGroupId) -> wasmtime::Result<()> {
        self.0.lock().unwrap().current = None;
        Ok(())
    }

    fn handle_finish(&mut self, id: TaskGroupId) -> wasmtime::Result<()> {
        self.0.lock().unwrap().active.remove(&id);
        Ok(())
    }
}

pub(super) struct State {
    pub(super) wasi: WasiCtx,
    pub(super) http: super::http_api::HttpState,
    pub(super) discord: Option<Arc<dyn super::DiscordBackend>>,
    pub(super) interactions: super::discord_api::InteractionStore,
    pub(super) table: ResourceTable,
    pub(super) package: Arc<super::Package>,
    registry: Weak<Mutex<Registry>>,
    tasks: Arc<Mutex<Tasks>>,
    limits: StoreLimits,
}

impl WasiView for State {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl State {
    pub(super) fn signal_lifecycle_ready(&self) {
        if let Ok(mut tasks) = self.tasks.lock()
            && let Some(ready) = tasks.lifecycle_ready.take()
        {
            let _ = ready.send(());
        }
    }

    pub(super) fn wasi_access(&self, scope: &str) -> wasmtime::Result<super::Access> {
        let (registry, caller) = self
            .caller()
            .map_err(|error| wasmtime::format_err!("WASI operation denied: {error:?}"))?;
        let registry = registry
            .lock()
            .map_err(|_| wasmtime::format_err!("registry lock poisoned"))?;
        registry
            .authorize_core(&caller, caller.instance().guild, scope)
            .map_err(|error| wasmtime::format_err!("WASI operation denied for {scope}: {error:?}"))
    }

    pub(super) fn http_access(&self, destination: &url::Url) -> Option<super::Access> {
        let (registry, caller) = self.caller().ok()?;
        registry
            .lock()
            .ok()?
            .authorize_http(&caller, destination)
            .ok()
    }

    pub(super) fn caller(&self) -> Result<(Arc<Mutex<Registry>>, CallContext), CallError> {
        let tasks = self.tasks.lock().unwrap();
        let context = tasks
            .current
            .and_then(|group| tasks.active.get(&group))
            .filter(|context| context.is_live())
            .ok_or(CallError::Cancelled)?;
        let registry = self.registry.upgrade().ok_or(CallError::Unavailable)?;
        Ok((registry, context.clone()))
    }
}

type Lifecycle = TypedFunc<(), (Result<(), CallError>,)>;
type CustomHandler = TypedFunc<(Caller, Request), (Result<Vec<u8>, DynamicError>,)>;
type ModelsHandler = TypedFunc<(Option<String>, u16), (Result<ModelPage, ProviderError>,)>;
type ToolListHandler = TypedFunc<(), (Result<Vec<ToolDefinition>, CallError>,)>;
type ToolInvokeHandler =
    TypedFunc<(Caller, ToolId, ToolValue, Option<ToolContext>), (Result<ToolValue, CallError>,)>;
type ChatCreateHandler = TypedFunc<(Caller, SessionOptions), (Result<Session, ChatError>,)>;
type ChatForkHandler =
    TypedFunc<(Caller, ForkSource, SessionOptions), (Result<Session, ChatError>,)>;
type ChatRunTurnHandler = TypedFunc<(Caller, String, TurnInput), (Result<Turn, ChatError>,)>;
type ChatCancelTurnHandler = TypedFunc<(Caller, String, String), (Result<bool, ChatError>,)>;
type ChatCloseHandler = TypedFunc<(Caller, String), (Result<(), ChatError>,)>;
type GenerationStream = (
    StreamReader<GenerationEvent>,
    FutureReader<Result<GenerationResult, ProviderError>>,
);
type GenerateHandler = TypedFunc<(Generation,), (Result<GenerationStream, ProviderError>,)>;
type ImageGenerateHandler = TypedFunc<(ImageRequest,), (Result<Binary, ProviderError>,)>;

pub(super) struct BinaryRelay {
    mime: String,
    length: Option<u64>,
    chunks: mpsc::Receiver<Vec<u8>>,
    done: oneshot::Receiver<Result<(), CallError>>,
    cancel: CancellationToken,
}

pub(super) struct RelayFile {
    name: String,
    data: BinaryRelay,
}

pub(super) struct DraftRelay {
    text: String,
    embeds: Vec<Embed>,
    attachments: Vec<RelayFile>,
    buttons: Vec<Vec<Button>>,
    mentions: Option<MentionPolicy>,
}

pub(super) enum RelayContent {
    Text(String),
    Image(BinaryRelay),
    Audio(BinaryRelay),
    Video(BinaryRelay),
    File(RelayFile),
}

pub(super) enum RelayInputItem {
    Instruction(String),
    User(Vec<RelayContent>),
    Assistant(Vec<RelayContent>),
    ToolCall(ToolCall),
    ToolResult {
        id: String,
        value: String,
        attachments: Vec<RelayFile>,
        failed: bool,
    },
}

pub(super) struct GenerationRelay {
    model: String,
    input: Vec<RelayInputItem>,
    max_output_tokens: Option<u32>,
    temperature: Option<f32>,
    format: OutputFormat,
    tools: Vec<ToolDefinition>,
    choice: ToolChoice,
}

pub(super) enum RelayOutputItem {
    Message(Vec<RelayContent>),
    ToolCall(ToolCall),
}

pub(super) struct GenerationResultRelay {
    model: String,
    output: Vec<RelayOutputItem>,
    reason: FinishReason,
    usage: Option<Usage>,
}

pub(super) struct ToolValueRelay {
    body: String,
    attachments: Vec<RelayFile>,
}

pub(super) struct TurnInputRelay {
    parts: Vec<RelayContent>,
    context: Option<ToolContext>,
}

struct TurnResultRelay {
    output: Vec<RelayContent>,
    reason: FinishReason,
    usage: Option<Usage>,
}

pub(super) struct TurnRelay {
    id: String,
    events: mpsc::Receiver<TurnEvent>,
    done: oneshot::Receiver<Result<TurnResultRelay, ChatError>>,
}
type CommandHandler = TypedFunc<(Invocation,), (Result<(), CallError>,)>;
type CommandAutocompleteHandler =
    TypedFunc<(AutocompleteInvocation,), (Result<Vec<CommandChoice>, CallError>,)>;
type FormatHandler = TypedFunc<(Draft,), (Result<Draft, CallError>,)>;

struct Exports {
    lifecycle: Option<Lifecycle>,
    custom: Option<CustomHandler>,
    list_models: Option<ModelsHandler>,
    generate: Option<GenerateHandler>,
    image_generate: Option<ImageGenerateHandler>,
    tool_list: Option<ToolListHandler>,
    tool_invoke: Option<ToolInvokeHandler>,
    chat_create: Option<ChatCreateHandler>,
    chat_fork: Option<ChatForkHandler>,
    chat_run_turn: Option<ChatRunTurnHandler>,
    chat_cancel_turn: Option<ChatCancelTurnHandler>,
    chat_close: Option<ChatCloseHandler>,
    command: Option<CommandHandler>,
    command_autocomplete: Option<CommandAutocompleteHandler>,
    format: Option<FormatHandler>,
}

pub struct RunningPlugin {
    context: CallContext,
}

impl RunningPlugin {
    pub async fn launch(registry: Arc<Mutex<Registry>>, context: CallContext) -> Result<Self> {
        let (package, discord) = {
            let mut registry = registry
                .lock()
                .map_err(|_| anyhow!("registry lock poisoned"))?;
            let package = registry.claim_store(&context)?;
            (package, registry.discord_backend())
        };
        // If the launching future is dropped before publication, the generation
        // is invalidated even though no background worker was started.
        let plugin = Self { context };
        let started_at = tokio::time::Instant::now();
        let (ready, ready_rx) = oneshot::channel();
        let started = tokio::select! {
            result = tokio::time::timeout(PLUGIN_STARTUP_TIMEOUT, instantiate(Arc::downgrade(&registry), &package, discord, ready)) => {
                result.context("plugin startup timed out").and_then(|result| result)
            }
            _ = plugin.context.stopped() => Err(anyhow!("plugin stopped during startup")),
        };
        let (store, exports) = match started {
            Ok(started) => started,
            Err(error) => {
                registry
                    .lock()
                    .map_err(|_| anyhow!("registry lock poisoned"))?
                    .stop_generation(&plugin.context)?;
                return Err(error);
            }
        };

        let (sender, receiver) = mpsc::channel(MAX_PENDING);
        let has_lifecycle = exports.lifecycle.is_some();
        // Lifecycle and worker may each report the same terminal runtime error.
        let (lifecycle_done, mut lifecycle_done_rx) = mpsc::channel(2);
        registry
            .lock()
            .map_err(|_| anyhow!("registry lock poisoned"))?
            .publish_worker(&plugin.context, sender)?;
        tokio::spawn(worker(
            store,
            exports,
            plugin.context.clone(),
            receiver,
            lifecycle_done,
        ));

        if has_lifecycle {
            let remaining = PLUGIN_STARTUP_TIMEOUT.saturating_sub(started_at.elapsed());
            tokio::time::timeout(remaining, async {
                tokio::select! {
                    biased;
                    result = lifecycle_done_rx.recv() => match result {
                        Some(Ok(())) if plugin.context.is_live() => Ok(()),
                        Some(Ok(())) => Err(anyhow!("plugin stopped during startup")),
                        Some(Err(error)) => Err(anyhow!("plugin startup rejected: {error}")),
                        None if !plugin.context.is_live() => {
                            Err(anyhow!("plugin stopped during startup"))
                        }
                        None => Err(anyhow!("plugin lifecycle ended during startup")),
                    },
                    _ = plugin.context.stopped() => Err(anyhow!("plugin stopped during startup")),
                    _ = ready_rx => Ok(()),
                }
            })
            .await
            .context("plugin startup timed out")??;
        }
        Ok(plugin)
    }

    pub fn context(&self) -> &CallContext {
        &self.context
    }
}

impl Drop for RunningPlugin {
    fn drop(&mut self) {
        self.context.cancel_generation();
    }
}

async fn instantiate(
    registry: Weak<Mutex<Registry>>,
    package: &Arc<super::Package>,
    discord: Option<Arc<dyn super::DiscordBackend>>,
    lifecycle_ready: oneshot::Sender<()>,
) -> Result<(Store<State>, Exports)> {
    let interaction_responses = {
        let registry_handle = registry
            .upgrade()
            .context("plugin registry was dropped before component instantiation")?;
        registry_handle
            .lock()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?
            .shared_interaction_responses()
    };
    let component = package.component();
    let engine = component.engine();
    let mut linker = Linker::<State>::new(engine);
    super::wasi::add_to_linker(&mut linker)?;
    if !package.socket_scopes().is_empty() {
        wasmtime_wasi::p3::sockets::add_to_linker(&mut linker)?;
    }
    super::discord_api::add_to_linker(&mut linker)?;

    linker
        .instance(CONFIG)?
        .func_wrap_concurrent("get", |accessor, (): ()| {
            Box::pin(async move {
                let result = platform(accessor, Registry::config);
                Ok((result,))
            })
        })?;
    linker
        .instance("nelfie:api/runtime-info@0.2.0")?
        .func_wrap_concurrent("get", |accessor, (): ()| {
            Box::pin(async move {
                let result = platform(&accessor, |registry, _| {
                    Ok::<_, super::AccessError>(
                        super::execution::wit::nelfie::api::platform_types::RuntimeInfo {
                            version: env!("CARGO_PKG_VERSION").to_owned(),
                            os: std::env::consts::OS.to_owned(),
                            arch: std::env::consts::ARCH.to_owned(),
                            uptime_seconds: registry.uptime_seconds(),
                        },
                    )
                });
                Ok((result,))
            })
        })?;
    linker
        .instance("nelfie:api/discord-gateway-metrics@0.2.0")?
        .func_wrap_concurrent("get", |accessor, (): ()| {
            Box::pin(async move {
                let result = platform(accessor, Registry::gateway_metrics).map(|metrics| {
                    super::execution::wit::nelfie::api::platform_types::GatewayMetrics {
                        ready: metrics.ready,
                        reconnecting: metrics.reconnecting,
                        heartbeat_rtt_max_ms: metrics.heartbeat_rtt_max_ms,
                        guild_count: metrics.guild_count,
                        voice_connected_guild_count: metrics.voice_connected_guild_count,
                    }
                });
                Ok((result,))
            })
        })?;
    let mut kv = linker.instance("nelfie:api/storage-kv@0.2.0")?;
    kv.func_wrap_concurrent("get", |accessor, (key,): (String,)| {
        Box::pin(async move {
            Ok((platform(accessor, |registry, context| {
                registry.kv_get(context, &key)
            }),))
        })
    })?;
    kv.func_wrap_concurrent("set", |accessor, (key, value): (String, Vec<u8>)| {
        Box::pin(async move {
            Ok((platform(accessor, |registry, context| {
                registry.kv_set(context, &key, &value)
            }),))
        })
    })?;
    kv.func_wrap_concurrent(
        "compare-exchange",
        |accessor, (key, expected, replacement): (String, Option<Vec<u8>>, Option<Vec<u8>>)| {
            Box::pin(async move {
                Ok((platform(accessor, |registry, context| {
                    registry.kv_compare_exchange(
                        context,
                        &key,
                        expected.as_deref(),
                        replacement.as_deref(),
                    )
                }),))
            })
        },
    )?;
    kv.func_wrap_concurrent("delete", |accessor, (key,): (String,)| {
        Box::pin(async move {
            Ok((platform(accessor, |registry, context| {
                registry.kv_delete(context, &key)
            }),))
        })
    })?;
    linker
        .instance("nelfie:api/guild-plugins@0.2.0")?
        .func_wrap_concurrent("list", |accessor, (after, limit): (Option<String>, u16)| {
            Box::pin(async move {
                Ok((platform(accessor, |registry, context| {
                    registry.plugin_list(context, after.as_deref(), limit)
                }),))
            })
        })?;
    linker.instance(DISPATCHER)?.func_wrap_concurrent(
        "invoke",
        |accessor, (call,): (Request,)| {
            Box::pin(async move {
                let caller = accessor.with(|mut access| access.data_mut().caller());
                let result = match caller {
                    Ok((registry, context)) => invoke(&registry, &context, call).await,
                    Err(error) => Err(DynamicError::Call(error)),
                };
                Ok((result,))
            })
        },
    )?;
    linker.instance(PROVIDER)?.func_wrap_concurrent(
        "list-models",
        |accessor, arguments: (Option<String>, u16)| {
            Box::pin(async move {
                let caller = accessor.with(|mut access| access.data_mut().caller());
                let result = match caller {
                    Ok((registry, context)) => list_models(&registry, &context, arguments).await,
                    Err(error) => Err(ProviderError::Call(error)),
                };
                Ok((result,))
            })
        },
    )?;
    linker.instance(PROVIDER_GENERATION)?.func_wrap_concurrent(
        "generate",
        |accessor, (arguments,): (Generation,)| {
            Box::pin(async move { Ok((provider_generate(accessor, arguments).await,)) })
        },
    )?;
    linker
        .instance(PROVIDER_IMAGE_GENERATION)?
        .func_wrap_concurrent("generate", |accessor, (arguments,): (ImageRequest,)| {
            Box::pin(async move { Ok((provider_image_generate(accessor, arguments).await,)) })
        })?;
    let mut lm_tool = linker.instance("nelfie:api/lm-tool@0.2.0")?;
    lm_tool.func_wrap_concurrent("list", |accessor, (): ()| {
        Box::pin(async move {
            let result = match accessor.with(|mut access| access.data_mut().caller()) {
                Ok((registry, context)) => tool_list(&registry, &context).await,
                Err(error) => Err(error),
            };
            Ok((result,))
        })
    })?;
    lm_tool.func_wrap_concurrent(
        "invoke",
        |accessor, (id, arguments, tool_context): (ToolId, ToolValue, Option<ToolContext>)| {
            Box::pin(async move {
                let result = match accessor.with(|mut access| access.data_mut().caller()) {
                    Ok((registry, context)) => {
                        tool_invoke(accessor, &registry, &context, id, arguments, tool_context)
                            .await
                    }
                    Err(error) => Err(error),
                };
                Ok((result,))
            })
        },
    )?;
    let mut lm_chat = linker.instance(LM_CHAT_SESSION)?;
    lm_chat.func_wrap_concurrent("create", |accessor, (options,): (SessionOptions,)| {
        Box::pin(async move {
            let result = match accessor.with(|mut access| access.data_mut().caller()) {
                Ok((registry, context)) => {
                    chat_create(accessor, &registry, &context, options).await
                }
                Err(error) => Err(ChatError::Call(error)),
            };
            Ok((result,))
        })
    })?;
    lm_chat.func_wrap_concurrent(
        "fork",
        |accessor, (source, options): (ForkSource, SessionOptions)| {
            Box::pin(async move {
                let result = match accessor.with(|mut access| access.data_mut().caller()) {
                    Ok((registry, context)) => {
                        chat_fork(accessor, &registry, &context, source, options).await
                    }
                    Err(error) => Err(ChatError::Call(error)),
                };
                Ok((result,))
            })
        },
    )?;
    lm_chat.func_wrap_concurrent(
        "run-turn",
        |accessor, (session, input): (String, TurnInput)| {
            Box::pin(async move {
                let result = match accessor.with(|mut access| access.data_mut().caller()) {
                    Ok((registry, context)) => {
                        chat_run_turn(accessor, &registry, &context, session, input).await
                    }
                    Err(error) => Err(ChatError::Call(error)),
                };
                Ok((result,))
            })
        },
    )?;
    lm_chat.func_wrap_concurrent(
        "cancel-turn",
        |accessor, (session, turn): (String, String)| {
            Box::pin(async move {
                let result = match accessor.with(|mut access| access.data_mut().caller()) {
                    Ok((registry, context)) => {
                        chat_cancel_turn(&registry, &context, session, turn).await
                    }
                    Err(error) => Err(ChatError::Call(error)),
                };
                Ok((result,))
            })
        },
    )?;
    lm_chat.func_wrap_concurrent("close", |accessor, (session,): (String,)| {
        Box::pin(async move {
            let result = match accessor.with(|mut access| access.data_mut().caller()) {
                Ok((registry, context)) => chat_close(&registry, &context, session).await,
                Err(error) => Err(ChatError::Call(error)),
            };
            Ok((result,))
        })
    })?;
    linker.instance(DISCORD_FORMAT)?.func_wrap_concurrent(
        "message",
        |accessor, (draft,): (Draft,)| {
            Box::pin(async move { Ok((format_message(accessor, draft).await,)) })
        },
    )?;

    let limits = StoreLimitsBuilder::new()
        .memory_size(MAX_MEMORY_BYTES)
        .instances(64)
        .memories(1)
        .tables(32)
        .table_elements(16_384)
        .build();
    let tasks = Arc::new(Mutex::new(Tasks {
        lifecycle_ready: Some(lifecycle_ready),
        ..Tasks::default()
    }));
    let mut table = ResourceTable::new();
    table.set_max_capacity(1024);
    let mut store = Store::new(
        engine,
        State {
            wasi: wasi_context(package),
            http: Default::default(),
            discord,
            interactions: super::discord_api::InteractionStore::new(interaction_responses),
            table,
            package: Arc::clone(package),
            registry,
            tasks: tasks.clone(),
            limits,
        },
    );
    store.task_group_hook(TaskContexts(tasks));
    store.limiter(|state| &mut state.limits);
    store.epoch_deadline_async_yield_and_update(1);
    let instance = linker.instantiate_async(&mut store, component).await?;
    let exports = Exports {
        lifecycle: optional_export(component, &instance, &mut store, LIFECYCLE, "run")?,
        custom: optional_export(component, &instance, &mut store, DYNAMIC_HANDLER, "handle")?,
        list_models: optional_export(component, &instance, &mut store, PROVIDER, "list-models")?,
        generate: optional_export(
            component,
            &instance,
            &mut store,
            PROVIDER_GENERATION,
            "generate",
        )?,
        image_generate: optional_export(
            component,
            &instance,
            &mut store,
            PROVIDER_IMAGE_GENERATION,
            "generate",
        )?,
        tool_list: optional_export(component, &instance, &mut store, LM_TOOL_SERVICE, "list")?,
        tool_invoke: optional_export(component, &instance, &mut store, LM_TOOL_SERVICE, "invoke")?,
        chat_create: optional_export(
            component,
            &instance,
            &mut store,
            LM_CHAT_SESSION_SERVICE,
            "create",
        )?,
        chat_fork: optional_export(
            component,
            &instance,
            &mut store,
            LM_CHAT_SESSION_SERVICE,
            "fork",
        )?,
        chat_run_turn: optional_export(
            component,
            &instance,
            &mut store,
            LM_CHAT_SESSION_SERVICE,
            "run-turn",
        )?,
        chat_cancel_turn: optional_export(
            component,
            &instance,
            &mut store,
            LM_CHAT_SESSION_SERVICE,
            "cancel-turn",
        )?,
        chat_close: optional_export(
            component,
            &instance,
            &mut store,
            LM_CHAT_SESSION_SERVICE,
            "close",
        )?,
        command: optional_export(component, &instance, &mut store, COMMAND_SERVICE, "execute")?,
        command_autocomplete: optional_export(
            component,
            &instance,
            &mut store,
            COMMAND_AUTOCOMPLETE_SERVICE,
            "autocomplete",
        )?,
        format: optional_export(component, &instance, &mut store, DISCORD_FORMAT, "message")?,
    };
    Ok((store, exports))
}

fn wasi_context(package: &super::Package) -> WasiCtx {
    let mut builder = WasiCtx::builder();
    if !package.socket_scopes().is_empty() {
        // Starting a socket-using Component requires Bot Admin grants for
        // every operation in each imported WASI Sockets interface.
        builder.socket_addr_check(|_, _| Box::pin(async { true }));
    }
    builder.build()
}

fn optional_export<Params, Return>(
    component: &Component,
    instance: &Instance,
    store: &mut Store<State>,
    interface: &str,
    function: &str,
) -> Result<Option<TypedFunc<Params, Return>>>
where
    Params: ComponentNamedList + Lower,
    Return: ComponentNamedList + Lift,
{
    let Some(interface) = component.get_export_index(None, interface) else {
        return Ok(None);
    };
    let index = component
        .get_export_index(Some(&interface), function)
        .context("missing component export")?;
    Ok(Some(instance.get_typed_func(store, index)?))
}

async fn call<Params, Return>(
    accessor: &Accessor<State>,
    func: TypedFunc<Params, Return>,
    context: CallContext,
    args: Params,
) -> wasmtime::Result<Return>
where
    Params: ComponentNamedList + Lower + Send + 'static,
    Return: ComponentNamedList + Lift + Send + 'static,
{
    let staged = accessor.with(|mut access| {
        let tasks = access.data_mut().tasks.clone();
        tasks.lock().unwrap().next = Some(context);
        let staged = func.start_call_concurrent(access.as_context_mut(), args);
        tasks.lock().unwrap().next = None;
        staged
    })?;
    func.finish_call_concurrent(accessor, staged).await
}

async fn worker(
    mut store: Store<State>,
    exports: Exports,
    context: CallContext,
    mut incoming: mpsc::Receiver<Job>,
    lifecycle_done: mpsc::Sender<Result<(), String>>,
) {
    let result = store
        .run_concurrent(async |accessor| -> wasmtime::Result<()> {
            let mut pending: FuturesUnordered<BoxFuture<'_, wasmtime::Result<()>>> =
                FuturesUnordered::new();
            if let Some(lifecycle) = exports.lifecycle {
                pending.push(Box::pin(run_lifecycle(
                    accessor,
                    lifecycle,
                    context.clone(),
                    lifecycle_done.clone(),
                )));
            }
            loop {
                tokio::select! {
                    biased;
                    _ = context.stopped() => return Ok(()),
                    Some(result) = pending.next(), if !pending.is_empty() => { result?; },
                    next = incoming.recv(), if pending.len() < MAX_PENDING => {
                        let Some(job) = next else { return Ok(()); };
                        pending.push(Box::pin(run_job(accessor, &exports, job)));
                    }
                }
            }
        })
        .await;
    let execution_error = match &result {
        Err(error) | Ok(Err(error)) => Some(format!("{error:#}")),
        Ok(Ok(())) => None,
    };
    if let Some(error) = execution_error {
        let _ = lifecycle_done.send(Err(error)).await;
    }
    if !matches!(result, Ok(Ok(()))) {
        tracing::error!(?result, plugin = %context.instance().plugin.id(), "plugin runtime worker stopped after an execution error");
    }
    if (!matches!(result, Ok(Ok(()))) || context.is_live())
        && let Some(registry) = store.data().registry.upgrade()
        && let Ok(mut registry) = registry.lock()
    {
        let _ = registry.stop_generation(&context);
    }
    context.cancel_generation();
}

async fn run_lifecycle(
    accessor: &Accessor<State>,
    func: Lifecycle,
    context: CallContext,
    done: mpsc::Sender<Result<(), String>>,
) -> wasmtime::Result<()> {
    let result = match call(accessor, func, context, ()).await {
        Ok((Ok(()),)) => Ok(()),
        Ok((Err(error),)) => Err(wasmtime::format_err!(
            "plugin lifecycle rejected: {error:?}"
        )),
        Err(error) => Err(error),
    };
    let report = result.as_ref().map(|_| ()).map_err(ToString::to_string);
    let _ = done.send(report).await;
    result
}

async fn run_job(accessor: &Accessor<State>, exports: &Exports, job: Job) -> wasmtime::Result<()> {
    let context = job.context().clone();
    tokio::select! {
        biased;
        _ = context.stopped() => Ok(()),
        result = run_job_inner(accessor, exports, job) => result,
    }
}

async fn run_job_inner(
    accessor: &Accessor<State>,
    exports: &Exports,
    job: Job,
) -> wasmtime::Result<()> {
    match job {
        Job::Custom {
            context,
            arguments,
            done,
        } => {
            let result = match exports.custom {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, arguments).await?.0
                }
                _ => Err(DynamicError::Call(CallError::Cancelled)),
            };
            let _ = done.send(result);
        }
        Job::ListModels {
            context,
            arguments,
            done,
        } => {
            let result = match exports.list_models {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, arguments).await?.0
                }
                _ => Err(ProviderError::Call(CallError::Cancelled)),
            };
            let _ = done.send(result);
        }
        Job::ListTools { context, done } => {
            let result = match exports.tool_list {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, ()).await?.0
                }
                Some(_) => Err(CallError::Cancelled),
                None => Err(CallError::Unsupported),
            };
            let _ = done.send(result);
        }
        Job::InvokeTool {
            context,
            requester,
            id,
            arguments,
            tool_context,
            input_cancel,
            call_cancel,
            output_cancel,
            mut done,
        } => {
            let result = match exports.tool_invoke {
                Some(func) if context.is_live() && !done.is_closed() => {
                    match accessor
                        .with(|mut store| restore_tool_value(store.as_context_mut(), arguments))
                    {
                        Ok(arguments) => {
                            let mut input_context = context.clone();
                            input_context.cancel_with(input_cancel.clone());
                            input_context.cancel_with(call_cancel.clone());
                            tokio::select! {
                                biased;
                                _ = done.closed() => {
                                    call_cancel.cancel();
                                    output_cancel.cancel();
                                    Err(CallError::Cancelled)
                                }
                                result = call(accessor, func, input_context, (requester, id, arguments, tool_context)) => {
                                    match result {
                                        Ok(result) => result.0,
                                        Err(_) => Err(CallError::Internal),
                                    }
                                }
                            }
                        }
                        Err(_) => Err(CallError::LimitExceeded),
                    }
                }
                Some(_) => Err(CallError::Cancelled),
                None => Err(CallError::Unsupported),
            };
            call_cancel.cancel();
            input_cancel.cancel();
            let result = match result {
                Ok(value) => accessor.with(|mut store| {
                    let mut store = store.as_context_mut();
                    relay_tool_value_from_store(&mut store, &context, &output_cancel, value)
                }),
                Err(error) => Err(error),
            };
            if done.send(result).is_err() {
                output_cancel.cancel();
            }
        }
        Job::ChatCreate {
            context,
            requester,
            options,
            done,
        } => {
            let result = match exports.chat_create {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, (requester, options)).await?.0
                }
                Some(_) => Err(ChatError::Call(CallError::Cancelled)),
                None => Err(ChatError::Call(CallError::Unsupported)),
            };
            let _ = done.send(result);
        }
        Job::ChatFork {
            context,
            requester,
            source,
            options,
            done,
        } => {
            let result = match exports.chat_fork {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, (requester, source, options))
                        .await?
                        .0
                }
                Some(_) => Err(ChatError::Call(CallError::Cancelled)),
                None => Err(ChatError::Call(CallError::Unsupported)),
            };
            let _ = done.send(result);
        }
        Job::ChatCancelTurn {
            context,
            requester,
            session,
            turn,
            done,
        } => {
            let result = match exports.chat_cancel_turn {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, (requester, session, turn))
                        .await?
                        .0
                }
                Some(_) => Err(ChatError::Call(CallError::Cancelled)),
                None => Err(ChatError::Call(CallError::Unsupported)),
            };
            let _ = done.send(result);
        }
        Job::ChatClose {
            context,
            requester,
            session,
            done,
        } => {
            let result = match exports.chat_close {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context, (requester, session)).await?.0
                }
                Some(_) => Err(ChatError::Call(CallError::Cancelled)),
                None => Err(ChatError::Call(CallError::Unsupported)),
            };
            let _ = done.send(result);
        }
        Job::ChatRunTurn {
            context,
            requester,
            session,
            input,
            cancel,
            done,
        } => {
            let (events, event_receiver) = mpsc::channel(MAX_PENDING);
            let (completed, completed_receiver) = oneshot::channel();
            let result = match exports.chat_run_turn {
                Some(func) if context.is_live() && !done.is_closed() => match accessor
                    .with(|mut store| restore_chat_turn_input(store.as_context_mut(), input))
                {
                    Ok(input) => {
                        call(accessor, func, context.clone(), (requester, session, input))
                            .await?
                            .0
                    }
                    Err(_) => Err(ChatError::Call(CallError::LimitExceeded)),
                },
                Some(_) => Err(ChatError::Call(CallError::Cancelled)),
                None => Err(ChatError::Call(CallError::Unsupported)),
            };
            match result {
                Ok(mut turn) if valid_chat_identifier(&turn.id) && context.is_live() => {
                    let id = std::mem::take(&mut turn.id);
                    accessor.with(|mut store| {
                        turn.events.pipe(
                            store.as_context_mut(),
                            ChatTurnEventForwarder {
                                context: context.clone(),
                                cancel: cancel.clone(),
                                cancelled: cancellation_future(cancel.clone()),
                                sender: events,
                                pending: None,
                                reserve: None,
                            },
                        )?;
                        turn.done.pipe(
                            store.as_context_mut(),
                            ChatTurnResultForwarder {
                                context: context.clone(),
                                cancel: cancel.clone(),
                                cancelled: cancellation_future(cancel.clone()),
                                sender: Some(completed),
                            },
                        )?;
                        Ok::<_, wasmtime::Error>(())
                    })?;
                    if done
                        .send(Ok(TurnRelay {
                            id,
                            events: event_receiver,
                            done: completed_receiver,
                        }))
                        .is_err()
                    {
                        cancel.cancel();
                    }
                }
                Ok(mut turn) => {
                    accessor.with(|mut store| {
                        turn.events.close(store.as_context_mut())?;
                        turn.done.close(store.as_context_mut())?;
                        Ok::<_, wasmtime::Error>(())
                    })?;
                    cancel.cancel();
                    let _ = done.send(Err(ChatError::Call(if context.is_live() {
                        CallError::InvalidResult
                    } else {
                        CallError::Cancelled
                    })));
                }
                Err(error) => {
                    cancel.cancel();
                    let _ = done.send(Err(error));
                }
            }
        }
        Job::Generate {
            context,
            cancel,
            arguments,
            events,
            done,
        } => {
            let result = match exports.generate {
                Some(func) if context.is_live() && !done.is_closed() => match accessor
                    .with(|mut store| restore_generation_request(store.as_context_mut(), arguments))
                {
                    Ok(arguments) => call(accessor, func, context.clone(), (arguments,)).await?.0,
                    Err(_) => Err(ProviderError::Call(CallError::LimitExceeded)),
                },
                Some(_) => Err(ProviderError::Call(CallError::Cancelled)),
                None => Err(ProviderError::Call(CallError::Unsupported)),
            };
            match result {
                Ok((stream, completed)) => {
                    accessor.with(|mut store| {
                        stream.pipe(
                            store.as_context_mut(),
                            GenerationEventForwarder {
                                context: context.clone(),
                                cancel: cancel.clone(),
                                cancelled: cancellation_future(cancel.clone()),
                                sender: events,
                                pending: None,
                                reserve: None,
                            },
                        )?;
                        completed.pipe(
                            store.as_context_mut(),
                            GenerationResultForwarder {
                                context,
                                cancelled: cancellation_future(cancel.clone()),
                                cancel,
                                sender: Some(done),
                            },
                        )?;
                        Ok::<_, wasmtime::Error>(())
                    })?;
                }
                Err(error) => {
                    drop(events);
                    let _ = done.send(Err(error));
                }
            }
        }
        Job::ImageGenerate {
            context,
            cancel,
            arguments,
            done,
        } => {
            let result = match exports.image_generate {
                Some(func) if context.is_live() && !done.is_closed() => {
                    call(accessor, func, context.clone(), (arguments,)).await?.0
                }
                Some(_) => Err(ProviderError::Call(CallError::Cancelled)),
                None => Err(ProviderError::Call(CallError::Unsupported)),
            };
            let result = match result {
                Ok(binary) => accessor.with(|mut access| {
                    let mut store = access.as_context_mut();
                    relay_binary_from_store(&mut store, &context, &cancel, binary)
                }),
                Err(error) => Err(error),
            };
            let _ = done.send(result);
        }
        Job::CommandExecute {
            context,
            interaction,
            received_at,
            arguments,
            done,
        } => {
            let result = match exports.command {
                Some(func) if context.is_live() && !done.is_closed() => {
                    let inserted = accessor.with(|mut store| {
                        store.data_mut().interactions.insert(
                            interaction,
                            context.activation(),
                            received_at,
                        )
                    });
                    match inserted {
                        Ok(_) => {
                            let claimed = accessor.with(|mut store| {
                                store
                                    .data_mut()
                                    .interactions
                                    .claim_command_execution(&arguments.id)
                            });
                            match claimed {
                                Ok(()) => call(accessor, func, context, (arguments,)).await?.0,
                                Err(error) => Err(error),
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
                _ => Err(CallError::Cancelled),
            };
            let _ = done.send(result);
        }
        Job::CommandAutocomplete {
            context,
            interaction,
            received_at,
            arguments,
            done,
        } => {
            let result = match exports.command_autocomplete {
                Some(func) if context.is_live() && !done.is_closed() => {
                    let inserted = accessor.with(|mut store| {
                        store.data_mut().interactions.insert(
                            interaction,
                            context.activation(),
                            received_at,
                        )
                    });
                    match inserted {
                        Ok(_) => {
                            let claimed = accessor.with(|mut store| {
                                store
                                    .data_mut()
                                    .interactions
                                    .claim_command_execution(&arguments.id)
                            });
                            match claimed {
                                Ok(()) => call(accessor, func, context, (arguments,)).await?.0,
                                Err(error) => Err(error),
                            }
                        }
                        Err(error) => Err(error),
                    }
                }
                _ => Err(CallError::Cancelled),
            };
            let _ = done.send(result);
        }
        Job::FormatDraft {
            context,
            draft,
            cancel,
            done,
        } => {
            let result = match exports.format {
                Some(func) if context.is_live() && !cancel.is_cancelled() && !done.is_closed() => {
                    let draft = accessor
                        .with(|mut store| restore_draft(&mut store.as_context_mut(), draft))
                        .map_err(|_| CallError::LimitExceeded);
                    match draft {
                        Ok(draft) => match call(accessor, func, context.clone(), (draft,)).await?.0
                        {
                            Ok(draft) => accessor
                                .with(|mut store| {
                                    let mut store = store.as_context_mut();
                                    relay_draft_from_store(&mut store, &context, &cancel, draft)
                                })
                                .map_err(|_| CallError::Internal),
                            Err(error) => Err(error),
                        },
                        Err(error) => Err(error),
                    }
                }
                _ => Err(CallError::Cancelled),
            };
            let _ = done.send(result);
        }
    }
    Ok(())
}

async fn invoke(
    registry: &Mutex<Registry>,
    context: &CallContext,
    call: Request,
) -> Result<Vec<u8>, DynamicError> {
    let version = Version::parse(&call.version).map_err(|_| DynamicError::SchemaVersion)?;
    let (route, sender) = {
        let registry = registry
            .lock()
            .map_err(|_| DynamicError::Call(CallError::Internal))?;
        let route = registry
            .route_custom(context, &call.scope, &version, &call.payload)
            .map_err(dynamic_error)?;
        let sender = registry
            .worker(route.route().provider())
            .map_err(dynamic_error)?;
        (route, sender)
    };
    let id = context.instance();
    let requester = Caller {
        guild: id.guild,
        activation: context.activation(),
        plugin: plugin_id(&id.plugin),
    };
    let result = forward(route.route(), sender, |context, done| Job::Custom {
        context,
        arguments: (requester, call),
        done,
    })
    .await
    .map_err(DynamicError::Call)??;
    route.check_response(&result).map_err(dynamic_error)?;
    Ok(result)
}

async fn list_models(
    registry: &Mutex<Registry>,
    context: &CallContext,
    arguments: (Option<String>, u16),
) -> Result<ModelPage, ProviderError> {
    let (route, sender) = {
        let registry = registry
            .lock()
            .map_err(|_| ProviderError::Call(CallError::Internal))?;
        let route = registry
            .route_typed(context, LIST_MODELS)
            .map_err(|error| ProviderError::Call(call_error(error)))?;
        let sender = registry
            .worker(route.provider())
            .map_err(|error| ProviderError::Call(call_error(error)))?;
        (route, sender)
    };
    forward(&route, sender, |context, done| Job::ListModels {
        context,
        arguments,
        done,
    })
    .await
    .map_err(ProviderError::Call)?
}

async fn chat_create(
    _accessor: &Accessor<State>,
    registry: &Mutex<Registry>,
    caller: &CallContext,
    options: SessionOptions,
) -> Result<Session, ChatError> {
    let (route, sender) = {
        let registry = registry.lock().map_err(|_| CallError::Internal)?;
        let route = registry
            .route_typed(caller, "extension.lm.chat.session.create")
            .map_err(call_error)?;
        let sender = registry.worker(route.provider()).map_err(call_error)?;
        (route, sender)
    };
    let requester = Caller {
        guild: caller.instance().guild,
        activation: caller.activation(),
        plugin: plugin_id(&caller.instance().plugin),
    };
    let provider_session = forward(&route, sender.clone(), |context, done| Job::ChatCreate {
        context,
        requester: requester.clone(),
        options,
        done,
    })
    .await
    .map_err(ChatError::Call)??;
    let registered = registry
        .lock()
        .map_err(|_| CallError::Internal)?
        .create_chat_session(
            caller,
            &route,
            provider_session.id.clone(),
            provider_session.idle_ttl_ms,
        );
    let id = match registered {
        Ok(id) => id,
        Err(error) => {
            close_provider_chat_session(&route, sender, requester, provider_session.id).await;
            return Err(ChatError::Call(call_error(error)));
        }
    };
    Ok(Session {
        id,
        idle_ttl_ms: provider_session.idle_ttl_ms,
    })
}

async fn chat_fork(
    _accessor: &Accessor<State>,
    registry: &Mutex<Registry>,
    caller: &CallContext,
    source: ForkSource,
    options: SessionOptions,
) -> Result<Session, ChatError> {
    let (route, sender, source, channel_access) = {
        let mut registry = registry.lock().map_err(|_| CallError::Internal)?;
        match source {
            ForkSource::Session(id) => {
                let (route, provider_session) = registry
                    .chat_session_route(caller, "extension.lm.chat.session.fork", &id)
                    .map_err(call_error)?;
                let sender = registry.worker(route.provider()).map_err(call_error)?;
                (route, sender, ForkSource::Session(provider_session), None)
            }
            ForkSource::Channel(channel) => {
                if channel == 0 {
                    return Err(ChatError::Call(CallError::InvalidArgument));
                }
                let route = registry
                    .route_typed(caller, "extension.lm.chat.session.fork")
                    .map_err(call_error)?;
                let sender = registry.worker(route.provider()).map_err(call_error)?;
                let access = registry.chat_channel_access(caller).map_err(call_error)?;
                (
                    route,
                    sender,
                    ForkSource::Channel(channel),
                    Some((channel, access)),
                )
            }
        }
    };
    if let Some((channel, (backend, role, access))) = channel_access {
        super::discord_api::ensure_guild_channel(
            &backend,
            &access,
            caller.instance().guild,
            role,
            channel,
            twilight_model::guild::Permissions::VIEW_CHANNEL
                | twilight_model::guild::Permissions::READ_MESSAGE_HISTORY,
        )
        .await
        .map_err(chat_discord_error)?;
    }
    let requester = Caller {
        guild: caller.instance().guild,
        activation: caller.activation(),
        plugin: plugin_id(&caller.instance().plugin),
    };
    let provider_session = forward(&route, sender.clone(), |context, done| Job::ChatFork {
        context,
        requester: requester.clone(),
        source,
        options,
        done,
    })
    .await
    .map_err(ChatError::Call)??;
    let registered = registry
        .lock()
        .map_err(|_| CallError::Internal)?
        .create_chat_session(
            caller,
            &route,
            provider_session.id.clone(),
            provider_session.idle_ttl_ms,
        );
    let id = match registered {
        Ok(id) => id,
        Err(error) => {
            close_provider_chat_session(&route, sender, requester, provider_session.id).await;
            return Err(ChatError::Call(call_error(error)));
        }
    };
    Ok(Session {
        id,
        idle_ttl_ms: provider_session.idle_ttl_ms,
    })
}

async fn chat_run_turn(
    accessor: &Accessor<State>,
    registry: &Mutex<Registry>,
    caller: &CallContext,
    session: String,
    input: TurnInput,
) -> Result<Turn, ChatError> {
    if !valid_chat_identifier(&session) {
        return Err(ChatError::Call(CallError::InvalidArgument));
    }
    let (route, sender, provider_session) = {
        let mut registry = registry.lock().map_err(|_| CallError::Internal)?;
        let (route, provider_session) = registry
            .chat_session_route(caller, "extension.lm.chat.session.run-turn", &session)
            .map_err(call_error)?;
        let sender = registry.worker(route.provider()).map_err(call_error)?;
        (route, sender, provider_session)
    };

    let cancel = CancellationToken::new();
    let mut cancel_on_drop = CancelBridgeOnDrop {
        cancel: cancel.clone(),
        finished: false,
    };
    let input = relay_chat_turn_input(accessor, caller, &cancel, input)?;
    let mut provider_context = route.provider().clone();
    provider_context.cancel_with(cancel.clone());
    let (done, done_receiver) = oneshot::channel();
    sender
        .try_send(Job::ChatRunTurn {
            context: provider_context,
            requester: Caller {
                guild: caller.instance().guild,
                activation: caller.activation(),
                plugin: plugin_id(&caller.instance().plugin),
            },
            session: provider_session,
            input,
            cancel: cancel.clone(),
            done,
        })
        .map_err(|error| {
            cancel.cancel();
            ChatError::Call(match error {
                mpsc::error::TrySendError::Full(_) => CallError::Busy,
                mpsc::error::TrySendError::Closed(_) => CallError::Unavailable,
            })
        })?;
    let relay = tokio::select! {
        biased;
        _ = route.cancelled() => {
            cancel.cancel();
            return Err(ChatError::Call(CallError::Cancelled));
        }
        result = tokio::time::timeout(CALL_TIMEOUT, done_receiver) => {
            result.map_err(|_| ChatError::Call(CallError::Timeout))?
                .map_err(|_| ChatError::Call(CallError::Unavailable))??
        }
    };
    if !route.is_live() || !valid_chat_identifier(&relay.id) {
        cancel.cancel();
        return Err(ChatError::Call(if route.is_live() {
            CallError::InvalidResult
        } else {
            CallError::Cancelled
        }));
    }
    let route = Arc::new(route);
    let id = relay.id;
    let result = accessor.with(|mut store| {
        let events = StreamReader::new(
            store.as_context_mut(),
            ChatTurnBridge {
                receiver: relay.events,
                route: Arc::clone(&route),
                route_cancelled: route_cancellation(Arc::clone(&route)),
                cancel: cancel.clone(),
                terminal: false,
            },
        )?;
        let done = FutureReader::new(
            store.as_context_mut(),
            ChatTurnResultBridge {
                receiver: relay.done,
                route_cancelled: route_cancellation(Arc::clone(&route)),
                route,
                cancel: cancel.clone(),
                terminal: false,
            },
        )?;
        Ok::<_, wasmtime::Error>((events, done))
    });
    let (events, done) = result.map_err(|_| {
        cancel.cancel();
        ChatError::Call(CallError::Internal)
    })?;
    cancel_on_drop.finished = true;
    Ok(Turn { id, events, done })
}

fn valid_chat_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

async fn close_provider_chat_session(
    route: &Route,
    sender: mpsc::Sender<Job>,
    requester: Caller,
    session: String,
) {
    let _ = forward(route, sender, |context, done| Job::ChatClose {
        context,
        requester,
        session,
        done,
    })
    .await;
}

async fn chat_cancel_turn(
    registry: &Mutex<Registry>,
    caller: &CallContext,
    session: String,
    turn: String,
) -> Result<bool, ChatError> {
    if !valid_chat_identifier(&turn) {
        return Err(ChatError::Call(CallError::InvalidArgument));
    }
    let (route, sender, provider_session) = {
        let mut registry = registry.lock().map_err(|_| CallError::Internal)?;
        let (route, provider_session) = registry
            .chat_session_route(caller, "extension.lm.chat.session.cancel-turn", &session)
            .map_err(call_error)?;
        let sender = registry.worker(route.provider()).map_err(call_error)?;
        (route, sender, provider_session)
    };
    let requester = Caller {
        guild: caller.instance().guild,
        activation: caller.activation(),
        plugin: plugin_id(&caller.instance().plugin),
    };
    forward(&route, sender, |context, done| Job::ChatCancelTurn {
        context,
        requester,
        session: provider_session,
        turn,
        done,
    })
    .await
    .map_err(ChatError::Call)?
}

async fn chat_close(
    registry: &Mutex<Registry>,
    caller: &CallContext,
    session: String,
) -> Result<(), ChatError> {
    let (route, sender, provider_session) = {
        let mut registry = registry.lock().map_err(|_| CallError::Internal)?;
        let (route, provider_session) = registry
            .chat_session_route(caller, "extension.lm.chat.session.close", &session)
            .map_err(call_error)?;
        let sender = registry.worker(route.provider()).map_err(call_error)?;
        (route, sender, provider_session)
    };
    let requester = Caller {
        guild: caller.instance().guild,
        activation: caller.activation(),
        plugin: plugin_id(&caller.instance().plugin),
    };
    forward(&route, sender, |context, done| Job::ChatClose {
        context,
        requester,
        session: provider_session,
        done,
    })
    .await
    .map_err(ChatError::Call)??;
    registry
        .lock()
        .map_err(|_| ChatError::Call(CallError::Internal))?
        .close_chat_session(caller, &session)
        .map_err(|error| ChatError::Call(call_error(error)))
}

fn chat_discord_error(error: wit::nelfie::api::discord_types::DiscordError) -> ChatError {
    match error {
        wit::nelfie::api::discord_types::DiscordError::Call(error) => ChatError::Call(error),
        _ => ChatError::Call(CallError::Unavailable),
    }
}

async fn tool_list(
    registry: &Mutex<Registry>,
    caller: &CallContext,
) -> Result<Vec<ToolDefinition>, CallError> {
    let routes = registry
        .lock()
        .map_err(|_| CallError::Internal)?
        .tool_list_routes(caller)
        .map_err(call_error)?;
    let mut visible = Vec::new();
    for (route, allowed) in routes {
        let sender = registry
            .lock()
            .map_err(|_| CallError::Internal)?
            .worker(route.provider())
            .map_err(call_error)?;
        let definitions = forward(&route, sender, |context, done| Job::ListTools {
            context,
            done,
        })
        .await??;
        for definition in validate_tool_definitions(&route, definitions)? {
            if allowed.contains(&definition.id.name) {
                visible.push(definition);
            }
        }
    }
    Ok(visible)
}

async fn tool_invoke(
    accessor: &Accessor<State>,
    registry: &Mutex<Registry>,
    caller: &CallContext,
    id: ToolId,
    mut arguments: ToolValue,
    tool_context: Option<ToolContext>,
) -> Result<ToolValue, CallError> {
    if tool_context
        .as_ref()
        .is_some_and(|context| !valid_tool_context(context))
    {
        return reject_tool_value(accessor, &mut arguments, CallError::InvalidArgument);
    }
    if arguments.body.len() > MAX_TOOL_VALUE_BYTES {
        return reject_tool_value(accessor, &mut arguments, CallError::LimitExceeded);
    }
    if arguments.attachments.len() > MAX_TOOL_ATTACHMENTS {
        return reject_tool_value(accessor, &mut arguments, CallError::LimitExceeded);
    }
    let input = serde_json::from_str::<serde_json::Value>(&arguments.body)
        .map_err(|_| CallError::InvalidArgument);
    let input = match input {
        Ok(input) if json_value_within_depth(&input, 0) => input,
        Ok(_) => return reject_tool_value(accessor, &mut arguments, CallError::LimitExceeded),
        Err(error) => return reject_tool_value(accessor, &mut arguments, error),
    };
    let (route, sender) = {
        let registry = registry.lock().map_err(|_| CallError::Internal)?;
        let route = match registry.tool_route(caller, &id.plugin, &id.name) {
            Ok(route) => route,
            Err(error) => return reject_tool_value(accessor, &mut arguments, call_error(error)),
        };
        let sender = match registry.worker(route.provider()) {
            Ok(sender) => sender,
            Err(error) => {
                return reject_tool_value(accessor, &mut arguments, call_error(error));
            }
        };
        (route, sender)
    };
    let definitions = match forward(&route, sender.clone(), |context, done| Job::ListTools {
        context,
        done,
    })
    .await
    {
        Ok(Ok(definitions)) => definitions,
        Ok(Err(error)) => return reject_tool_value(accessor, &mut arguments, error),
        Err(error) => return reject_tool_value(accessor, &mut arguments, error),
    };
    let definitions = match validate_tool_definitions(&route, definitions) {
        Ok(definitions) => definitions,
        Err(error) => return reject_tool_value(accessor, &mut arguments, error),
    };
    let definition = definitions
        .into_iter()
        .find(|definition| definition.id.plugin == id.plugin && definition.id.name == id.name)
        .ok_or(CallError::InvalidResult);
    let definition = match definition {
        Ok(definition) => definition,
        Err(error) => return reject_tool_value(accessor, &mut arguments, error),
    };
    let validator = match tool_validator(&definition.input_schema) {
        Ok(validator) => validator,
        Err(_) => return reject_tool_value(accessor, &mut arguments, CallError::InvalidResult),
    };
    if !validator.is_valid(&input)
        || (!definition.accepts_attachments && !arguments.attachments.is_empty())
    {
        return reject_tool_value(accessor, &mut arguments, CallError::InvalidArgument);
    }

    let requester = Caller {
        guild: caller.instance().guild,
        activation: caller.activation(),
        plugin: plugin_id(&caller.instance().plugin),
    };
    let input_cancel = CancellationToken::new();
    let _cancel = input_cancel.clone().drop_guard();
    let call_cancel = CancellationToken::new();
    let _call_cancel = call_cancel.clone().drop_guard();
    let output_cancel = CancellationToken::new();
    let arguments = relay_tool_value(accessor, caller, &input_cancel, arguments)?;
    let (done, result) = oneshot::channel();
    sender
        .try_send(Job::InvokeTool {
            context: route.provider().clone(),
            requester,
            id,
            arguments,
            tool_context,
            input_cancel: input_cancel.clone(),
            call_cancel: call_cancel.clone(),
            output_cancel,
            done,
        })
        .map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => CallError::Busy,
            mpsc::error::TrySendError::Closed(_) => CallError::Unavailable,
        })?;
    let relay = tokio::time::timeout(TOOL_INVOKE_TIMEOUT, result)
        .await
        .map_err(|_| CallError::Timeout)?
        .map_err(|_| CallError::Unavailable)??;
    input_cancel.cancel();
    accessor
        .with(|mut store| restore_tool_value(store.as_context_mut(), relay))
        .map_err(|_| CallError::Internal)
}

fn reject_tool_value<T>(
    accessor: &Accessor<State>,
    value: &mut ToolValue,
    error: CallError,
) -> Result<T, CallError> {
    accessor
        .with(|mut store| close_tool_value_resources(store.as_context_mut(), value))
        .map_err(|_| CallError::Internal)?;
    Err(error)
}

fn relay_tool_value(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    mut value: ToolValue,
) -> Result<ToolValueRelay, CallError> {
    if value.attachments.len() > MAX_TOOL_ATTACHMENTS {
        accessor
            .with(|mut store| close_tool_value_resources(store.as_context_mut(), &mut value))
            .map_err(|_| CallError::Internal)?;
        cancel.cancel();
        return Err(CallError::LimitExceeded);
    }
    let ToolValue { body, attachments } = value;
    let attachments = attachments
        .into_iter()
        .map(|file| relay_file(accessor, context, cancel, file).map_err(provider_call_error))
        .collect::<Result<_, _>>()?;
    Ok(ToolValueRelay { body, attachments })
}

fn restore_tool_value(
    mut store: StoreContextMut<'_, State>,
    value: ToolValueRelay,
) -> wasmtime::Result<ToolValue> {
    Ok(ToolValue {
        body: value.body,
        attachments: value
            .attachments
            .into_iter()
            .map(|file| restore_file(&mut store, file))
            .collect::<wasmtime::Result<_>>()?,
    })
}

fn relay_tool_value_from_store(
    store: &mut StoreContextMut<'_, State>,
    context: &CallContext,
    cancel: &CancellationToken,
    mut value: ToolValue,
) -> Result<ToolValueRelay, CallError> {
    let valid_body = value.body.len() <= MAX_TOOL_VALUE_BYTES
        && serde_json::from_str::<serde_json::Value>(&value.body)
            .is_ok_and(|body| json_value_within_depth(&body, 0));
    if !valid_body || value.attachments.len() > MAX_TOOL_ATTACHMENTS {
        close_tool_value_resources(store.as_context_mut(), &mut value)
            .map_err(|_| CallError::Internal)?;
        cancel.cancel();
        return Err(if valid_body {
            CallError::LimitExceeded
        } else {
            CallError::InvalidResult
        });
    }
    let ToolValue { body, attachments } = value;
    let attachments = attachments
        .into_iter()
        .map(|file| {
            let File { name, data } = file;
            Ok(RelayFile {
                name,
                data: relay_binary_from_store(store, context, cancel, data)
                    .map_err(provider_call_error)?,
            })
        })
        .collect::<Result<_, CallError>>()?;
    Ok(ToolValueRelay { body, attachments })
}

fn close_tool_value_resources(
    mut store: StoreContextMut<'_, State>,
    value: &mut ToolValue,
) -> wasmtime::Result<()> {
    for attachment in &mut value.attachments {
        close_binary_resources(&mut store, &mut attachment.data)?;
    }
    Ok(())
}

fn provider_call_error(error: ProviderError) -> CallError {
    match error {
        ProviderError::Call(error) => error,
        _ => CallError::Internal,
    }
}

fn validate_tool_definitions(
    route: &Route,
    definitions: Vec<ToolDefinition>,
) -> Result<Vec<ToolDefinition>, CallError> {
    let manifest = route.package().manifest();
    if definitions.len() > MAX_TOOL_DEFINITIONS || definitions.len() != manifest.tools.len() {
        return Err(CallError::InvalidResult);
    }
    let provider_id = route.provider().instance().plugin.id();
    let mut names = std::collections::BTreeSet::new();
    for definition in &definitions {
        if definition.id.plugin != provider_id
            || !manifest.tools.contains(&definition.id.name)
            || !names.insert(definition.id.name.clone())
            || definition.description.trim().is_empty()
            || definition.description.len() > MAX_TOOL_DESCRIPTION_BYTES
        {
            return Err(CallError::InvalidResult);
        }
        tool_validator(&definition.input_schema).map_err(|_| CallError::InvalidResult)?;
    }
    let expected = manifest
        .tools
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    if names != expected {
        return Err(CallError::InvalidResult);
    }
    Ok(definitions)
}

fn tool_validator(schema_text: &str) -> Result<jsonschema::Validator, ()> {
    if schema_text.len() > MAX_TOOL_SCHEMA_BYTES {
        return Err(());
    }
    let schema: serde_json::Value = serde_json::from_str(schema_text).map_err(|_| ())?;
    if !json_value_within_depth(&schema, 0) {
        return Err(());
    }
    jsonschema::draft202012::options()
        .offline()
        .with_pattern_options(jsonschema::PatternOptions::regex())
        .build(&schema)
        .map_err(|_| ())
}

fn json_value_within_depth(value: &serde_json::Value, depth: usize) -> bool {
    if depth > 64 {
        return false;
    }
    match value {
        serde_json::Value::Array(values) => values
            .iter()
            .all(|value| json_value_within_depth(value, depth + 1)),
        serde_json::Value::Object(values) => values
            .values()
            .all(|value| json_value_within_depth(value, depth + 1)),
        _ => true,
    }
}

async fn provider_generate(
    accessor: &Accessor<State>,
    arguments: Generation,
) -> Result<GenerationStream, ProviderError> {
    let (registry, caller) = accessor
        .with(|mut access| access.data_mut().caller())
        .map_err(ProviderError::Call)?;
    let (route, sender) = {
        let registry = registry
            .lock()
            .map_err(|_| ProviderError::Call(CallError::Internal))?;
        let route = registry
            .route_typed(&caller, GENERATE)
            .map_err(|error| ProviderError::Call(call_error(error)))?;
        let sender = registry
            .worker(route.provider())
            .map_err(|error| ProviderError::Call(call_error(error)))?;
        (Arc::new(route), sender)
    };

    let cancel = CancellationToken::new();
    let arguments = relay_generation_request(accessor, &caller, &cancel, arguments)?;
    let mut provider_context = route.provider().clone();
    provider_context.cancel_with(cancel.clone());
    let (events, event_receiver) = mpsc::channel(MAX_PENDING);
    let (done, done_receiver) = oneshot::channel();
    sender
        .try_send(Job::Generate {
            context: provider_context,
            cancel: cancel.clone(),
            arguments,
            events,
            done,
        })
        .map_err(|error| {
            cancel.cancel();
            ProviderError::Call(match error {
                mpsc::error::TrySendError::Full(_) => CallError::Busy,
                mpsc::error::TrySendError::Closed(_) => CallError::Unavailable,
            })
        })?;

    accessor
        .with(|mut store| {
            let events = StreamReader::new(
                store.as_context_mut(),
                GenerationBridge {
                    receiver: event_receiver,
                    route: Arc::clone(&route),
                    route_cancelled: route_cancellation(Arc::clone(&route)),
                    cancel: cancel.clone(),
                    terminal: false,
                },
            )?;
            let done = FutureReader::new(
                store.as_context_mut(),
                GenerationResultBridge {
                    receiver: done_receiver,
                    route_cancelled: route_cancellation(Arc::clone(&route)),
                    route,
                    cancel,
                    terminal: false,
                },
            )?;
            Ok::<_, wasmtime::Error>((events, done))
        })
        .map_err(|_| ProviderError::Call(CallError::Internal))
}

async fn provider_image_generate(
    accessor: &Accessor<State>,
    arguments: ImageRequest,
) -> Result<Binary, ProviderError> {
    let (registry, caller) = accessor
        .with(|mut access| access.data_mut().caller())
        .map_err(ProviderError::Call)?;
    let (route, sender) = {
        let registry = registry
            .lock()
            .map_err(|_| ProviderError::Call(CallError::Internal))?;
        let route = registry
            .route_typed(&caller, IMAGE_GENERATE)
            .map_err(|error| ProviderError::Call(call_error(error)))?;
        let sender = registry
            .worker(route.provider())
            .map_err(|error| ProviderError::Call(call_error(error)))?;
        (Arc::new(route), sender)
    };

    let cancel = CancellationToken::new();
    let mut cancel_on_drop = CancelBridgeOnDrop {
        cancel: cancel.clone(),
        finished: false,
    };
    let mut provider_context = route.provider().clone();
    provider_context.cancel_with(cancel.clone());
    let (done, result) = oneshot::channel();
    sender
        .try_send(Job::ImageGenerate {
            context: provider_context,
            cancel: cancel.clone(),
            arguments,
            done,
        })
        .map_err(|error| {
            ProviderError::Call(match error {
                mpsc::error::TrySendError::Full(_) => CallError::Busy,
                mpsc::error::TrySendError::Closed(_) => CallError::Unavailable,
            })
        })?;
    let relay = tokio::select! {
        biased;
        _ = route.cancelled() => return Err(ProviderError::Call(CallError::Cancelled)),
        result = tokio::time::timeout(CALL_TIMEOUT, result) => {
            result
                .map_err(|_| ProviderError::Call(CallError::Timeout))?
                .map_err(|_| ProviderError::Call(CallError::Unavailable))??
        }
    };
    if !route.is_live() {
        return Err(ProviderError::Call(CallError::Cancelled));
    }
    let binary = accessor
        .with(|mut access| {
            let mut store = access.as_context_mut();
            restore_binary(&mut store, relay)
        })
        .map_err(|_| ProviderError::Call(CallError::Internal))?;
    cancel_on_drop.finished = true;
    Ok(binary)
}

fn relay_generation_request(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    request: Generation,
) -> Result<GenerationRelay, ProviderError> {
    if generation_input_binary_count(&request) > MAX_GENERATION_BINARY_PARTS {
        let mut request = request;
        accessor
            .with(|mut store| {
                close_generation_input_resources(store.as_context_mut(), &mut request)
            })
            .map_err(|_| ProviderError::Call(CallError::Internal))?;
        return Err(ProviderError::Call(CallError::LimitExceeded));
    }

    let Generation {
        model,
        input,
        max_output_tokens,
        temperature,
        format,
        tools,
        choice,
    } = request;
    let input = input
        .into_iter()
        .map(|item| relay_input_item(accessor, context, cancel, item))
        .collect::<Result<_, _>>()?;
    Ok(GenerationRelay {
        model,
        input,
        max_output_tokens,
        temperature,
        format,
        tools,
        choice,
    })
}

fn generation_input_binary_count(request: &Generation) -> usize {
    request
        .input
        .iter()
        .map(|item| match item {
            InputItem::User(content) | InputItem::Assistant(content) => content
                .iter()
                .map(|part| match part {
                    Content::Image(_)
                    | Content::Audio(_)
                    | Content::Video(_)
                    | Content::File(_) => 1,
                    Content::Text(_) => 0,
                })
                .sum(),
            InputItem::ToolResult(result) => result.value.attachments.len(),
            InputItem::Instruction(_) | InputItem::ToolCall(_) => 0,
        })
        .sum()
}

fn relay_input_item(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    item: InputItem,
) -> Result<RelayInputItem, ProviderError> {
    Ok(match item {
        InputItem::Instruction(text) => RelayInputItem::Instruction(text),
        InputItem::User(content) => RelayInputItem::User(
            content
                .into_iter()
                .map(|part| relay_content(accessor, context, cancel, part))
                .collect::<Result<_, _>>()?,
        ),
        InputItem::Assistant(content) => RelayInputItem::Assistant(
            content
                .into_iter()
                .map(|part| relay_content(accessor, context, cancel, part))
                .collect::<Result<_, _>>()?,
        ),
        InputItem::ToolCall(call) => RelayInputItem::ToolCall(call),
        InputItem::ToolResult(result) => RelayInputItem::ToolResult {
            id: result.id,
            value: result.value.body,
            attachments: result
                .value
                .attachments
                .into_iter()
                .map(|file| relay_file(accessor, context, cancel, file))
                .collect::<Result<_, _>>()?,
            failed: result.failed,
        },
    })
}

fn relay_content(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    content: Content,
) -> Result<RelayContent, ProviderError> {
    Ok(match content {
        Content::Text(text) => RelayContent::Text(text),
        Content::Image(binary) => {
            RelayContent::Image(relay_binary(accessor, context, cancel, binary)?)
        }
        Content::Audio(binary) => {
            RelayContent::Audio(relay_binary(accessor, context, cancel, binary)?)
        }
        Content::Video(binary) => {
            RelayContent::Video(relay_binary(accessor, context, cancel, binary)?)
        }
        Content::File(file) => RelayContent::File(relay_file(accessor, context, cancel, file)?),
    })
}

fn chat_content_binary_count(content: &[Content]) -> usize {
    content
        .iter()
        .filter(|part| {
            matches!(
                part,
                Content::Image(_) | Content::Audio(_) | Content::Video(_) | Content::File(_)
            )
        })
        .count()
}

fn relay_chat_turn_input(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    mut input: TurnInput,
) -> Result<TurnInputRelay, ChatError> {
    if input
        .context
        .as_ref()
        .is_some_and(|context| !valid_tool_context(context))
    {
        accessor
            .with(|mut store| {
                let mut store = store.as_context_mut();
                close_content_resources(&mut store, &mut input.parts)
            })
            .map_err(|_| ChatError::Call(CallError::Internal))?;
        cancel.cancel();
        return Err(ChatError::Call(CallError::InvalidArgument));
    }
    if input.parts.len() > MAX_CHAT_CONTENT_PARTS
        || chat_content_binary_count(&input.parts) > MAX_GENERATION_BINARY_PARTS
    {
        accessor
            .with(|mut store| {
                let mut store = store.as_context_mut();
                close_content_resources(&mut store, &mut input.parts)
            })
            .map_err(|_| ChatError::Call(CallError::Internal))?;
        cancel.cancel();
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    let mut parts = Vec::with_capacity(input.parts.len());
    let mut content = input.parts.into_iter();
    while let Some(part) = content.next() {
        match relay_content(accessor, context, cancel, part) {
            Ok(part) => parts.push(part),
            Err(error) => {
                let mut remaining = content.collect::<Vec<_>>();
                accessor
                    .with(|mut store| {
                        let mut store = store.as_context_mut();
                        close_content_resources(&mut store, &mut remaining)
                    })
                    .map_err(|_| ChatError::Call(CallError::Internal))?;
                cancel.cancel();
                return Err(ChatError::Call(provider_call_error(error)));
            }
        }
    }
    Ok(TurnInputRelay {
        parts,
        context: input.context,
    })
}

fn relay_chat_turn_result(
    mut store: StoreContextMut<'_, State>,
    context: &CallContext,
    cancel: &CancellationToken,
    mut result: TurnResult,
) -> Result<TurnResultRelay, ChatError> {
    if result.output.len() > MAX_CHAT_CONTENT_PARTS
        || chat_content_binary_count(&result.output) > MAX_GENERATION_BINARY_PARTS
    {
        close_content_resources(&mut store, &mut result.output)
            .map_err(|_| ChatError::Call(CallError::Internal))?;
        cancel.cancel();
        return Err(ChatError::Call(CallError::LimitExceeded));
    }
    let mut output = Vec::with_capacity(result.output.len());
    let mut content = result.output.into_iter();
    while let Some(part) = content.next() {
        match relay_output_content(&mut store, context, cancel, part) {
            Ok(part) => output.push(part),
            Err(error) => {
                let mut remaining = content.collect::<Vec<_>>();
                close_content_resources(&mut store, &mut remaining)
                    .map_err(|_| ChatError::Call(CallError::Internal))?;
                cancel.cancel();
                return Err(ChatError::Call(provider_call_error(error)));
            }
        }
    }
    Ok(TurnResultRelay {
        output,
        reason: result.reason,
        usage: result.usage,
    })
}

fn restore_chat_turn_input(
    mut store: StoreContextMut<'_, State>,
    input: TurnInputRelay,
) -> wasmtime::Result<TurnInput> {
    Ok(TurnInput {
        parts: input
            .parts
            .into_iter()
            .map(|part| restore_content(&mut store, part))
            .collect::<wasmtime::Result<_>>()?,
        context: input.context,
    })
}

fn valid_tool_context(context: &ToolContext) -> bool {
    context.channel != Some(0)
        && context.message != Some(0)
        && context.user != Some(0)
        && (context.message.is_none() || (context.channel.is_some() && context.user.is_some()))
}

fn restore_chat_turn_result(
    mut store: StoreContextMut<'_, State>,
    result: TurnResultRelay,
) -> Result<TurnResult, ChatError> {
    Ok(TurnResult {
        output: result
            .output
            .into_iter()
            .map(|part| {
                restore_content(&mut store, part)
                    .map_err(|_| ChatError::Call(CallError::LimitExceeded))
            })
            .collect::<Result<_, _>>()?,
        reason: result.reason,
        usage: result.usage,
    })
}

fn relay_file(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    file: File,
) -> Result<RelayFile, ProviderError> {
    Ok(RelayFile {
        name: file.name,
        data: relay_binary(accessor, context, cancel, file.data)?,
    })
}

fn relay_draft(
    accessor: &Accessor<State>,
    context: &CallContext,
    cancel: &CancellationToken,
    mut draft: Draft,
) -> Result<DraftRelay, CallError> {
    if draft.attachments.len() > MAX_FORMAT_ATTACHMENTS {
        accessor
            .with(|mut store| close_draft_resources(store.as_context_mut(), &mut draft))
            .map_err(|_| CallError::Internal)?;
        cancel.cancel();
        return Err(CallError::LimitExceeded);
    }

    let mut attachments = Vec::with_capacity(draft.attachments.len());
    let mut files = draft.attachments.into_iter();
    while let Some(file) = files.next() {
        match relay_file(accessor, context, cancel, file) {
            Ok(file) => attachments.push(file),
            Err(error) => {
                let mut remaining = files.collect::<Vec<_>>();
                accessor
                    .with(|mut store| close_files(store.as_context_mut(), &mut remaining))
                    .map_err(|_| CallError::Internal)?;
                cancel.cancel();
                return Err(provider_call_error(error));
            }
        }
    }

    Ok(DraftRelay {
        text: draft.text,
        embeds: draft.embeds,
        attachments,
        buttons: draft.buttons,
        mentions: draft.mentions,
    })
}

fn close_files(mut store: StoreContextMut<'_, State>, files: &mut [File]) -> wasmtime::Result<()> {
    for file in files {
        close_binary_resources(&mut store, &mut file.data)?;
    }
    Ok(())
}

fn close_draft_resources(
    mut store: StoreContextMut<'_, State>,
    draft: &mut Draft,
) -> wasmtime::Result<()> {
    close_files(store.as_context_mut(), &mut draft.attachments)
}

fn relay_binary(
    accessor: &Accessor<State>,
    context: &CallContext,
    parent_cancel: &CancellationToken,
    binary: Binary,
) -> Result<BinaryRelay, ProviderError> {
    let Binary {
        mime,
        length,
        bytes,
        done,
    } = binary;
    let (sender, chunks) = mpsc::channel(BINARY_BRIDGE_CHUNKS);
    let (done_sender, completion) = oneshot::channel();
    let cancel = parent_cancel.child_token();
    accessor
        .with(|mut store| {
            bytes.pipe(
                store.as_context_mut(),
                BinaryChunkForwarder::new(context.clone(), cancel.clone(), sender),
            )?;
            done.pipe(
                store.as_context_mut(),
                BinaryDoneForwarder {
                    context: context.clone(),
                    cancel: cancel.clone(),
                    cancelled: cancellation_future(cancel.clone()),
                    sender: Some(done_sender),
                },
            )?;
            Ok::<_, wasmtime::Error>(())
        })
        .map_err(|_| ProviderError::Call(CallError::Internal))?;
    Ok(BinaryRelay {
        mime,
        length,
        chunks,
        done: completion,
        cancel,
    })
}

fn restore_generation_request(
    mut store: StoreContextMut<'_, State>,
    request: GenerationRelay,
) -> wasmtime::Result<Generation> {
    let input = request
        .input
        .into_iter()
        .map(|item| restore_input_item(&mut store, item))
        .collect::<wasmtime::Result<_>>()?;
    Ok(Generation {
        model: request.model,
        input,
        max_output_tokens: request.max_output_tokens,
        temperature: request.temperature,
        format: request.format,
        tools: request.tools,
        choice: request.choice,
    })
}

fn restore_input_item(
    store: &mut StoreContextMut<'_, State>,
    item: RelayInputItem,
) -> wasmtime::Result<InputItem> {
    Ok(match item {
        RelayInputItem::Instruction(text) => InputItem::Instruction(text),
        RelayInputItem::User(content) => InputItem::User(
            content
                .into_iter()
                .map(|part| restore_content(store, part))
                .collect::<wasmtime::Result<_>>()?,
        ),
        RelayInputItem::Assistant(content) => InputItem::Assistant(
            content
                .into_iter()
                .map(|part| restore_content(store, part))
                .collect::<wasmtime::Result<_>>()?,
        ),
        RelayInputItem::ToolCall(call) => InputItem::ToolCall(call),
        RelayInputItem::ToolResult {
            id,
            value,
            attachments,
            failed,
        } => InputItem::ToolResult(ToolOutput {
            id,
            value: ToolValue {
                body: value,
                attachments: attachments
                    .into_iter()
                    .map(|file| restore_file(store, file))
                    .collect::<wasmtime::Result<_>>()?,
            },
            failed,
        }),
    })
}

fn restore_content(
    store: &mut StoreContextMut<'_, State>,
    content: RelayContent,
) -> wasmtime::Result<Content> {
    Ok(match content {
        RelayContent::Text(text) => Content::Text(text),
        RelayContent::Image(binary) => Content::Image(restore_binary(store, binary)?),
        RelayContent::Audio(binary) => Content::Audio(restore_binary(store, binary)?),
        RelayContent::Video(binary) => Content::Video(restore_binary(store, binary)?),
        RelayContent::File(file) => Content::File(restore_file(store, file)?),
    })
}

fn restore_file(store: &mut StoreContextMut<'_, State>, file: RelayFile) -> wasmtime::Result<File> {
    Ok(File {
        name: file.name,
        data: restore_binary(store, file.data)?,
    })
}

fn restore_draft(
    store: &mut StoreContextMut<'_, State>,
    draft: DraftRelay,
) -> wasmtime::Result<Draft> {
    Ok(Draft {
        text: draft.text,
        embeds: draft.embeds,
        attachments: draft
            .attachments
            .into_iter()
            .map(|file| restore_file(store, file))
            .collect::<wasmtime::Result<_>>()?,
        buttons: draft.buttons,
        mentions: draft.mentions,
    })
}

fn restore_binary(
    store: &mut StoreContextMut<'_, State>,
    binary: BinaryRelay,
) -> wasmtime::Result<Binary> {
    let BinaryRelay {
        mime,
        length,
        chunks,
        done,
        cancel,
    } = binary;
    let bytes = StreamReader::new(
        store.as_context_mut(),
        BinaryChunkProducer {
            receiver: chunks,
            pending: None,
            cancelled: cancellation_future(cancel.clone()),
            cancel: cancel.clone(),
            terminal: false,
        },
    )?;
    let done = FutureReader::new(store.as_context_mut(), async move {
        let mut cancel_on_drop = CancelBridgeOnDrop {
            cancel: cancel.clone(),
            finished: false,
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(CallError::Cancelled),
            result = done => result.unwrap_or(Err(CallError::Unavailable)),
        };
        cancel_on_drop.finished = true;
        wasmtime::error::Ok(result)
    })?;
    Ok(Binary {
        mime,
        length,
        bytes,
        done,
    })
}

fn restore_generation_result(
    mut store: StoreContextMut<'_, State>,
    result: GenerationResultRelay,
) -> Result<GenerationResult, ProviderError> {
    let output = result
        .output
        .into_iter()
        .map(|item| match item {
            RelayOutputItem::Message(content) => Ok(OutputItem::Message(
                content
                    .into_iter()
                    .map(|part| restore_content(&mut store, part))
                    .collect::<wasmtime::Result<_>>()
                    .map_err(|_| ProviderError::Call(CallError::LimitExceeded))?,
            )),
            RelayOutputItem::ToolCall(call) => Ok(OutputItem::ToolCall(call)),
        })
        .collect::<Result<_, ProviderError>>()?;
    Ok(GenerationResult {
        model: result.model,
        output,
        reason: result.reason,
        usage: result.usage,
    })
}

struct GenerationResultBridge {
    receiver: oneshot::Receiver<Result<GenerationResultRelay, ProviderError>>,
    route: Arc<super::Route>,
    route_cancelled: BoxFuture<'static, ()>,
    cancel: CancellationToken,
    terminal: bool,
}

impl FutureProducer<State> for GenerationResultBridge {
    type Item = Result<GenerationResult, ProviderError>;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        store: StoreContextMut<'_, State>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        let this = self.as_mut().get_mut();
        let route_cancelled = this.route_cancelled.as_mut().poll(cx).is_ready();
        if this.cancel.is_cancelled() || route_cancelled || !this.route.is_live() {
            this.cancel.cancel();
            this.terminal = true;
            return Poll::Ready(Ok(Some(Err(ProviderError::Call(CallError::Cancelled)))));
        }
        match Pin::new(&mut this.receiver).poll(cx) {
            Poll::Pending if finish => {
                this.terminal = true;
                Poll::Ready(Ok(None))
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => {
                this.terminal = true;
                Poll::Ready(Ok(Some(Err(ProviderError::Call(CallError::Unavailable)))))
            }
            Poll::Ready(Ok(Err(error))) => {
                this.terminal = true;
                Poll::Ready(Ok(Some(Err(error))))
            }
            Poll::Ready(Ok(Ok(result))) => {
                this.terminal = true;
                Poll::Ready(Ok(Some(restore_generation_result(store, result))))
            }
        }
    }
}

impl Drop for GenerationResultBridge {
    fn drop(&mut self) {
        if !self.terminal {
            self.cancel.cancel();
        }
    }
}

type PermitFuture<T> = Pin<
    Box<
        dyn Future<Output = Option<Result<mpsc::OwnedPermit<T>, mpsc::error::SendError<()>>>>
            + Send,
    >,
>;

fn cancellation_future(cancel: CancellationToken) -> BoxFuture<'static, ()> {
    Box::pin(async move { cancel.cancelled().await })
}

fn route_cancellation(route: Arc<Route>) -> BoxFuture<'static, ()> {
    Box::pin(async move { route.cancelled().await })
}

fn reserve_or_cancel<T: Send + 'static>(
    sender: mpsc::Sender<T>,
    cancel: CancellationToken,
) -> PermitFuture<T> {
    Box::pin(async move {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            permit = sender.reserve_owned() => Some(permit),
        }
    })
}

struct BinaryChunkForwarder {
    context: CallContext,
    cancel: CancellationToken,
    cancelled: BoxFuture<'static, ()>,
    sender: mpsc::Sender<Vec<u8>>,
    pending: Option<Vec<u8>>,
    reserve: Option<PermitFuture<Vec<u8>>>,
}

impl BinaryChunkForwarder {
    fn new(context: CallContext, cancel: CancellationToken, sender: mpsc::Sender<Vec<u8>>) -> Self {
        let cancelled = cancellation_future(cancel.clone());
        Self {
            context,
            cancel,
            cancelled,
            sender,
            pending: None,
            reserve: None,
        }
    }
}

impl StreamConsumer<State> for BinaryChunkForwarder {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        store: StoreContextMut<'_, State>,
        source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        if !this.context.is_live()
            || this.cancel.is_cancelled()
            || this.cancelled.as_mut().poll(cx).is_ready()
        {
            this.cancel.cancel();
            return Poll::Ready(Ok(StreamResult::Dropped));
        }

        if this.pending.is_none() {
            let mut source = source.as_direct(store);
            let bytes = source.remaining();
            if bytes.is_empty() {
                if finish {
                    return Poll::Ready(Ok(StreamResult::Dropped));
                }
                return Poll::Pending;
            }
            let size = bytes.len().min(BINARY_BRIDGE_CHUNK_BYTES);
            this.pending = Some(bytes[..size].to_vec());
            source.mark_read(size);
        }
        if this.reserve.is_none() {
            this.reserve = Some(reserve_or_cancel(this.sender.clone(), this.cancel.clone()));
        }
        match this.reserve.as_mut().unwrap().as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(permit))) => {
                this.reserve = None;
                let bytes = this.pending.take().unwrap();
                permit.send(bytes);
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                this.cancel.cancel();
                Poll::Ready(Ok(StreamResult::Dropped))
            }
        }
    }
}

struct BinaryDoneForwarder {
    context: CallContext,
    cancel: CancellationToken,
    cancelled: BoxFuture<'static, ()>,
    sender: Option<oneshot::Sender<Result<(), CallError>>>,
}

impl FutureConsumer<State> for BinaryDoneForwarder {
    type Item = Result<(), CallError>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.cancel.is_cancelled() || this.cancelled.as_mut().poll(cx).is_ready() {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(Err(CallError::Cancelled));
            }
            return Poll::Ready(Ok(()));
        }
        let mut values = Vec::with_capacity(1);
        source.read(store.as_context_mut(), &mut values)?;
        if let Some(result) = values.pop() {
            if let Some(sender) = this.sender.take() {
                let result = if this.context.is_live() && !this.cancel.is_cancelled() {
                    result
                } else {
                    Err(CallError::Cancelled)
                };
                let _ = sender.send(result);
            }
            Poll::Ready(Ok(()))
        } else if finish {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(Err(CallError::Cancelled));
            }
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

struct BinaryChunkProducer {
    receiver: mpsc::Receiver<Vec<u8>>,
    pending: Option<Vec<u8>>,
    cancelled: BoxFuture<'static, ()>,
    cancel: CancellationToken,
    terminal: bool,
}

impl StreamProducer<State> for BinaryChunkProducer {
    type Item = u8;
    type Buffer = wasmtime::component::VecBuffer<u8>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'a, State>,
        mut destination: Destination<'a, Self::Item, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        if this.cancel.is_cancelled() || this.cancelled.as_mut().poll(cx).is_ready() {
            this.terminal = true;
            destination.set_buffer(wasmtime::component::VecBuffer::from(Vec::new()));
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        let bytes = match this.pending.take() {
            Some(bytes) => Some(bytes),
            None => match Pin::new(&mut this.receiver).poll_recv(cx) {
                Poll::Ready(bytes) => bytes,
                Poll::Pending => return Poll::Pending,
            },
        };
        let Some(mut bytes) = bytes else {
            this.terminal = true;
            destination.set_buffer(wasmtime::component::VecBuffer::from(Vec::new()));
            return Poll::Ready(Ok(StreamResult::Dropped));
        };
        let capacity = destination.remaining(&mut store).unwrap_or(1).max(1);
        if bytes.len() > capacity {
            this.pending = Some(bytes.split_off(capacity));
        }
        destination.set_buffer(wasmtime::component::VecBuffer::from(bytes));
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl Drop for BinaryChunkProducer {
    fn drop(&mut self) {
        if !self.terminal {
            self.cancel.cancel();
        }
    }
}

fn close_generation_input_resources(
    mut store: StoreContextMut<'_, State>,
    request: &mut Generation,
) -> wasmtime::Result<()> {
    for item in &mut request.input {
        match item {
            InputItem::User(content) | InputItem::Assistant(content) => {
                close_content_resources(&mut store, content)?;
            }
            InputItem::ToolResult(result) => {
                for attachment in &mut result.value.attachments {
                    close_binary_resources(&mut store, &mut attachment.data)?;
                }
            }
            InputItem::Instruction(_) | InputItem::ToolCall(_) => {}
        }
    }
    Ok(())
}

fn generation_output_binary_count(result: &GenerationResult) -> usize {
    result
        .output
        .iter()
        .map(|item| match item {
            OutputItem::Message(content) => content
                .iter()
                .map(|part| match part {
                    Content::Image(_)
                    | Content::Audio(_)
                    | Content::Video(_)
                    | Content::File(_) => 1,
                    Content::Text(_) => 0,
                })
                .sum(),
            OutputItem::ToolCall(_) => 0,
        })
        .sum()
}

fn relay_generation_result(
    mut store: StoreContextMut<'_, State>,
    context: &CallContext,
    cancel: &CancellationToken,
    result: GenerationResult,
) -> Result<GenerationResultRelay, ProviderError> {
    if generation_output_binary_count(&result) > MAX_GENERATION_BINARY_PARTS {
        let mut result = result;
        close_generation_result_resources(store, &mut result)
            .map_err(|_| ProviderError::Call(CallError::Internal))?;
        cancel.cancel();
        return Err(ProviderError::Call(CallError::LimitExceeded));
    }
    let GenerationResult {
        model,
        output,
        reason,
        usage,
    } = result;
    let output = output
        .into_iter()
        .map(|item| match item {
            OutputItem::Message(content) => Ok(RelayOutputItem::Message(
                content
                    .into_iter()
                    .map(|part| relay_output_content(&mut store, context, cancel, part))
                    .collect::<Result<_, _>>()?,
            )),
            OutputItem::ToolCall(call) => Ok(RelayOutputItem::ToolCall(call)),
        })
        .collect::<Result<_, ProviderError>>()?;
    Ok(GenerationResultRelay {
        model,
        output,
        reason,
        usage,
    })
}

fn relay_output_content(
    store: &mut StoreContextMut<'_, State>,
    context: &CallContext,
    cancel: &CancellationToken,
    content: Content,
) -> Result<RelayContent, ProviderError> {
    Ok(match content {
        Content::Text(text) => RelayContent::Text(text),
        Content::Image(binary) => {
            RelayContent::Image(relay_binary_from_store(store, context, cancel, binary)?)
        }
        Content::Audio(binary) => {
            RelayContent::Audio(relay_binary_from_store(store, context, cancel, binary)?)
        }
        Content::Video(binary) => {
            RelayContent::Video(relay_binary_from_store(store, context, cancel, binary)?)
        }
        Content::File(file) => RelayContent::File(RelayFile {
            name: file.name,
            data: relay_binary_from_store(store, context, cancel, file.data)?,
        }),
    })
}

fn relay_draft_from_store(
    store: &mut StoreContextMut<'_, State>,
    context: &CallContext,
    cancel: &CancellationToken,
    mut draft: Draft,
) -> Result<DraftRelay, CallError> {
    if draft.attachments.len() > MAX_FORMAT_ATTACHMENTS {
        close_draft_resources(store.as_context_mut(), &mut draft)
            .map_err(|_| CallError::Internal)?;
        cancel.cancel();
        return Err(CallError::LimitExceeded);
    }

    let mut attachments = Vec::with_capacity(draft.attachments.len());
    let mut files = draft.attachments.into_iter();
    while let Some(file) = files.next() {
        let relay = relay_binary_from_store(store, context, cancel, file.data);
        match relay {
            Ok(data) => attachments.push(RelayFile {
                name: file.name,
                data,
            }),
            Err(error) => {
                let mut remaining = files
                    .map(|file| File {
                        name: file.name,
                        data: file.data,
                    })
                    .collect::<Vec<_>>();
                close_files(store.as_context_mut(), &mut remaining)
                    .map_err(|_| CallError::Internal)?;
                cancel.cancel();
                return Err(provider_call_error(error));
            }
        }
    }

    Ok(DraftRelay {
        text: draft.text,
        embeds: draft.embeds,
        attachments,
        buttons: draft.buttons,
        mentions: draft.mentions,
    })
}

fn relay_binary_from_store(
    store: &mut StoreContextMut<'_, State>,
    context: &CallContext,
    parent_cancel: &CancellationToken,
    binary: Binary,
) -> Result<BinaryRelay, ProviderError> {
    let Binary {
        mime,
        length,
        bytes,
        done,
    } = binary;
    let (sender, chunks) = mpsc::channel(BINARY_BRIDGE_CHUNKS);
    let (done_sender, completion) = oneshot::channel();
    let cancel = parent_cancel.child_token();
    bytes
        .pipe(
            store.as_context_mut(),
            BinaryChunkForwarder::new(context.clone(), cancel.clone(), sender),
        )
        .map_err(|_| ProviderError::Call(CallError::Internal))?;
    done.pipe(
        store.as_context_mut(),
        BinaryDoneForwarder {
            context: context.clone(),
            cancel: cancel.clone(),
            cancelled: cancellation_future(cancel.clone()),
            sender: Some(done_sender),
        },
    )
    .map_err(|_| ProviderError::Call(CallError::Internal))?;
    Ok(BinaryRelay {
        mime,
        length,
        chunks,
        done: completion,
        cancel,
    })
}

fn close_generation_result_resources(
    mut store: StoreContextMut<'_, State>,
    result: &mut GenerationResult,
) -> wasmtime::Result<()> {
    for item in &mut result.output {
        if let OutputItem::Message(content) = item {
            close_content_resources(&mut store, content)?;
        }
    }
    Ok(())
}

fn close_content_resources(
    store: &mut StoreContextMut<'_, State>,
    content: &mut [Content],
) -> wasmtime::Result<()> {
    for item in content {
        match item {
            Content::Image(binary) | Content::Audio(binary) | Content::Video(binary) => {
                close_binary_resources(store, binary)?;
            }
            Content::File(file) => close_binary_resources(store, &mut file.data)?,
            Content::Text(_) => {}
        }
    }
    Ok(())
}

fn close_binary_resources(
    store: &mut StoreContextMut<'_, State>,
    binary: &mut Binary,
) -> wasmtime::Result<()> {
    binary.bytes.close(store.as_context_mut())?;
    binary.done.close(store.as_context_mut())?;
    Ok(())
}

struct GenerationBridge {
    receiver: mpsc::Receiver<GenerationEvent>,
    route: Arc<super::Route>,
    route_cancelled: BoxFuture<'static, ()>,
    cancel: CancellationToken,
    terminal: bool,
}

impl StreamProducer<State> for GenerationBridge {
    type Item = GenerationEvent;
    type Buffer = wasmtime::component::VecBuffer<GenerationEvent>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'a, State>,
        mut destination: Destination<'a, Self::Item, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        let route_cancelled = this.route_cancelled.as_mut().poll(cx).is_ready();
        if this.cancel.is_cancelled() || route_cancelled || !this.route.is_live() {
            this.cancel.cancel();
            this.terminal = true;
            destination.set_buffer(wasmtime::component::VecBuffer::from(Vec::new()));
            return Poll::Ready(Ok(StreamResult::Dropped));
        }

        let capacity = destination.remaining(&mut store).unwrap_or(1).clamp(1, 64);
        let mut batch = Vec::with_capacity(capacity);
        let mut closed = false;
        for _ in 0..capacity {
            match Pin::new(&mut this.receiver).poll_recv(cx) {
                Poll::Ready(Some(event)) => batch.push(event),
                Poll::Ready(None) => {
                    closed = true;
                    break;
                }
                Poll::Pending => break,
            }
        }
        if batch.is_empty() && !closed {
            return Poll::Pending;
        }
        if batch.is_empty() {
            this.terminal = true;
            destination.set_buffer(wasmtime::component::VecBuffer::from(batch));
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        destination.set_buffer(wasmtime::component::VecBuffer::from(batch));
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl Drop for GenerationBridge {
    fn drop(&mut self) {
        if !self.terminal {
            self.cancel.cancel();
        }
    }
}

struct GenerationEventForwarder {
    context: CallContext,
    cancel: CancellationToken,
    cancelled: BoxFuture<'static, ()>,
    sender: mpsc::Sender<GenerationEvent>,
    pending: Option<GenerationEvent>,
    reserve: Option<PermitFuture<GenerationEvent>>,
}

impl StreamConsumer<State> for GenerationEventForwarder {
    type Item = GenerationEvent;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        if !this.context.is_live()
            || this.cancel.is_cancelled()
            || this.cancelled.as_mut().poll(cx).is_ready()
        {
            this.cancel.cancel();
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        if this.pending.is_none() {
            let mut values = Vec::with_capacity(1);
            source.read(store.as_context_mut(), &mut values)?;
            this.pending = values.pop();
            if this.pending.is_none() {
                return if finish {
                    Poll::Ready(Ok(StreamResult::Dropped))
                } else {
                    Poll::Pending
                };
            }
        }
        if this.reserve.is_none() {
            this.reserve = Some(reserve_or_cancel(this.sender.clone(), this.cancel.clone()));
        }
        match this.reserve.as_mut().unwrap().as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(permit))) => {
                this.reserve = None;
                permit.send(this.pending.take().unwrap());
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => Poll::Ready(Ok(StreamResult::Dropped)),
        }
    }
}

struct GenerationResultForwarder {
    context: CallContext,
    cancel: CancellationToken,
    cancelled: BoxFuture<'static, ()>,
    sender: Option<oneshot::Sender<Result<GenerationResultRelay, ProviderError>>>,
}

impl FutureConsumer<State> for GenerationResultForwarder {
    type Item = Result<GenerationResult, ProviderError>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.cancel.is_cancelled() || this.cancelled.as_mut().poll(cx).is_ready() {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(Err(ProviderError::Call(CallError::Cancelled)));
            }
            return Poll::Ready(Ok(()));
        }
        let mut values = Vec::with_capacity(1);
        source.read(store.as_context_mut(), &mut values)?;
        let result = values.pop().map(|result| {
            if !this.context.is_live() || this.cancel.is_cancelled() {
                if let Ok(mut result) = result {
                    let _ = close_generation_result_resources(store.as_context_mut(), &mut result);
                }
                Err(ProviderError::Call(CallError::Cancelled))
            } else {
                match result {
                    Ok(result) => relay_generation_result(
                        store.as_context_mut(),
                        &this.context,
                        &this.cancel,
                        result,
                    ),
                    Err(error) => Err(error),
                }
            }
        });
        if let Some(result) = result {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(result);
            }
            Poll::Ready(Ok(()))
        } else if finish {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(Err(ProviderError::Call(CallError::Cancelled)));
            }
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

struct ChatTurnEventForwarder {
    context: CallContext,
    cancel: CancellationToken,
    cancelled: BoxFuture<'static, ()>,
    sender: mpsc::Sender<TurnEvent>,
    pending: Option<TurnEvent>,
    reserve: Option<PermitFuture<TurnEvent>>,
}

impl StreamConsumer<State> for ChatTurnEventForwarder {
    type Item = TurnEvent;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        if !this.context.is_live()
            || this.cancel.is_cancelled()
            || this.cancelled.as_mut().poll(cx).is_ready()
        {
            this.cancel.cancel();
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        if this.pending.is_none() {
            let mut values = Vec::with_capacity(1);
            source.read(store.as_context_mut(), &mut values)?;
            this.pending = values.pop();
            if this.pending.is_none() {
                return if finish {
                    Poll::Ready(Ok(StreamResult::Dropped))
                } else {
                    Poll::Pending
                };
            }
        }
        if this.reserve.is_none() {
            this.reserve = Some(reserve_or_cancel(this.sender.clone(), this.cancel.clone()));
        }
        match this.reserve.as_mut().unwrap().as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(permit))) => {
                this.reserve = None;
                permit.send(this.pending.take().unwrap());
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                this.cancel.cancel();
                Poll::Ready(Ok(StreamResult::Dropped))
            }
        }
    }
}

struct ChatTurnResultForwarder {
    context: CallContext,
    cancel: CancellationToken,
    cancelled: BoxFuture<'static, ()>,
    sender: Option<oneshot::Sender<Result<TurnResultRelay, ChatError>>>,
}

impl FutureConsumer<State> for ChatTurnResultForwarder {
    type Item = Result<TurnResult, ChatError>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.cancel.is_cancelled() || this.cancelled.as_mut().poll(cx).is_ready() {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(Err(ChatError::Call(CallError::Cancelled)));
            }
            return Poll::Ready(Ok(()));
        }
        let mut values = Vec::with_capacity(1);
        source.read(store.as_context_mut(), &mut values)?;
        let result = values.pop().map(|result| {
            if !this.context.is_live() || this.cancel.is_cancelled() {
                if let Ok(mut result) = result {
                    let _ = close_content_resources(&mut store, &mut result.output);
                }
                Err(ChatError::Call(CallError::Cancelled))
            } else {
                match result {
                    Ok(result) => relay_chat_turn_result(
                        store.as_context_mut(),
                        &this.context,
                        &this.cancel,
                        result,
                    ),
                    Err(error) => Err(error),
                }
            }
        });
        if let Some(result) = result {
            if let Some(sender) = this.sender.take()
                && sender.send(result).is_err()
            {
                this.cancel.cancel();
            }
            Poll::Ready(Ok(()))
        } else if finish {
            if let Some(sender) = this.sender.take() {
                let _ = sender.send(Err(ChatError::Call(CallError::Cancelled)));
            }
            Poll::Ready(Ok(()))
        } else {
            Poll::Pending
        }
    }
}

struct ChatTurnBridge {
    receiver: mpsc::Receiver<TurnEvent>,
    route: Arc<super::Route>,
    route_cancelled: BoxFuture<'static, ()>,
    cancel: CancellationToken,
    terminal: bool,
}

impl StreamProducer<State> for ChatTurnBridge {
    type Item = TurnEvent;
    type Buffer = wasmtime::component::VecBuffer<TurnEvent>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        mut store: StoreContextMut<'a, State>,
        mut destination: Destination<'a, Self::Item, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        let route_cancelled = this.route_cancelled.as_mut().poll(cx).is_ready();
        if this.cancel.is_cancelled() || route_cancelled || !this.route.is_live() {
            this.cancel.cancel();
            this.terminal = true;
            destination.set_buffer(wasmtime::component::VecBuffer::from(Vec::new()));
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        let capacity = destination.remaining(&mut store).unwrap_or(1).clamp(1, 64);
        let mut batch = Vec::with_capacity(capacity);
        let mut closed = false;
        for _ in 0..capacity {
            match Pin::new(&mut this.receiver).poll_recv(cx) {
                Poll::Ready(Some(event)) => batch.push(event),
                Poll::Ready(None) => {
                    closed = true;
                    break;
                }
                Poll::Pending => break,
            }
        }
        if batch.is_empty() && !closed {
            return Poll::Pending;
        }
        if batch.is_empty() {
            this.terminal = true;
            destination.set_buffer(wasmtime::component::VecBuffer::from(batch));
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        destination.set_buffer(wasmtime::component::VecBuffer::from(batch));
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl Drop for ChatTurnBridge {
    fn drop(&mut self) {
        if !self.terminal {
            self.cancel.cancel();
        }
    }
}

struct ChatTurnResultBridge {
    receiver: oneshot::Receiver<Result<TurnResultRelay, ChatError>>,
    route: Arc<super::Route>,
    route_cancelled: BoxFuture<'static, ()>,
    cancel: CancellationToken,
    terminal: bool,
}

impl FutureProducer<State> for ChatTurnResultBridge {
    type Item = Result<TurnResult, ChatError>;

    fn poll_produce(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        store: StoreContextMut<'_, State>,
        finish: bool,
    ) -> Poll<wasmtime::Result<Option<Self::Item>>> {
        let this = self.as_mut().get_mut();
        let route_cancelled = this.route_cancelled.as_mut().poll(cx).is_ready();
        if this.cancel.is_cancelled() || route_cancelled || !this.route.is_live() {
            this.cancel.cancel();
            this.terminal = true;
            return Poll::Ready(Ok(Some(Err(ChatError::Call(CallError::Cancelled)))));
        }
        match Pin::new(&mut this.receiver).poll(cx) {
            Poll::Pending if finish => {
                this.terminal = true;
                Poll::Ready(Ok(None))
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(_)) => {
                this.terminal = true;
                Poll::Ready(Ok(Some(Err(ChatError::Call(CallError::Unavailable)))))
            }
            Poll::Ready(Ok(Err(error))) => {
                this.terminal = true;
                Poll::Ready(Ok(Some(Err(error))))
            }
            Poll::Ready(Ok(Ok(result))) => {
                this.terminal = true;
                Poll::Ready(Ok(Some(restore_chat_turn_result(store, result))))
            }
        }
    }
}

impl Drop for ChatTurnResultBridge {
    fn drop(&mut self) {
        if !self.terminal {
            self.cancel.cancel();
        }
    }
}

struct CancelBridgeOnDrop {
    cancel: CancellationToken,
    finished: bool,
}

impl Drop for CancelBridgeOnDrop {
    fn drop(&mut self) {
        if !self.finished {
            self.cancel.cancel();
        }
    }
}

pub(crate) async fn dispatch_gateway_interaction(
    registry: Arc<Mutex<Registry>>,
    interaction: GatewayInteraction,
    received_at: tokio::time::Instant,
) -> Result<(), CallError> {
    match interaction.kind {
        twilight_model::application::interaction::InteractionType::ApplicationCommand => {
            let result = dispatch_gateway_command(
                Arc::clone(&registry),
                interaction.clone(),
                received_at,
            )
            .await;
            if let Err(error) = &result {
                let (backend, responses) = {
                    let registry = registry.lock().map_err(|_| CallError::Internal)?;
                    (registry.discord_backend(), registry.shared_interaction_responses())
                };
                if let Some(backend) = backend
                    && let Err(acknowledge) = super::discord_api::respond_command_failure(
                        backend,
                        responses,
                        &interaction,
                        received_at,
                    )
                    .await
                {
                    tracing::warn!(?error, ?acknowledge, "could not acknowledge failed Discord command");
                }
            }
            result
        }
        twilight_model::application::interaction::InteractionType::ApplicationCommandAutocomplete => {
            dispatch_gateway_autocomplete(registry, interaction, received_at).await
        }
        _ => Err(CallError::InvalidArgument),
    }
}

async fn dispatch_gateway_command(
    registry: Arc<Mutex<Registry>>,
    interaction: GatewayInteraction,
    received_at: tokio::time::Instant,
) -> Result<(), CallError> {
    let (arguments, route, sender) = {
        let registry = registry.lock().map_err(|_| CallError::Internal)?;
        let bot_admin = interaction
            .author_id()
            .is_some_and(|id| registry.is_bot_admin(id.get()));
        let (arguments, command_id) =
            super::discord_api::command_invocation(&interaction, bot_admin)?;
        let route = registry
            .command_route(arguments.guild, &arguments.root, command_id)
            .map_err(call_error)?;
        let sender = registry.worker(route.provider()).map_err(call_error)?;
        (arguments, route, sender)
    };
    if !route.provider().observe_channel(arguments.channel) {
        return Err(if route.is_live() {
            CallError::LimitExceeded
        } else {
            CallError::Cancelled
        });
    }
    forward_command(&route, sender, |context, done| Job::CommandExecute {
        context,
        interaction,
        received_at,
        arguments,
        done,
    })
    .await?
}

async fn dispatch_gateway_autocomplete(
    registry: Arc<Mutex<Registry>>,
    interaction: GatewayInteraction,
    received_at: tokio::time::Instant,
) -> Result<(), CallError> {
    let (backend, responses, bot_admin) = {
        let registry = registry.lock().map_err(|_| CallError::Internal)?;
        (
            registry.discord_backend().ok_or(CallError::Unavailable)?,
            registry.shared_interaction_responses(),
            interaction
                .author_id()
                .is_some_and(|id| registry.is_bot_admin(id.get())),
        )
    };
    let (arguments, command_id) =
        match super::discord_api::autocomplete_invocation(&interaction, bot_admin) {
            Ok(invocation) => invocation,
            Err(error) => {
                super::discord_api::respond_gateway_autocomplete(
                    backend,
                    responses,
                    &interaction,
                    received_at,
                    wit::nelfie::api::discord_types::ArgumentKind::Text,
                    Vec::new(),
                )
                .await?;
                return Err(error);
            }
        };
    let (route, sender) = {
        let registry = registry.lock().map_err(|_| CallError::Internal)?;
        let route = registry
            .command_route(arguments.guild, &arguments.root, command_id)
            .map_err(call_error);
        match route {
            Ok(route)
                if route
                    .package()
                    .manifest()
                    .command
                    .as_ref()
                    .is_some_and(|command| {
                        command.has_dynamic_autocomplete(&arguments.path, &arguments.focused_name)
                    }) =>
            {
                let sender = registry.worker(route.provider()).map_err(call_error)?;
                (Some(route), Some(sender))
            }
            Ok(_) => (None, None),
            Err(error) => {
                tracing::debug!(
                    ?error,
                    "Discord autocomplete has no active command provider"
                );
                (None, None)
            }
        }
    };
    let choices = if let (Some(route), Some(sender)) = (route, sender) {
        if !route.provider().observe_channel(arguments.channel) {
            Vec::new()
        } else {
            let result = forward_with_timeout(
                &route,
                sender,
                COMMAND_AUTOCOMPLETE_TIMEOUT,
                |context, done| Job::CommandAutocomplete {
                    context,
                    interaction: interaction.clone(),
                    received_at,
                    arguments: arguments.clone(),
                    done,
                },
            )
            .await;
            match result {
                Ok(Ok(choices))
                    if super::discord_api::valid_command_choices(
                        arguments.focused_kind,
                        &choices,
                    )
                    .is_ok() =>
                {
                    choices
                }
                Ok(Ok(_)) => {
                    tracing::warn!(
                        interaction_id = interaction.id.get(),
                        command = %arguments.root,
                        path = ?arguments.path,
                        option = %arguments.focused_name,
                        "Plugin returned invalid Discord autocomplete choices"
                    );
                    Vec::new()
                }
                Ok(Err(error)) | Err(error) => {
                    tracing::warn!(
                        ?error,
                        interaction_id = interaction.id.get(),
                        command = %arguments.root,
                        path = ?arguments.path,
                        option = %arguments.focused_name,
                        "Plugin autocomplete provider failed"
                    );
                    Vec::new()
                }
            }
        }
    } else {
        Vec::new()
    };
    let response = super::discord_api::respond_gateway_autocomplete(
        backend,
        responses,
        &interaction,
        received_at,
        arguments.focused_kind,
        choices,
    )
    .await;
    if let Err(error) = &response {
        tracing::warn!(
            ?error,
            interaction_id = interaction.id.get(),
            guild_id = interaction.guild_id.map(|id| id.get()),
            command = interaction
                .data
                .as_ref()
                .and_then(|data| match data {
                    twilight_model::application::interaction::InteractionData::ApplicationCommand(data) => Some(data.name.as_str()),
                    _ => None,
                }),
            "could not respond to Discord autocomplete"
        );
    }
    response
}

async fn format_message(accessor: &Accessor<State>, draft: Draft) -> Result<Draft, CallError> {
    let (registry, caller) = accessor.with(|mut access| access.data_mut().caller())?;
    let (route, sender) = {
        let registry = registry.lock().map_err(|_| CallError::Internal)?;
        let route = registry
            .route_typed(&caller, FORMAT_MESSAGE)
            .map_err(call_error)?;
        let sender = registry.worker(route.provider()).map_err(call_error)?;
        (route, sender)
    };

    let cancel = CancellationToken::new();
    let mut context = route.provider().clone();
    context.cancel_with(cancel.clone());
    let mut cancel_on_drop = CancelBridgeOnDrop {
        cancel: cancel.clone(),
        finished: false,
    };
    let draft = relay_draft(accessor, &context, &cancel, draft)?;
    let (done, result) = oneshot::channel();
    sender
        .try_send(Job::FormatDraft {
            context,
            draft,
            cancel: cancel.clone(),
            done,
        })
        .map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => CallError::Busy,
            mpsc::error::TrySendError::Closed(_) => CallError::Unavailable,
        })?;
    let draft = tokio::select! {
        biased;
        _ = route.cancelled() => Err(CallError::Cancelled),
        result = tokio::time::timeout(CALL_TIMEOUT, result) => {
            match result {
                Err(_) => Err(CallError::Timeout),
                Ok(Err(_)) => Err(CallError::Unavailable),
                Ok(Ok(result)) => result,
            }
        }
    }?;
    let draft = accessor
        .with(|mut store| restore_draft(&mut store.as_context_mut(), draft))
        .map_err(|_| CallError::LimitExceeded)?;
    if !route.is_live() {
        return Err(CallError::Cancelled);
    }
    cancel_on_drop.finished = true;
    Ok(draft)
}

async fn forward_command<T>(
    route: &Route,
    sender: mpsc::Sender<Job>,
    job: impl FnOnce(CallContext, oneshot::Sender<T>) -> Job,
) -> Result<T, CallError> {
    forward_with_timeout(route, sender, COMMAND_EXECUTION_TIMEOUT, job).await
}

async fn forward<T>(
    route: &Route,
    sender: mpsc::Sender<Job>,
    job: impl FnOnce(CallContext, oneshot::Sender<T>) -> Job,
) -> Result<T, CallError> {
    forward_with_timeout(route, sender, CALL_TIMEOUT, job).await
}

async fn forward_with_timeout<T>(
    route: &Route,
    sender: mpsc::Sender<Job>,
    timeout: Duration,
    job: impl FnOnce(CallContext, oneshot::Sender<T>) -> Job,
) -> Result<T, CallError> {
    let token = CancellationToken::new();
    let mut context = route.provider().clone();
    context.cancel_with(token.clone());
    let _cancel = token.drop_guard();
    let (done, result) = oneshot::channel();
    sender
        .try_send(job(context, done))
        .map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => CallError::Busy,
            mpsc::error::TrySendError::Closed(_) => CallError::Unavailable,
        })?;
    tokio::select! {
        biased;
        _ = route.cancelled() => Err(CallError::Cancelled),
        result = tokio::time::timeout(timeout, result) => {
            let value = result.map_err(|_| CallError::Timeout)?.map_err(|_| CallError::Unavailable)?;
            if !route.is_live() { return Err(CallError::Cancelled); }
            Ok(value)
        }
    }
}

fn platform<T>(
    accessor: &Accessor<State>,
    function: impl FnOnce(&Registry, &CallContext) -> Result<T, AccessError>,
) -> Result<T, CallError> {
    let (registry, context) = accessor.with(|mut access| access.data_mut().caller())?;
    let registry = registry.lock().map_err(|_| CallError::Internal)?;
    function(&registry, &context).map_err(call_error)
}

pub(super) fn plugin_id(identity: &Identity) -> PluginId {
    use std::fmt::Write;
    let mut hash = String::with_capacity(64);
    for byte in identity.sha256() {
        write!(&mut hash, "{byte:02x}").unwrap();
    }
    PluginId {
        id: identity.id().to_owned(),
        version: identity.version().to_string(),
        wasm_sha256: hash,
    }
}

fn dynamic_error(error: AccessError) -> DynamicError {
    match error {
        AccessError::SchemaVersion => DynamicError::SchemaVersion,
        AccessError::InvalidPayload => DynamicError::InvalidPayload,
        AccessError::InvalidResponse => DynamicError::InvalidResponse,
        _ => DynamicError::Call(call_error(error)),
    }
}

fn call_error(error: AccessError) -> CallError {
    match error {
        AccessError::Undeclared => CallError::NotDeclared,
        AccessError::Denied => CallError::PermissionDenied,
        AccessError::NotFound => CallError::NotFound,
        AccessError::Expired => CallError::Cancelled,
        AccessError::Cycle => CallError::Conflict,
        AccessError::InvalidArgument => CallError::InvalidArgument,
        AccessError::InvalidResult => CallError::InvalidResult,
        AccessError::Limit => CallError::LimitExceeded,
        _ => CallError::Internal,
    }
}
