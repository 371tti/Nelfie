use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use twilight_gateway::Event as GatewayEvent;
use twilight_model::application::command::{CommandOptionType, CommandType};
use twilight_model::application::interaction::{
    Interaction as GatewayInteraction, InteractionData, InteractionType,
    application_command::{CommandDataOption, CommandOptionValue},
    modal::ModalInteractionComponent,
};
use twilight_model::channel::message::component::ComponentType;
use twilight_model::gateway::Intents;
use twilight_model::guild::Permissions;
use wasmtime::component::{
    Accessor, FutureConsumer, FutureReader, Linker, Source, StreamConsumer, StreamProducer,
    StreamReader, StreamResult,
};
use wasmtime::{AsContextMut, StoreContextMut};

use super::discord_permissions::{EffectivePermissions, ModerationContext};
use super::execution::{State, wit};
use super::message::{readable_embed, readable_text};
use super::{Access, AccessError, Identity, Package};

use wit::nelfie::api::common::CallError;
use wit::nelfie::api::common::{Binary, File};
use wit::nelfie::api::discord_types::{
    Argument as ApiArgument, ArgumentKind as ApiArgumentKind, ArgumentValue as ApiArgumentValue,
    AttachmentRef, AutocompleteInvocation as ApiAutocompleteInvocation, Channel, ChannelKind,
    CommandChoice as ApiCommandChoice, CommandChoiceValue as ApiCommandChoiceValue,
    CommandDefinition as ApiCommandDefinition, DiscordError, Draft as ApiDraft, EditMessage,
    Embed as ApiEmbed, Emoji, Event as ApiEvent, EventFilter as ApiEventFilter,
    EventKind as ApiEventKind, FormSubmission, FormValue, Guild, Invocation as ApiInvocation,
    Member, MemberProfileImageKind, Message, MessagePage, MessageRef, PageRequest,
    ProfileImageKind, SendMessage, Subscription, ThreadKind, UserProfile, VoiceStateEvent,
    VoiceStateSnapshot,
};

const DISCORD_TIMEOUT: Duration = Duration::from_secs(15);
const COMMAND_SYNC_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_MESSAGE_UPLOAD_BYTES: usize = 16 * 1024 * 1024;
const MAX_MESSAGE_ATTACHMENTS: usize = 10;
pub(crate) const MAX_ATTACHMENT_READ_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_PROFILE_IMAGE_READ_BYTES: usize = 16 * 1024 * 1024;
const MAX_MODERATION_REASON_CHARS: usize = 512;
const MAX_BAN_HISTORY_SECONDS: u32 = 604_800;
const MAX_EVENT_FILTER_CHANNELS: usize = 100;
const EVENT_QUEUE_CAPACITY: usize = 64;
const EVENT_RETRY_DELAY: Duration = Duration::from_millis(250);
const EVENT_RETRY_MAX_DELAY: Duration = Duration::from_secs(30);
const EVENT_RETRY_RESET_AFTER: Duration = Duration::from_secs(60);
const MAX_INTERACTIONS_PER_PLUGIN: usize = 1024;
const MAX_SHARED_INTERACTION_RESPONSES: usize = 32_768;
const INTERACTION_INITIAL_RESPONSE_DEADLINE: Duration = Duration::from_secs(3);
const INTERACTION_TOKEN_LIFETIME: Duration = Duration::from_secs(15 * 60);
const DEFAULT_EMBED_COLOR: u32 = 0x5865f2;

pub(crate) struct UploadFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub(crate) struct GatewayEventSource {
    pub events: broadcast::Receiver<Arc<GatewayEventEnvelope>>,
    pub confirmed_intents: watch::Receiver<Option<Intents>>,
}

pub(crate) struct GatewayEventEnvelope {
    pub event: Arc<GatewayEvent>,
    pub received_at: tokio::time::Instant,
}

struct EventSubscriptionState {
    source: GatewayEventSource,
    bot_id: u64,
    selected_voice_channels: Vec<u64>,
    visible_channels: HashSet<u64>,
}

#[derive(Clone, Default)]
pub(crate) struct SharedInteractionResponses {
    entries: Arc<Mutex<HashMap<String, SharedInteractionResponse>>>,
}

struct SharedInteractionResponse {
    response_state: Arc<Mutex<InteractionResponseState>>,
    initial_deadline: tokio::time::Instant,
    expires_at: tokio::time::Instant,
    command_started: bool,
}

#[derive(Clone)]
pub(crate) struct InteractionStore {
    entries: Arc<Mutex<HashMap<String, Arc<InteractionRecord>>>>,
    responses: SharedInteractionResponses,
}

impl Default for InteractionStore {
    fn default() -> Self {
        Self::new(SharedInteractionResponses::default())
    }
}

impl InteractionStore {
    pub(crate) fn new(responses: SharedInteractionResponses) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            responses,
        }
    }
}

struct InteractionRecord {
    interaction: GatewayInteraction,
    activation: u64,
    initial_deadline: tokio::time::Instant,
    expires_at: tokio::time::Instant,
    response_state: Arc<Mutex<InteractionResponseState>>,
}

#[derive(Clone, Copy, Default)]
enum InteractionResponseState {
    #[default]
    Pending,
    InFlight,
    Failed,
    Message,
    DeferredMessage,
    UpdatedMessage,
    DeferredUpdate,
    Modal,
    Autocomplete,
}

impl InteractionResponseState {
    fn is_acknowledged(self) -> bool {
        matches!(
            self,
            Self::Message
                | Self::DeferredMessage
                | Self::UpdatedMessage
                | Self::DeferredUpdate
                | Self::Modal
                | Self::Autocomplete
        )
    }

    fn is_reserved(self) -> bool {
        !matches!(self, Self::Pending)
    }

    fn has_original_message(self) -> bool {
        matches!(
            self,
            Self::Message | Self::DeferredMessage | Self::UpdatedMessage | Self::DeferredUpdate
        )
    }
}

impl InteractionStore {
    pub(crate) fn insert(
        &self,
        interaction: GatewayInteraction,
        activation: u64,
        received_at: tokio::time::Instant,
    ) -> Result<bool, CallError> {
        if interaction.guild_id.is_none()
            || interaction.channel.is_none()
            || interaction.token.is_empty()
        {
            return Err(CallError::InvalidResult);
        }
        let id = interaction.id.get().to_string();
        let mut entries = self.entries.lock().map_err(|_| CallError::Internal)?;
        let now = tokio::time::Instant::now();
        entries.retain(|_, entry| entry.expires_at > now);
        if let Some(existing) = entries.get(&id) {
            return if existing.activation == activation {
                Ok(false)
            } else {
                Err(CallError::Conflict)
            };
        }
        if entries.len() >= MAX_INTERACTIONS_PER_PLUGIN {
            return Err(CallError::LimitExceeded);
        }
        let (response_state, initial_deadline, expires_at) = {
            let mut responses = self
                .responses
                .entries
                .lock()
                .map_err(|_| CallError::Internal)?;
            responses.retain(|_, response| response.expires_at > now);
            if let Some(response) = responses.get(&id) {
                (
                    response.response_state.clone(),
                    response.initial_deadline,
                    response.expires_at,
                )
            } else {
                if responses.len() >= MAX_SHARED_INTERACTION_RESPONSES {
                    return Err(CallError::LimitExceeded);
                }
                let initial_deadline = received_at + INTERACTION_INITIAL_RESPONSE_DEADLINE;
                let expires_at = received_at + INTERACTION_TOKEN_LIFETIME;
                let response_state = Arc::new(Mutex::new(InteractionResponseState::Pending));
                responses.insert(
                    id.clone(),
                    SharedInteractionResponse {
                        response_state: response_state.clone(),
                        initial_deadline,
                        expires_at,
                        command_started: false,
                    },
                );
                (response_state, initial_deadline, expires_at)
            }
        };
        entries.insert(
            id,
            Arc::new(InteractionRecord {
                interaction,
                activation,
                initial_deadline,
                expires_at,
                response_state,
            }),
        );
        Ok(true)
    }

    pub(crate) fn claim_command_execution(&self, id: &str) -> Result<(), CallError> {
        let mut responses = self
            .responses
            .entries
            .lock()
            .map_err(|_| CallError::Internal)?;
        let now = tokio::time::Instant::now();
        responses.retain(|_, response| response.expires_at > now);
        let response = responses.get_mut(id).ok_or(CallError::Cancelled)?;
        if response.command_started {
            return Err(CallError::Conflict);
        }
        response.command_started = true;
        Ok(())
    }

    fn remove(&self, id: &str, activation: u64) {
        if let Ok(mut entries) = self.entries.lock()
            && entries
                .get(id)
                .is_some_and(|entry| entry.activation == activation)
        {
            entries.remove(id);
        }
    }

    fn get(
        &self,
        id: &str,
        guild: u64,
        activation: u64,
    ) -> Result<Arc<InteractionRecord>, DiscordError> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        let now = tokio::time::Instant::now();
        entries.retain(|_, entry| entry.expires_at > now);
        let entry = entries
            .get(id)
            .cloned()
            .ok_or(DiscordError::InteractionExpired)?;
        if entry.activation != activation
            || entry
                .interaction
                .guild_id
                .is_none_or(|value| value.get() != guild)
        {
            return Err(DiscordError::InteractionExpired);
        }
        Ok(entry)
    }
}

impl InteractionRecord {
    fn begin_initial(&self) -> Result<(), DiscordError> {
        let mut state = self
            .response_state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        if state.is_reserved() {
            return Err(DiscordError::AlreadyResponded);
        }
        if tokio::time::Instant::now() >= self.initial_deadline {
            return Err(DiscordError::InteractionExpired);
        }
        *state = InteractionResponseState::InFlight;
        Ok(())
    }

    fn complete_initial(&self, response: InteractionResponseState) -> Result<(), DiscordError> {
        let mut state = self
            .response_state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        if !matches!(*state, InteractionResponseState::InFlight) {
            return Err(DiscordError::Call(CallError::Conflict));
        }
        *state = response;
        Ok(())
    }

    fn fail_initial(&self) {
        if let Ok(mut state) = self.response_state.lock()
            && matches!(*state, InteractionResponseState::InFlight)
        {
            *state = InteractionResponseState::Failed;
        }
    }

    fn require_acknowledged(&self) -> Result<(), DiscordError> {
        self.response_state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?
            .is_acknowledged()
            .then_some(())
            .ok_or(DiscordError::Call(CallError::Conflict))
    }

    fn require_original_message(&self) -> Result<(), DiscordError> {
        self.response_state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?
            .has_original_message()
            .then_some(())
            .ok_or(DiscordError::Call(CallError::Conflict))
    }
}

pub(crate) struct OutboundMessage {
    pub text: String,
    pub embeds: Vec<wit::nelfie::api::discord_types::Embed>,
    pub attachments: Vec<UploadFile>,
    pub buttons: Vec<Vec<wit::nelfie::api::discord_types::Button>>,
    pub mentions: Option<wit::nelfie::api::discord_types::MentionPolicy>,
    pub reply: Option<u64>,
    pub tts: bool,
    pub poll: Option<wit::nelfie::api::discord_types::Poll>,
    pub stickers: Vec<u64>,
}

pub(crate) struct MessageEdit {
    pub text: Option<String>,
    pub embeds: Option<Vec<wit::nelfie::api::discord_types::Embed>>,
    pub keep_attachments: Option<Vec<u64>>,
    pub add_attachments: Vec<UploadFile>,
    pub buttons: Option<Vec<Vec<wit::nelfie::api::discord_types::Button>>>,
    pub mentions: Option<wit::nelfie::api::discord_types::MentionPolicy>,
    pub suppress_embeds: Option<bool>,
}

pub(crate) enum InteractionAction {
    Autocomplete {
        choices: Vec<wit::nelfie::api::discord_types::CommandChoice>,
    },
    Respond {
        draft: wit::nelfie::api::discord_types::Draft,
        attachments: Vec<UploadFile>,
        ephemeral: bool,
    },
    Defer {
        ephemeral: bool,
    },
    DeferUpdate,
    Update {
        patch: wit::nelfie::api::discord_types::EditMessage,
        attachments: Vec<UploadFile>,
    },
    ModalOpen(wit::nelfie::api::discord_types::Modal),
    OriginalEdit {
        patch: wit::nelfie::api::discord_types::EditMessage,
        attachments: Vec<UploadFile>,
    },
    FollowupSend {
        draft: wit::nelfie::api::discord_types::Draft,
        attachments: Vec<UploadFile>,
        ephemeral: bool,
    },
}

pub(crate) struct InteractionDownload {
    pub length: u64,
    pub mime: Option<String>,
    pub bytes: Vec<u8>,
}

pub trait DiscordBackend: Send + Sync {
    fn gateway_event_source(&self) -> Option<GatewayEventSource> {
        None
    }

    fn voice_backend(&self) -> Option<Arc<dyn super::discord_voice::VoiceBackend>> {
        None
    }

    fn interaction_action<'a>(
        &'a self,
        _interaction: &'a GatewayInteraction,
        _action: InteractionAction,
    ) -> BoxFuture<'a, Result<Option<Message>, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn interaction_attachment<'a>(
        &'a self,
        _interaction: &'a GatewayInteraction,
        _attachment: u64,
    ) -> BoxFuture<'a, Result<InteractionDownload, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn guild_commands<'a>(
        &'a self,
        _guild: u64,
    ) -> BoxFuture<'a, Result<Vec<(u64, String, CommandType)>, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn upsert_guild_command<'a>(
        &'a self,
        _guild: u64,
        _command_id: Option<u64>,
        _root: &'a str,
        _definition: &'a ApiCommandDefinition,
    ) -> BoxFuture<'a, Result<u64, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn delete_guild_command<'a>(
        &'a self,
        _guild: u64,
        _command_id: u64,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn create_plugin_role<'a>(
        &'a self,
        guild: u64,
        plugin_id: &'a str,
    ) -> BoxFuture<'a, Result<u64, DiscordError>>;

    fn plugin_role_permissions<'a>(
        &'a self,
        _guild: u64,
        _role: u64,
    ) -> BoxFuture<'a, Result<Permissions, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn set_plugin_role_permissions<'a>(
        &'a self,
        _guild: u64,
        _role: u64,
        _permissions: Permissions,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn delete_plugin_role<'a>(
        &'a self,
        guild: u64,
        role: u64,
    ) -> BoxFuture<'a, Result<(), DiscordError>>;

    fn current_user_id<'a>(&'a self) -> BoxFuture<'a, Result<u64, DiscordError>>;

    fn guild<'a>(&'a self, guild: u64) -> BoxFuture<'a, Result<Guild, DiscordError>>;

    fn guild_member<'a>(
        &'a self,
        _guild: u64,
        _user: u64,
    ) -> BoxFuture<'a, Result<Member, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn search_guild_members<'a>(
        &'a self,
        _guild: u64,
        _query: &'a str,
        _limit: u16,
    ) -> BoxFuture<'a, Result<Vec<Member>, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn moderation_context<'a>(
        &'a self,
        _guild: u64,
        _plugin_role: u64,
    ) -> BoxFuture<'a, Result<ModerationContext, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn kick_member<'a>(
        &'a self,
        _guild: u64,
        _user: u64,
        _reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn create_ban<'a>(
        &'a self,
        _guild: u64,
        _user: u64,
        _reason: Option<&'a str>,
        _delete_history_seconds: u32,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn delete_ban<'a>(
        &'a self,
        _guild: u64,
        _user: u64,
        _reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn guild_channels<'a>(
        &'a self,
        guild: u64,
        plugin_role: u64,
    ) -> BoxFuture<'a, Result<Vec<Channel>, DiscordError>>;

    fn has_external_stickers<'a>(
        &'a self,
        guild: u64,
        stickers: &'a [u64],
    ) -> BoxFuture<'a, Result<bool, DiscordError>>;

    fn channel_access<'a>(
        &'a self,
        guild: u64,
        plugin_role: u64,
        channel: u64,
    ) -> BoxFuture<'a, Result<ChannelAccess, DiscordError>>;

    fn trigger_typing<'a>(&'a self, _channel: u64) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn message<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        message: u64,
    ) -> BoxFuture<'a, Result<GuildMessage, DiscordError>>;

    fn read_attachment<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        message: u64,
        attachment: u64,
    ) -> BoxFuture<'a, Result<AttachmentDownload, DiscordError>>;

    fn has_external_emoji<'a>(
        &'a self,
        guild: u64,
        emoji: u64,
    ) -> BoxFuture<'a, Result<bool, DiscordError>>;

    fn messages<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        before: Option<u64>,
        limit: u16,
    ) -> BoxFuture<'a, Result<Vec<GuildMessage>, DiscordError>>;

    fn delete_message<'a>(
        &'a self,
        channel: u64,
        message: u64,
    ) -> BoxFuture<'a, Result<(), DiscordError>>;

    fn send_message<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        request: OutboundMessage,
    ) -> BoxFuture<'a, Result<GuildMessage, DiscordError>>;

    fn edit_message<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        message: u64,
        patch: MessageEdit,
    ) -> BoxFuture<'a, Result<GuildMessage, DiscordError>>;

    fn add_reaction<'a>(
        &'a self,
        channel: u64,
        message: u64,
        emoji: Emoji,
    ) -> BoxFuture<'a, Result<(), DiscordError>>;

    fn remove_own_reaction<'a>(
        &'a self,
        channel: u64,
        message: u64,
        emoji: Emoji,
    ) -> BoxFuture<'a, Result<(), DiscordError>>;

    fn create_thread<'a>(
        &'a self,
        _guild: u64,
        _channel: u64,
        _message: Option<u64>,
        _name: &'a str,
        _kind: ThreadKind,
        _result_kind: ChannelKind,
    ) -> BoxFuture<'a, Result<Channel, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn user_profile<'a>(&'a self, _user: u64) -> BoxFuture<'a, Result<UserProfile, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn profile_image<'a>(
        &'a self,
        _user: u64,
        _kind: ProfileImageKind,
    ) -> BoxFuture<'a, Result<ProfileImageDownload, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }

    fn member_profile_image<'a>(
        &'a self,
        _guild: u64,
        _user: u64,
        _kind: MemberProfileImageKind,
    ) -> BoxFuture<'a, Result<ProfileImageDownload, DiscordError>> {
        Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
    }
}

pub(crate) struct ChannelAccess {
    pub channel: Channel,
    pub permissions: EffectivePermissions,
}

impl ChannelAccess {
    fn require(&self, required: Permissions) -> Result<(), DiscordError> {
        if !self.permissions.can_view_channel() {
            return Err(DiscordError::Call(CallError::NotFound));
        }
        if !self.permissions.both_have(required) {
            return Err(DiscordError::Call(CallError::PermissionDenied));
        }
        Ok(())
    }
}

pub(crate) struct GuildMessage {
    pub guild: u64,
    pub message: Message,
    pub reactions: Vec<MessageReaction>,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum ReactionEmoji {
    Unicode(String),
    Custom(u64),
}

pub(crate) struct MessageReaction {
    pub emoji: ReactionEmoji,
    pub count: u64,
    pub me: bool,
}

impl MessageReaction {
    fn matches(&self, emoji: &Emoji) -> bool {
        match (&self.emoji, emoji) {
            (ReactionEmoji::Unicode(existing), Emoji::Unicode(requested)) => existing == requested,
            (ReactionEmoji::Custom(existing), Emoji::Custom(requested)) => existing == requested,
            _ => false,
        }
    }

    fn has_other_users(&self) -> bool {
        self.count > u64::from(self.me)
    }
}

pub(crate) struct AttachmentDownload {
    pub guild: u64,
    pub channel: u64,
    pub message: u64,
    pub attachment: u64,
    pub length: u64,
    pub mime: Option<String>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProfileImageSource {
    User(ProfileImageKind),
    Member(MemberProfileImageKind),
}

pub(crate) struct ProfileImageDownload {
    pub guild: Option<u64>,
    pub user: u64,
    pub source: ProfileImageSource,
    pub mime: String,
    pub length: u64,
    pub bytes: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
struct MessageCursor {
    activation: u64,
    guild: u64,
    plugin: Identity,
    channel: u64,
    before: u64,
}

fn decode_message_cursor(
    raw: &str,
    activation: u64,
    guild: u64,
    plugin: &Identity,
    channel: u64,
) -> Result<u64, CallError> {
    let cursor: MessageCursor =
        serde_json::from_str(raw).map_err(|_| CallError::InvalidArgument)?;
    if cursor.activation != activation
        || cursor.guild != guild
        || &cursor.plugin != plugin
        || cursor.channel != channel
        || cursor.before == 0
    {
        return Err(CallError::InvalidArgument);
    }
    Ok(cursor.before)
}

impl State {
    pub(super) fn discord_call(
        &self,
        scope: &str,
    ) -> Result<
        (
            Arc<dyn DiscordBackend>,
            u64,
            u64,
            Access,
            super::CallContext,
        ),
        DiscordError,
    > {
        let (registry, caller) = self.caller().map_err(DiscordError::Call)?;
        let guild = caller.instance().guild;
        let registry = registry
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        let access = registry
            .authorize_core(&caller, guild, scope)
            .map_err(|error| DiscordError::Call(call_error(error)))?;
        let role = registry
            .role_id(&caller)
            .map_err(|error| DiscordError::Call(call_error(error)))?;
        drop(registry);
        let backend = self
            .discord
            .clone()
            .ok_or(DiscordError::Call(CallError::Unavailable))?;
        Ok((backend, guild, role, access, caller))
    }
}

fn call_error(error: AccessError) -> CallError {
    match error {
        AccessError::Undeclared => CallError::NotDeclared,
        AccessError::Denied => CallError::PermissionDenied,
        AccessError::NotFound => CallError::NotFound,
        AccessError::Expired => CallError::Cancelled,
        AccessError::Cycle => CallError::Conflict,
        AccessError::SchemaVersion => CallError::Unsupported,
        AccessError::InvalidPayload | AccessError::InvalidArgument => CallError::InvalidArgument,
        AccessError::InvalidResponse | AccessError::Internal => CallError::Internal,
        AccessError::InvalidResult => CallError::InvalidResult,
        AccessError::Limit => CallError::LimitExceeded,
    }
}

pub(super) async fn run<T>(
    access: Access,
    call: impl Future<Output = Result<T, DiscordError>>,
) -> Result<T, DiscordError> {
    tokio::select! {
        biased;
        _ = access.cancelled() => Err(DiscordError::Call(CallError::Cancelled)),
        result = timeout(DISCORD_TIMEOUT, call) => {
            result.unwrap_or(Err(DiscordError::Call(CallError::Timeout)))
        }
    }
}

pub(crate) async fn sync_all_guild_commands(
    registry: Arc<Mutex<super::Registry>>,
) -> Result<(), DiscordError> {
    let (guilds, backend, pending_roles) = {
        let registry = registry
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        (
            registry.guilds_for_command_sync(),
            registry
                .discord_backend()
                .ok_or(DiscordError::Call(CallError::Unavailable))?,
            registry.pending_role_cleanup(),
        )
    };
    let mut first_error = None;
    for guild in guilds {
        if let Err(error) = sync_guild_commands(Arc::clone(&registry), guild).await {
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    for (guild, role) in pending_roles {
        match bounded_discord_call(backend.delete_plugin_role(guild, role)).await {
            Ok(()) | Err(DiscordError::Call(CallError::NotFound)) => {
                let result = registry
                    .lock()
                    .map_err(|_| DiscordError::Call(CallError::Internal))
                    .and_then(|mut registry| {
                        registry
                            .finish_role_cleanup(guild, role)
                            .map_err(|_| DiscordError::Call(CallError::Internal))
                    });
                if let Err(error) = result
                    && first_error.is_none()
                {
                    first_error = Some(error);
                }
            }
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

pub(crate) async fn sync_guild_commands(
    registry: Arc<Mutex<super::Registry>>,
    guild: u64,
) -> Result<(), DiscordError> {
    let sync = registry
        .lock()
        .map_err(|_| DiscordError::Call(CallError::Internal))?
        .command_sync_lock();
    let _sync = sync.lock().await;
    let (backend, desired, managed) = {
        let registry = registry
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        (
            registry
                .discord_backend()
                .ok_or(DiscordError::Call(CallError::Unavailable))?,
            registry.active_command_definitions(guild),
            registry.managed_commands(guild),
        )
    };
    let remote = bounded_command_sync_call(backend.guild_commands(guild)).await?;
    let roots: BTreeSet<_> = desired.iter().map(|(root, _)| root.clone()).collect();
    for (root, definition) in desired {
        let existing = remote
            .iter()
            .find(|(_, name, kind)| *kind == CommandType::ChatInput && name == &root);
        let command_id = existing.map(|(id, _, _)| *id);
        let api_definition = definition.api_definition();
        let id = bounded_command_sync_call(backend.upsert_guild_command(
            guild,
            command_id,
            &root,
            &api_definition,
        ))
        .await?;
        if id == 0 {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
        let saved = registry
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?
            .save_command(guild, root.clone(), id, definition);
        if let Err(error) = saved {
            if command_id.is_none()
                && let Err(rollback) =
                    bounded_command_sync_call(backend.delete_guild_command(guild, id)).await
            {
                tracing::error!(
                    ?rollback,
                    guild,
                    command_id = id,
                    "failed to roll back unrecorded Discord command"
                );
            }
            return Err(DiscordError::Call(call_error(error)));
        }
    }
    for (id, root, kind) in remote {
        if kind != CommandType::ChatInput || roots.contains(&root) {
            continue;
        }
        bounded_command_sync_call(backend.delete_guild_command(guild, id)).await?;
    }
    for (_, root) in managed {
        if roots.contains(&root) {
            continue;
        }
        registry
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?
            .remove_command(guild, &root)
            .map_err(|error| DiscordError::Call(call_error(error)))?;
    }
    Ok(())
}

async fn bounded_discord_call<T>(
    call: impl Future<Output = Result<T, DiscordError>>,
) -> Result<T, DiscordError> {
    timeout(DISCORD_TIMEOUT, call)
        .await
        .unwrap_or(Err(DiscordError::Call(CallError::Timeout)))
}

async fn bounded_command_sync_call<T>(
    call: impl Future<Output = Result<T, DiscordError>>,
) -> Result<T, DiscordError> {
    timeout(COMMAND_SYNC_TIMEOUT, call)
        .await
        .unwrap_or(Err(DiscordError::Call(CallError::Timeout)))
}

pub(super) fn add_to_linker(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    linker
        .instance("nelfie:api/discord-guild@0.2.0")?
        .func_wrap_concurrent("get", |accessor: &Accessor<State>, ()| {
            Box::pin(async move { Ok((get_guild(accessor).await,)) })
        })?;
    linker
        .instance("nelfie:api/discord-current-user@0.2.0")?
        .func_wrap_concurrent("get", |accessor: &Accessor<State>, ()| {
            Box::pin(async move { Ok((get_current_user_id(accessor).await,)) })
        })?;
    linker
        .instance("nelfie:api/discord-guild-channels@0.2.0")?
        .func_wrap_concurrent("list", |accessor: &Accessor<State>, ()| {
            Box::pin(async move { Ok((list_channels(accessor).await,)) })
        })?;
    linker
        .instance("nelfie:api/discord-channel@0.2.0")?
        .func_wrap_concurrent("get", |accessor: &Accessor<State>, (channel,): (u64,)| {
            Box::pin(async move { Ok((get_channel(accessor, channel).await,)) })
        })?;
    linker
        .instance("nelfie:api/discord-typing@0.2.0")?
        .func_wrap_concurrent(
            "trigger",
            |accessor: &Accessor<State>, (channel,): (u64,)| {
                Box::pin(async move { Ok((trigger_typing(accessor, channel).await,)) })
            },
        )?;
    let mut message = linker.instance("nelfie:api/discord-message@0.2.0")?;
    message.func_wrap_concurrent(
        "get",
        |accessor: &Accessor<State>, (target,): (MessageRef,)| {
            Box::pin(async move { Ok((get_message(accessor, target).await,)) })
        },
    )?;
    message.func_wrap_concurrent(
        "list",
        |accessor: &Accessor<State>, (channel, page): (u64, PageRequest)| {
            Box::pin(async move { Ok((list_messages(accessor, channel, page).await,)) })
        },
    )?;
    message.func_wrap_concurrent(
        "delete",
        |accessor: &Accessor<State>, (target,): (MessageRef,)| {
            Box::pin(async move { Ok((delete_message(accessor, target).await,)) })
        },
    )?;
    message.func_wrap_concurrent(
        "send",
        |accessor: &Accessor<State>, (channel, request): (u64, SendMessage)| {
            Box::pin(async move { Ok((send_message(accessor, channel, request).await,)) })
        },
    )?;
    message.func_wrap_concurrent(
        "edit",
        |accessor: &Accessor<State>, (target, patch): (MessageRef, EditMessage)| {
            Box::pin(async move { Ok((edit_message(accessor, target, patch).await,)) })
        },
    )?;
    linker
        .instance("nelfie:api/discord-attachment@0.2.0")?
        .func_wrap_concurrent(
            "read",
            |accessor: &Accessor<State>, (target,): (AttachmentRef,)| {
                Box::pin(async move { Ok((read_attachment(accessor, target).await,)) })
            },
        )?;
    let mut reaction = linker.instance("nelfie:api/discord-reaction@0.2.0")?;
    reaction.func_wrap_concurrent(
        "add",
        |accessor: &Accessor<State>, (target, emoji): (MessageRef, Emoji)| {
            Box::pin(async move { Ok((add_reaction(accessor, target, emoji).await,)) })
        },
    )?;
    reaction.func_wrap_concurrent(
        "remove-own",
        |accessor: &Accessor<State>, (target, emoji): (MessageRef, Emoji)| {
            Box::pin(async move { Ok((remove_own_reaction(accessor, target, emoji).await,)) })
        },
    )?;
    linker
        .instance("nelfie:api/discord-thread@0.2.0")?
        .func_wrap_concurrent(
            "create",
            |accessor: &Accessor<State>,
             (parent, message, name, kind): (u64, Option<u64>, String, ThreadKind)| {
                Box::pin(async move {
                    Ok((create_thread(accessor, parent, message, name, kind).await,))
                })
            },
        )?;
    let mut profile = linker.instance("nelfie:api/discord-user-profile@0.2.0")?;
    profile.func_wrap_concurrent("get", |accessor: &Accessor<State>, (user,): (u64,)| {
        Box::pin(async move { Ok((get_user_profile(accessor, user).await,)) })
    })?;
    profile.func_wrap_concurrent(
        "image-read",
        |accessor: &Accessor<State>, (user, kind): (u64, ProfileImageKind)| {
            Box::pin(async move { Ok((read_profile_image(accessor, user, kind).await,)) })
        },
    )?;
    let mut member = linker.instance("nelfie:api/discord-member@0.2.0")?;
    member.func_wrap_concurrent("get", |accessor: &Accessor<State>, (user,): (u64,)| {
        Box::pin(async move { Ok((get_member(accessor, user).await,)) })
    })?;
    member.func_wrap_concurrent(
        "profile-image-read",
        |accessor: &Accessor<State>, (user, kind): (u64, MemberProfileImageKind)| {
            Box::pin(async move { Ok((read_member_profile_image(accessor, user, kind).await,)) })
        },
    )?;
    member.func_wrap_concurrent(
        "kick",
        |accessor: &Accessor<State>, (user, reason): (u64, Option<String>)| {
            Box::pin(async move { Ok((kick_member(accessor, user, reason).await,)) })
        },
    )?;
    linker
        .instance("nelfie:api/discord-guild-member@0.2.0")?
        .func_wrap_concurrent(
            "search",
            |accessor: &Accessor<State>, (query, limit): (String, u16)| {
                Box::pin(async move { Ok((search_guild_members(accessor, query, limit).await,)) })
            },
        )?;
    let mut ban = linker.instance("nelfie:api/discord-ban@0.2.0")?;
    ban.func_wrap_concurrent(
        "create",
        |accessor: &Accessor<State>, (user, reason, seconds): (u64, Option<String>, u32)| {
            Box::pin(async move { Ok((create_ban(accessor, user, reason, seconds).await,)) })
        },
    )?;
    ban.func_wrap_concurrent(
        "delete",
        |accessor: &Accessor<State>, (user, reason): (u64, Option<String>)| {
            Box::pin(async move { Ok((delete_ban(accessor, user, reason).await,)) })
        },
    )?;
    linker
        .instance("nelfie:api/discord-event@0.2.0")?
        .func_wrap_concurrent(
            "subscribe",
            |accessor: &Accessor<State>, (filter,): (ApiEventFilter,)| {
                Box::pin(async move { Ok((subscribe_events(accessor, filter).await,)) })
            },
        )?;
    let mut interaction = linker.instance("nelfie:api/discord-interaction@0.2.0")?;
    interaction.func_wrap_concurrent(
        "respond",
        |accessor: &Accessor<State>,
         (id, draft, ephemeral): (String, wit::nelfie::api::discord_types::Draft, bool)| {
            Box::pin(
                async move { Ok((interaction_respond(accessor, id, draft, ephemeral).await,)) },
            )
        },
    )?;
    interaction.func_wrap_concurrent(
        "defer",
        |accessor: &Accessor<State>, (id, ephemeral): (String, bool)| {
            Box::pin(async move { Ok((interaction_defer(accessor, id, ephemeral).await,)) })
        },
    )?;
    interaction.func_wrap_concurrent(
        "update",
        |accessor: &Accessor<State>, (id, patch): (String, EditMessage)| {
            Box::pin(async move { Ok((interaction_update(accessor, id, patch).await,)) })
        },
    )?;
    interaction.func_wrap_concurrent(
        "modal-open",
        |accessor: &Accessor<State>,
         (id, form): (String, wit::nelfie::api::discord_types::Modal)| {
            Box::pin(async move { Ok((interaction_modal_open(accessor, id, form).await,)) })
        },
    )?;
    interaction.func_wrap_concurrent(
        "original-edit",
        |accessor: &Accessor<State>, (id, patch): (String, EditMessage)| {
            Box::pin(async move { Ok((interaction_original_edit(accessor, id, patch).await,)) })
        },
    )?;
    interaction.func_wrap_concurrent(
        "followup-send",
        |accessor: &Accessor<State>,
         (id, draft, ephemeral): (String, wit::nelfie::api::discord_types::Draft, bool)| {
            Box::pin(async move {
                Ok((interaction_followup_send(accessor, id, draft, ephemeral).await,))
            })
        },
    )?;
    linker
        .instance("nelfie:api/discord-interaction-attachment@0.2.0")?
        .func_wrap_concurrent(
            "read",
            |accessor: &Accessor<State>, (id, attachment): (String, u64)| {
                Box::pin(async move {
                    Ok((interaction_read_attachment(accessor, id, attachment).await,))
                })
            },
        )?;
    super::voice_api::add_to_linker(linker)?;
    Ok(())
}

async fn subscribe_events(
    accessor: &Accessor<State>,
    filter: ApiEventFilter,
) -> Result<Subscription, DiscordError> {
    let (backend, guild_id, plugin_role, access, caller) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.event.subscribe")
    })?;
    let (interactions, activation) =
        accessor.with(|mut store| (store.data_mut().interactions.clone(), caller.activation()));
    let observed_channels = access.subscribe_channels();
    if filter.kinds.is_empty()
        || filter.channels.len() > MAX_EVENT_FILTER_CHANNELS
        || filter.channels.contains(&0)
    {
        return Err(DiscordError::Call(
            if filter.channels.len() > MAX_EVENT_FILTER_CHANNELS {
                CallError::LimitExceeded
            } else {
                CallError::InvalidArgument
            },
        ));
    }
    let selected_channels: HashSet<_> = filter.channels.iter().copied().collect();
    if selected_channels.len() != filter.channels.len() {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }

    let channels = (!selected_channels.is_empty()).then_some(selected_channels);
    let state = prepare_event_subscription(
        &backend,
        &access,
        guild_id,
        plugin_role,
        &filter.kinds,
        channels.as_ref(),
    )
    .await?;
    let cancel = CancellationToken::new();
    let (sender, receiver) = mpsc::channel(EVENT_QUEUE_CAPACITY);
    let (done_sender, done_receiver) = oneshot::channel();
    let done_cancel = cancel.clone();
    let worker_cancel = cancel.clone();
    let completion_access = access.clone();
    let kinds = filter.kinds;
    let subscription = accessor
        .with(|mut store| {
            let done = FutureReader::new(
                store.as_context_mut(),
                event_completion(done_receiver, completion_access, done_cancel),
            )?;
            let events =
                StreamReader::new(store.as_context_mut(), EventProducer { receiver, cancel })?;
            Ok::<_, wasmtime::Error>(Subscription { events, done })
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))?;
    tokio::spawn(async move {
        event_subscription_worker(
            backend,
            guild_id,
            plugin_role,
            access,
            state,
            interactions,
            activation,
            kinds,
            channels,
            observed_channels,
            sender,
            worker_cancel,
            done_sender,
        )
        .await;
    });
    accessor.with(|mut store| store.data_mut().signal_lifecycle_ready());
    Ok(subscription)
}

async fn prepare_event_subscription(
    backend: &Arc<dyn DiscordBackend>,
    access: &Access,
    guild: u64,
    plugin_role: u64,
    kinds: &[ApiEventKind],
    channels: Option<&HashSet<u64>>,
) -> Result<EventSubscriptionState, DiscordError> {
    let source = backend
        .gateway_event_source()
        .ok_or(DiscordError::Call(CallError::Unavailable))?;
    let required_intents = event_intents(kinds);
    match *source.confirmed_intents.borrow() {
        Some(intents) if intents.contains(required_intents) => {}
        Some(_) => return Err(DiscordError::Call(CallError::Unsupported)),
        None => return Err(DiscordError::Call(CallError::Unavailable)),
    }

    let guild_channels = run(access.clone(), backend.guild_channels(guild, plugin_role)).await?;
    if guild_channels.iter().any(|channel| channel.guild != guild) {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    let mut visible_channels: HashSet<_> =
        guild_channels.iter().map(|channel| channel.id).collect();
    let mut selected_voice_channels: Vec<_> = guild_channels
        .iter()
        .filter(|channel| {
            matches!(channel.kind, ChannelKind::Voice | ChannelKind::Stage)
                && channels.is_none_or(|selected| selected.contains(&channel.id))
        })
        .map(|channel| channel.id)
        .collect();
    for &channel in channels.into_iter().flatten() {
        if !visible_channels.contains(&channel) {
            let visible = ensure_guild_channel(
                backend,
                access,
                guild,
                plugin_role,
                channel,
                Permissions::VIEW_CHANNEL,
            )
            .await?;
            visible_channels.insert(visible.channel.id);
            if matches!(
                visible.channel.kind,
                ChannelKind::Voice | ChannelKind::Stage
            ) {
                selected_voice_channels.push(visible.channel.id);
            }
        }
    }
    selected_voice_channels.sort_unstable();
    selected_voice_channels.dedup();
    let bot_id = run(access.clone(), backend.current_user_id()).await?;
    Ok(EventSubscriptionState {
        source,
        bot_id,
        selected_voice_channels,
        visible_channels,
    })
}

fn event_intents(kinds: &[ApiEventKind]) -> Intents {
    let mut required = Intents::GUILDS;
    if kinds.iter().any(|kind| {
        matches!(
            kind,
            ApiEventKind::MessageCreated
                | ApiEventKind::MessageEdited
                | ApiEventKind::MessageDeleted
        )
    }) {
        required |= Intents::GUILD_MESSAGES;
    }
    if kinds
        .iter()
        .any(|kind| matches!(kind, ApiEventKind::ReactionAdded))
    {
        required |= Intents::GUILD_MESSAGE_REACTIONS;
    }
    if kinds
        .iter()
        .any(|kind| matches!(kind, ApiEventKind::VoiceStateChanged))
    {
        required |= Intents::GUILD_VOICE_STATES;
    }
    required
}

async fn authorized_event_channels(
    backend: &Arc<dyn DiscordBackend>,
    access: &Access,
    guild: u64,
    plugin_role: u64,
    selected: Option<&HashSet<u64>>,
    candidates: &[u64],
    allow_lookup: bool,
    visible_channels: &mut HashSet<u64>,
    checked_channels: &mut HashSet<u64>,
) -> Result<HashSet<u64>, DiscordError> {
    let mut authorized = HashSet::new();
    for channel in candidates.iter().copied().collect::<HashSet<_>>() {
        if selected.is_some_and(|selected| !selected.contains(&channel)) {
            continue;
        }
        if visible_channels.contains(&channel) {
            authorized.insert(channel);
            continue;
        }
        if !allow_lookup || !checked_channels.insert(channel) {
            continue;
        }
        match ensure_guild_channel(
            backend,
            access,
            guild,
            plugin_role,
            channel,
            Permissions::VIEW_CHANNEL,
        )
        .await
        {
            Ok(visible) => {
                visible_channels.insert(visible.channel.id);
                authorized.insert(visible.channel.id);
            }
            Err(DiscordError::Call(CallError::NotFound | CallError::PermissionDenied)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(authorized)
}

struct EventProducer {
    receiver: mpsc::Receiver<ApiEvent>,
    cancel: CancellationToken,
}

impl StreamProducer<State> for EventProducer {
    type Item = ApiEvent;
    type Buffer = wasmtime::component::VecBuffer<ApiEvent>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, State>,
        mut destination: wasmtime::component::Destination<'a, Self::Item, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let capacity = destination.remaining(&mut store).unwrap_or(1).clamp(1, 64);
        let mut batch = Vec::with_capacity(capacity);
        let mut closed = false;
        for _ in 0..capacity {
            match Pin::new(&mut self.receiver).poll_recv(cx) {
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
        let done = closed && batch.is_empty();
        destination.set_buffer(wasmtime::component::VecBuffer::from(batch));
        if done {
            Poll::Ready(Ok(StreamResult::Dropped))
        } else {
            Poll::Ready(Ok(StreamResult::Completed))
        }
    }
}

impl Drop for EventProducer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn event_completion(
    receiver: oneshot::Receiver<Result<(), DiscordError>>,
    access: Access,
    cancel: CancellationToken,
) -> impl Future<Output = wasmtime::Result<Result<(), DiscordError>>> + Send + 'static {
    async move {
        let _cancel = CancelOnDrop(cancel.clone());
        let result = tokio::select! {
            biased;
            _ = access.cancelled() => Err(DiscordError::Call(CallError::Cancelled)),
            result = receiver => result.unwrap_or(Err(DiscordError::Call(CallError::Unavailable))),
        };
        wasmtime::error::Ok(result)
    }
}

async fn refresh_observed_channels(
    backend: &Arc<dyn DiscordBackend>,
    access: &Access,
    guild: u64,
    plugin_role: u64,
    selected: Option<&HashSet<u64>>,
    observed: &BTreeSet<u64>,
    visible: &mut HashSet<u64>,
    checked: &mut HashSet<u64>,
    voice_channels: &mut Vec<u64>,
) -> Result<(), DiscordError> {
    for &channel in observed {
        if visible.contains(&channel)
            || selected.is_some_and(|selected| !selected.contains(&channel))
        {
            continue;
        }
        checked.insert(channel);
        match ensure_guild_channel(
            backend,
            access,
            guild,
            plugin_role,
            channel,
            Permissions::VIEW_CHANNEL,
        )
        .await
        {
            Ok(access) => {
                visible.insert(channel);
                if matches!(access.channel.kind, ChannelKind::Voice | ChannelKind::Stage) {
                    voice_channels.push(channel);
                }
            }
            Err(DiscordError::Call(CallError::NotFound | CallError::PermissionDenied)) => {}
            Err(error) => return Err(error),
        }
    }
    voice_channels.sort_unstable();
    voice_channels.dedup();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn event_subscription_worker(
    backend: Arc<dyn DiscordBackend>,
    guild: u64,
    plugin_role: u64,
    access: Access,
    initial_state: EventSubscriptionState,
    interactions: InteractionStore,
    activation: u64,
    kinds: Vec<ApiEventKind>,
    channels: Option<HashSet<u64>>,
    observed_channels: watch::Receiver<BTreeSet<u64>>,
    sender: mpsc::Sender<ApiEvent>,
    cancel: CancellationToken,
    done: oneshot::Sender<Result<(), DiscordError>>,
) {
    let mut next_state = Some(initial_state);
    let mut retry_delay = EVENT_RETRY_DELAY;
    let result = loop {
        let state = match next_state.take() {
            Some(state) => state,
            None => {
                tokio::select! {
                    _ = cancel.cancelled() => break Ok(()),
                    _ = access.cancelled() => break Err(DiscordError::Call(CallError::Cancelled)),
                    _ = tokio::time::sleep(retry_delay) => {}
                }
                match prepare_event_subscription(
                    &backend,
                    &access,
                    guild,
                    plugin_role,
                    &kinds,
                    channels.as_ref(),
                )
                .await
                {
                    Ok(state) => state,
                    Err(error) if retryable_event_error(&error) => {
                        tracing::debug!(
                            ?error,
                            guild,
                            "Discord event subscription is unavailable; retrying"
                        );
                        retry_delay = event_retry_delay(&error, retry_delay);
                        continue;
                    }
                    Err(error) => break Err(error),
                }
            }
        };
        let started = tokio::time::Instant::now();
        let result = event_subscription_session(
            Arc::clone(&backend),
            guild,
            plugin_role,
            state.bot_id,
            access.clone(),
            state.source,
            interactions.clone(),
            activation,
            kinds.clone(),
            channels.clone(),
            observed_channels.clone(),
            state.selected_voice_channels,
            state.visible_channels,
            sender.clone(),
            cancel.clone(),
        )
        .await;
        match &result {
            Err(error) if retryable_event_error(error) => {
                if started.elapsed() >= EVENT_RETRY_RESET_AFTER {
                    retry_delay = EVENT_RETRY_DELAY;
                }
                tracing::debug!(?error, guild, "Discord event subscription ended; retrying");
                retry_delay = event_retry_delay(error, retry_delay);
                next_state = None;
            }
            _ => break result,
        }
    };
    let _ = done.send(result);
}

fn retryable_event_error(error: &DiscordError) -> bool {
    match error {
        DiscordError::Call(CallError::Unavailable | CallError::Busy | CallError::Timeout) => true,
        DiscordError::Upstream(error) => {
            error.status == 408 || error.status == 429 || error.status >= 500
        }
        _ => false,
    }
}

fn event_retry_delay(error: &DiscordError, fallback: Duration) -> Duration {
    match error {
        DiscordError::Upstream(error) if error.status == 429 => error
            .retry_after_ms
            .map(Duration::from_millis)
            .map_or(fallback, |retry_after| {
                retry_after.clamp(EVENT_RETRY_DELAY, EVENT_RETRY_MAX_DELAY)
            }),
        _ => next_event_retry_delay(fallback),
    }
}

fn next_event_retry_delay(delay: Duration) -> Duration {
    delay.saturating_mul(2).min(EVENT_RETRY_MAX_DELAY)
}

async fn event_subscription_session(
    backend: Arc<dyn DiscordBackend>,
    guild: u64,
    plugin_role: u64,
    bot_id: u64,
    access: Access,
    mut source: GatewayEventSource,
    interactions: InteractionStore,
    activation: u64,
    kinds: Vec<ApiEventKind>,
    channels: Option<HashSet<u64>>,
    mut observed_channels: watch::Receiver<BTreeSet<u64>>,
    selected_voice_channels: Vec<u64>,
    mut visible_channels: HashSet<u64>,
    sender: mpsc::Sender<ApiEvent>,
    cancel: CancellationToken,
) -> Result<(), DiscordError> {
    let required_intents = event_intents(&kinds);
    let mut selected_voice_channels = selected_voice_channels;
    let initially_observed = observed_channels.borrow_and_update().clone();
    let mut checked_channels = visible_channels.clone();
    if let Err(error) = refresh_observed_channels(
        &backend,
        &access,
        guild,
        plugin_role,
        channels.as_ref(),
        &initially_observed,
        &mut visible_channels,
        &mut checked_channels,
        &mut selected_voice_channels,
    )
    .await
    {
        return Err(error);
    }
    let mut voice_states = HashMap::new();
    if kinds.contains(&ApiEventKind::VoiceStateChanged)
        && let Some(voice) = backend.voice_backend()
    {
        for &channel in &selected_voice_channels {
            if let Ok(states) = voice.state_list(guild, channel) {
                for state in states {
                    voice_states.insert(
                        state.user,
                        VoiceStateSnapshot {
                            channel: state.channel,
                            muted: state.muted,
                            deafened: state.deafened,
                        },
                    );
                }
            }
        }
    }
    let mut seen_channels = initially_observed;
    let result = loop {
        let event = tokio::select! {
            biased;
            _ = cancel.cancelled() => break Ok(()),
            _ = access.cancelled() => break Err(DiscordError::Call(CallError::Cancelled)),
            changed = source.confirmed_intents.changed() => {
                if changed.is_err()
                    || !source.confirmed_intents.borrow().is_some_and(|intents| intents.contains(required_intents))
                {
                    break Err(DiscordError::Call(CallError::Unavailable));
                }
                continue;
            }
            changed = observed_channels.changed() => {
                if changed.is_err() {
                    break Err(DiscordError::Call(CallError::Cancelled));
                }
                let observed = observed_channels.borrow_and_update().clone();
                let added = observed.difference(&seen_channels).copied().collect::<BTreeSet<_>>();
                seen_channels = observed;
                if let Err(error) = refresh_observed_channels(
                    &backend,
                    &access,
                    guild,
                    plugin_role,
                    channels.as_ref(),
                    &added,
                    &mut visible_channels,
                    &mut checked_channels,
                    &mut selected_voice_channels,
                ).await {
                    break Err(error);
                }
                for channel in added {
                    if visible_channels.contains(&channel)
                        && selected_voice_channels.contains(&channel)
                        && kinds.contains(&ApiEventKind::VoiceStateChanged)
                        && let Some(voice) = backend.voice_backend()
                        && let Ok(states) = voice.state_list(guild, channel)
                    {
                        for state in states {
                            voice_states.insert(state.user, VoiceStateSnapshot {
                                channel: state.channel,
                                muted: state.muted,
                                deafened: state.deafened,
                            });
                        }
                    }
                }
                continue;
            }
            event = source.events.recv() => event,
        };

        let event = match event {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_))
            | Err(broadcast::error::RecvError::Closed) => {
                break Err(DiscordError::Call(CallError::Unavailable));
            }
        };
        let received_at = event.received_at;
        let event = &event.event;
        if matches!(
            event.as_ref(),
            GatewayEvent::GatewayClose(_)
                | GatewayEvent::GatewayInvalidateSession(_)
                | GatewayEvent::GatewayReconnect
        ) {
            break Err(DiscordError::Call(CallError::Unavailable));
        }
        if permission_update_invalidates(&event, guild, bot_id) {
            break Err(DiscordError::Call(CallError::Unavailable));
        }
        if matches!(event.as_ref(), GatewayEvent::VoiceStateUpdate(_))
            && !kinds.contains(&ApiEventKind::VoiceStateChanged)
        {
            continue;
        }
        let Some((kind, mut value, event_channels)) = api_event(&event, guild, &mut voice_states)
        else {
            continue;
        };
        if !kinds.contains(&kind) {
            continue;
        }
        if event_channels.is_empty() {
            continue;
        }
        let authorized_channels = match authorized_event_channels(
            &backend,
            &access,
            guild,
            plugin_role,
            channels.as_ref(),
            &event_channels,
            kind != ApiEventKind::ChannelDeleted,
            &mut visible_channels,
            &mut checked_channels,
        )
        .await
        {
            Ok(authorized) => authorized,
            Err(error) => break Err(error),
        };
        if authorized_channels.is_empty() {
            continue;
        }
        if let ApiEvent::VoiceStateChanged(voice) = &mut value {
            if voice
                .previous
                .as_ref()
                .and_then(|state| state.channel)
                .is_some_and(|channel| !authorized_channels.contains(&channel))
                && let Some(previous) = &mut voice.previous
            {
                previous.channel = None;
            }
            if voice
                .current
                .channel
                .is_some_and(|channel| !authorized_channels.contains(&channel))
            {
                voice.current.channel = None;
            }
        }

        let stored_interaction = if matches!(
            kind,
            ApiEventKind::ButtonInvoked | ApiEventKind::ModalSubmitted
        ) && let GatewayEvent::InteractionCreate(interaction) =
            event.as_ref()
        {
            match interactions.insert(interaction.0.clone(), activation, received_at) {
                Ok(true) => Some(interaction.0.id.get().to_string()),
                Ok(false) => None,
                Err(error) => break Err(DiscordError::Call(error)),
            }
        } else {
            None
        };
        let channel_deleted = kind == ApiEventKind::ChannelDeleted;
        match sender.try_send(value) {
            Ok(()) => {
                if channel_deleted {
                    for channel in &event_channels {
                        visible_channels.remove(channel);
                        checked_channels.remove(channel);
                        voice_states.retain(|_, state| state.channel != Some(*channel));
                    }
                    // Deleting a category can change inherited permissions on
                    // child channels, so future events must recheck their target.
                    visible_channels.clear();
                    checked_channels.clear();
                }
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                if let Some(id) = stored_interaction {
                    interactions.remove(&id, activation);
                }
                break Ok(());
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                if let Some(id) = stored_interaction {
                    interactions.remove(&id, activation);
                }
                break Err(DiscordError::Call(CallError::Unavailable));
            }
        }
    };
    result
}

fn permission_update_invalidates(event: &GatewayEvent, guild: u64, bot: u64) -> bool {
    if !event.guild_id().is_some_and(|id| id.get() == guild) {
        return false;
    }
    match event {
        GatewayEvent::ChannelUpdate(_)
        | GatewayEvent::RoleDelete(_)
        | GatewayEvent::RoleUpdate(_) => true,
        GatewayEvent::MemberUpdate(member) => member.user.id.get() == bot,
        GatewayEvent::MemberRemove(member) => member.user.id.get() == bot,
        _ => false,
    }
}

fn api_event(
    event: &GatewayEvent,
    guild: u64,
    voice_states: &mut HashMap<u64, VoiceStateSnapshot>,
) -> Option<(ApiEventKind, ApiEvent, Vec<u64>)> {
    match event {
        GatewayEvent::MessageCreate(message) if message.message.guild_id?.get() == guild => {
            let reference = MessageRef {
                channel: message.message.channel_id.get(),
                message: message.message.id.get(),
            };
            Some((
                ApiEventKind::MessageCreated,
                ApiEvent::MessageCreated(reference),
                vec![reference.channel],
            ))
        }
        GatewayEvent::MessageUpdate(message) if message.0.guild_id?.get() == guild => {
            let reference = MessageRef {
                channel: message.0.channel_id.get(),
                message: message.0.id.get(),
            };
            Some((
                ApiEventKind::MessageEdited,
                ApiEvent::MessageEdited(reference),
                vec![reference.channel],
            ))
        }
        GatewayEvent::MessageDelete(message) if message.guild_id?.get() == guild => {
            let reference = MessageRef {
                channel: message.channel_id.get(),
                message: message.id.get(),
            };
            Some((
                ApiEventKind::MessageDeleted,
                ApiEvent::MessageDeleted(reference),
                vec![reference.channel],
            ))
        }
        GatewayEvent::ChannelDelete(channel) if channel.0.guild_id?.get() == guild => {
            let deleted = wit::nelfie::api::discord_types::ChannelDeletedEvent {
                guild,
                channel: channel.0.id.get(),
            };
            Some((
                ApiEventKind::ChannelDeleted,
                ApiEvent::ChannelDeleted(deleted),
                vec![channel.0.id.get()],
            ))
        }
        GatewayEvent::ThreadDelete(thread) if thread.guild_id.get() == guild => {
            let deleted = wit::nelfie::api::discord_types::ChannelDeletedEvent {
                guild,
                channel: thread.id.get(),
            };
            Some((
                ApiEventKind::ChannelDeleted,
                ApiEvent::ChannelDeleted(deleted),
                vec![thread.id.get()],
            ))
        }
        GatewayEvent::ReactionAdd(reaction) if reaction.guild_id?.get() == guild => {
            let user_name = reaction
                .member
                .as_ref()
                .map(|member| member.user.name.clone())
                .unwrap_or_else(|| reaction.user_id.get().to_string());
            let display_name = reaction.member.as_ref().map_or_else(
                || reaction.user_id.get().to_string(),
                |member| {
                    member
                        .nick
                        .as_deref()
                        .or(member.user.global_name.as_deref())
                        .unwrap_or(&member.user.name)
                        .to_owned()
                },
            );
            let value = wit::nelfie::api::discord_types::ReactionEvent {
                channel: reaction.channel_id.get(),
                message: reaction.message_id.get(),
                user: reaction.user_id.get(),
                user_name,
                display_name,
                emoji: format!("{:?}", reaction.emoji),
            };
            Some((
                ApiEventKind::ReactionAdded,
                ApiEvent::ReactionAdded(value),
                vec![reaction.channel_id.get()],
            ))
        }
        GatewayEvent::InteractionCreate(interaction) => {
            let interaction = &interaction.0;
            let event_guild = interaction.guild_id?.get();
            if event_guild != guild {
                return None;
            }
            match (&interaction.kind, interaction.data.as_ref()?) {
                (InteractionType::MessageComponent, InteractionData::MessageComponent(data))
                    if data.component_type == ComponentType::Button =>
                {
                    let message = interaction.message.as_ref()?;
                    let channel = message.channel_id.get();
                    let user = interaction.author_id()?.get();
                    let id = interaction.id.get().to_string();
                    let reference = MessageRef {
                        channel,
                        message: message.id.get(),
                    };
                    Some((
                        ApiEventKind::ButtonInvoked,
                        ApiEvent::ButtonInvoked(
                            wit::nelfie::api::discord_types::ComponentInvocation {
                                id,
                                user,
                                message: reference,
                                custom_id: data.custom_id.clone(),
                            },
                        ),
                        vec![channel],
                    ))
                }
                (InteractionType::ModalSubmit, InteractionData::ModalSubmit(data)) => {
                    let channel = interaction.channel.as_ref()?.id.get();
                    let user = interaction.author_id()?.get();
                    let mut values = Vec::new();
                    modal_text_values(&data.components, &mut values);
                    Some((
                        ApiEventKind::ModalSubmitted,
                        ApiEvent::ModalSubmitted(FormSubmission {
                            id: interaction.id.get().to_string(),
                            guild: event_guild,
                            channel,
                            user,
                            custom_id: data.custom_id.clone(),
                            values,
                        }),
                        vec![channel],
                    ))
                }
                _ => None,
            }
        }
        GatewayEvent::VoiceStateUpdate(state) if state.0.guild_id?.get() == guild => {
            let user = state.0.user_id.get();
            let current = VoiceStateSnapshot {
                channel: state.0.channel_id.map(|id| id.get()),
                muted: state.0.mute || state.0.self_mute,
                deafened: state.0.deaf || state.0.self_deaf,
            };
            let previous = if current.channel.is_some() {
                voice_states.insert(user, current.clone())
            } else {
                voice_states.remove(&user)
            };
            let member = state.0.member.as_ref();
            let display_name = member.map_or_else(
                || user.to_string(),
                |member| {
                    member
                        .nick
                        .as_deref()
                        .or(member.user.global_name.as_deref())
                        .unwrap_or(&member.user.name)
                        .to_owned()
                },
            );
            let voice = VoiceStateEvent {
                user,
                display_name,
                bot: member.map(|member| member.user.bot),
                previous,
                current,
            };
            let mut channels = Vec::with_capacity(2);
            for channel in voice
                .previous
                .as_ref()
                .and_then(|state| state.channel)
                .into_iter()
                .chain(voice.current.channel)
            {
                if !channels.contains(&channel) {
                    channels.push(channel);
                }
            }
            Some((
                ApiEventKind::VoiceStateChanged,
                ApiEvent::VoiceStateChanged(voice),
                channels,
            ))
        }
        _ => None,
    }
}

fn modal_text_values(components: &[ModalInteractionComponent], values: &mut Vec<FormValue>) {
    for component in components {
        match component {
            ModalInteractionComponent::TextInput(input) => values.push(FormValue {
                id: input.custom_id.clone(),
                value: input.value.clone(),
            }),
            ModalInteractionComponent::ActionRow(row) => modal_text_values(&row.components, values),
            ModalInteractionComponent::Label(label) => {
                modal_text_values(std::slice::from_ref(label.component.as_ref()), values);
            }
            _ => {}
        }
    }
}

async fn get_guild(accessor: &Accessor<State>) -> Result<Guild, DiscordError> {
    let (backend, guild_id, _, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.guild.get"))?;
    let guild = run(access, backend.guild(guild_id)).await?;
    if guild.id != guild_id {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(guild)
}

async fn get_current_user_id(accessor: &Accessor<State>) -> Result<u64, DiscordError> {
    let (backend, _, _, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.current-user.get")
    })?;
    run(access, backend.current_user_id()).await
}

async fn list_channels(accessor: &Accessor<State>) -> Result<Vec<Channel>, DiscordError> {
    let (backend, guild_id, plugin_role, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.guild.channels.list")
    })?;
    let mut channels = run(
        access.clone(),
        backend.guild_channels(guild_id, plugin_role),
    )
    .await?;
    if channels.iter().any(|channel| channel.guild != guild_id) {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    for channel in &channels {
        if !access.is_live() {
            return Err(DiscordError::Call(CallError::Cancelled));
        }
        if !access.observe_channel(channel.id) {
            return Err(DiscordError::Call(CallError::LimitExceeded));
        }
    }
    channels.sort_by_key(|channel| (channel.position, channel.id));
    Ok(channels)
}

async fn get_channel(accessor: &Accessor<State>, channel_id: u64) -> Result<Channel, DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.channel.get"))?;
    if channel_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let channel = run(
        access.clone(),
        backend.channel_access(guild_id, plugin_role, channel_id),
    )
    .await?;
    channel.require(Permissions::empty())?;
    let channel = channel_for_guild(guild_id, channel_id, channel.channel)?;
    if !access.is_live() {
        return Err(DiscordError::Call(CallError::Cancelled));
    }
    if !access.observe_channel(channel_id) {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    Ok(channel)
}

async fn trigger_typing(accessor: &Accessor<State>, channel_id: u64) -> Result<(), DiscordError> {
    let (backend, guild, role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.channel.typing"))?;
    if channel_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let channel = ensure_guild_channel(
        &backend,
        &access,
        guild,
        role,
        channel_id,
        Permissions::empty(),
    )
    .await?;
    let permission = match channel.channel.kind {
        wit::nelfie::api::discord_types::ChannelKind::Text
        | wit::nelfie::api::discord_types::ChannelKind::Announcement => Permissions::SEND_MESSAGES,
        wit::nelfie::api::discord_types::ChannelKind::PublicThread
        | wit::nelfie::api::discord_types::ChannelKind::PrivateThread => {
            Permissions::SEND_MESSAGES_IN_THREADS
        }
        _ => return Err(DiscordError::Call(CallError::InvalidArgument)),
    };
    channel.require(permission)?;
    run(access, backend.trigger_typing(channel_id)).await
}

async fn get_message(
    accessor: &Accessor<State>,
    target: MessageRef,
) -> Result<Message, DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.message.get"))?;
    if target.channel == 0 || target.message == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        target.channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await?;
    let result = run(
        access,
        backend.message(guild_id, target.channel, target.message),
    )
    .await?;
    message_for_target(guild_id, target.channel, target.message, result)
}

async fn read_attachment(
    accessor: &Accessor<State>,
    target: AttachmentRef,
) -> Result<Binary, DiscordError> {
    let (backend, guild_id, plugin_role, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.attachment.read")
    })?;
    if target.message.channel == 0 || target.message.message == 0 || target.attachment == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        target.message.channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await?;
    let download = run(
        access,
        backend.read_attachment(
            guild_id,
            target.message.channel,
            target.message.message,
            target.attachment,
        ),
    )
    .await?;
    if download.guild != guild_id
        || download.channel != target.message.channel
        || download.message != target.message.message
        || download.attachment != target.attachment
    {
        return Err(DiscordError::Call(CallError::NotFound));
    }
    if download.length > MAX_ATTACHMENT_READ_BYTES as u64 {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    if download.length != download.bytes.len() as u64 {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }

    accessor
        .with(|mut store| {
            let done = FutureReader::new(store.as_context_mut(), async {
                wasmtime::error::Ok(Ok::<(), CallError>(()))
            })?;
            let bytes = StreamReader::new(store.as_context_mut(), download.bytes)?;
            Ok::<_, wasmtime::Error>(Binary {
                mime: download
                    .mime
                    .unwrap_or_else(|| "application/octet-stream".to_owned()),
                length: Some(download.length),
                bytes,
                done,
            })
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))
}

fn interaction_access(
    accessor: &Accessor<State>,
    id: &str,
    scope: &str,
) -> Result<
    (
        Arc<dyn DiscordBackend>,
        Access,
        Arc<InteractionRecord>,
        String,
    ),
    DiscordError,
> {
    let (backend, guild, access, activation, metadata) = accessor.with(|mut store| {
        let state = store.data_mut();
        let (backend, guild, _, access, caller) = state.discord_call(scope)?;
        let metadata = plugin_message_metadata(&state.package);
        Ok::<_, DiscordError>((backend, guild, access, caller.activation(), metadata))
    })?;
    let record =
        accessor.with(|mut store| store.data_mut().interactions.get(id, guild, activation))?;
    Ok((backend, access, record, metadata))
}

fn validate_interaction_id(id: &str) -> Result<(), DiscordError> {
    match id.parse::<u64>() {
        Ok(value) if value != 0 && value.to_string() == id => Ok(()),
        _ => Err(DiscordError::Call(CallError::InvalidArgument)),
    }
}

pub(crate) fn command_invocation(
    interaction: &GatewayInteraction,
    bot_admin: bool,
) -> Result<(ApiInvocation, u64), CallError> {
    if interaction.kind != InteractionType::ApplicationCommand {
        return Err(CallError::InvalidArgument);
    }
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref() else {
        return Err(CallError::InvalidArgument);
    };
    if data.kind != CommandType::ChatInput {
        return Err(CallError::Unsupported);
    }
    let guild = interaction
        .guild_id
        .map(|id| id.get())
        .ok_or(CallError::InvalidArgument)?;
    let channel = interaction
        .channel
        .as_ref()
        .map(|channel| channel.id)
        .map(|id| id.get())
        .ok_or(CallError::InvalidArgument)?;
    let user = interaction
        .author_id()
        .map(|id| id.get())
        .ok_or(CallError::InvalidArgument)?;
    let (path, options) = invocation_options(&data.options)?;
    let arguments = options
        .iter()
        .map(|option| {
            Ok(ApiArgument {
                name: option.name.clone(),
                value: invocation_argument_value(option, data)?,
            })
        })
        .collect::<Result<_, CallError>>()?;
    Ok((
        ApiInvocation {
            id: interaction.id.get().to_string(),
            guild,
            channel,
            user,
            guild_admin: interaction.member.as_ref().is_some_and(|member| {
                member
                    .permissions
                    .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
            }),
            bot_admin,
            root: data.name.clone(),
            path,
            arguments,
        },
        data.id.get(),
    ))
}

pub(crate) fn autocomplete_invocation(
    interaction: &GatewayInteraction,
    bot_admin: bool,
) -> Result<(ApiAutocompleteInvocation, u64), CallError> {
    if interaction.kind != InteractionType::ApplicationCommandAutocomplete {
        return Err(CallError::InvalidArgument);
    }
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref() else {
        return Err(CallError::InvalidArgument);
    };
    if data.kind != CommandType::ChatInput {
        return Err(CallError::Unsupported);
    }
    let guild = interaction
        .guild_id
        .map(|id| id.get())
        .ok_or(CallError::InvalidArgument)?;
    let channel = interaction
        .channel
        .as_ref()
        .map(|channel| channel.id.get())
        .ok_or(CallError::InvalidArgument)?;
    let user = interaction
        .author_id()
        .map(|id| id.get())
        .ok_or(CallError::InvalidArgument)?;
    let (path, options) = invocation_options(&data.options)?;
    let mut focused = None;
    let mut arguments = Vec::new();
    for option in options {
        if let CommandOptionValue::Focused(value, kind) = &option.value {
            let kind = match kind {
                CommandOptionType::String => ApiArgumentKind::Text,
                CommandOptionType::Integer => ApiArgumentKind::Integer,
                CommandOptionType::Number => ApiArgumentKind::Number,
                _ => return Err(CallError::InvalidArgument),
            };
            if focused
                .replace((option.name.clone(), kind, value.clone()))
                .is_some()
            {
                return Err(CallError::InvalidArgument);
            }
        } else {
            arguments.push(ApiArgument {
                name: option.name.clone(),
                value: invocation_argument_value(option, data)?,
            });
        }
    }
    let (focused_name, focused_kind, focused_value) = focused.ok_or(CallError::InvalidArgument)?;
    Ok((
        ApiAutocompleteInvocation {
            id: interaction.id.get().to_string(),
            guild,
            channel,
            user,
            guild_admin: interaction.member.as_ref().is_some_and(|member| {
                member
                    .permissions
                    .is_some_and(|permissions| permissions.contains(Permissions::ADMINISTRATOR))
            }),
            bot_admin,
            root: data.name.clone(),
            path,
            focused_name,
            focused_kind,
            focused_value,
            arguments,
        },
        data.id.get(),
    ))
}

fn invocation_options(
    options: &[CommandDataOption],
) -> Result<(Vec<String>, &[CommandDataOption]), CallError> {
    let Some(first) = options.first() else {
        return Ok((Vec::new(), options));
    };
    match &first.value {
        CommandOptionValue::SubCommand(arguments) if options.len() == 1 => {
            Ok((vec![first.name.clone()], arguments))
        }
        CommandOptionValue::SubCommandGroup(children) if options.len() == 1 => {
            let [child] = children.as_slice() else {
                return Err(CallError::InvalidArgument);
            };
            let CommandOptionValue::SubCommand(arguments) = &child.value else {
                return Err(CallError::InvalidArgument);
            };
            Ok((vec![first.name.clone(), child.name.clone()], arguments))
        }
        CommandOptionValue::SubCommand(_) | CommandOptionValue::SubCommandGroup(_) => {
            Err(CallError::InvalidArgument)
        }
        _ if options.iter().any(|option| {
            matches!(
                option.value,
                CommandOptionValue::SubCommand(_) | CommandOptionValue::SubCommandGroup(_)
            )
        }) =>
        {
            Err(CallError::InvalidArgument)
        }
        _ => Ok((Vec::new(), options)),
    }
}

fn invocation_argument_value(
    option: &CommandDataOption,
    data: &twilight_model::application::interaction::application_command::CommandData,
) -> Result<ApiArgumentValue, CallError> {
    use twilight_model::id::marker::AttachmentMarker;

    Ok(match &option.value {
        CommandOptionValue::String(value) => ApiArgumentValue::Text(value.clone()),
        CommandOptionValue::Integer(value) => ApiArgumentValue::Integer(*value),
        CommandOptionValue::Number(value) if value.is_finite() => ApiArgumentValue::Number(*value),
        CommandOptionValue::Boolean(value) => ApiArgumentValue::Boolean(*value),
        CommandOptionValue::User(value) => ApiArgumentValue::User(value.get()),
        CommandOptionValue::Channel(value) => ApiArgumentValue::Channel(value.get()),
        CommandOptionValue::Role(value) => ApiArgumentValue::Role(value.get()),
        CommandOptionValue::Attachment(value) => {
            let attachment = data
                .resolved
                .as_ref()
                .and_then(|resolved| {
                    resolved
                        .attachments
                        .get(&twilight_model::id::Id::<AttachmentMarker>::new(
                            value.get(),
                        ))
                })
                .ok_or(CallError::InvalidArgument)?;
            ApiArgumentValue::Attachment(wit::nelfie::api::discord_types::Attachment {
                id: value.get(),
                name: attachment.filename.clone(),
                length: attachment.size,
                mime: attachment.content_type.clone(),
            })
        }
        CommandOptionValue::Number(_) | CommandOptionValue::Focused(_, _) => {
            return Err(CallError::InvalidArgument);
        }
        CommandOptionValue::Mentionable(_)
        | CommandOptionValue::SubCommand(_)
        | CommandOptionValue::SubCommandGroup(_) => return Err(CallError::InvalidArgument),
    })
}

fn style_embeds(embeds: &mut [ApiEmbed], metadata: &str) {
    for embed in embeds {
        readable_embed(embed);
        embed.rgb.get_or_insert(DEFAULT_EMBED_COLOR);
        add_embed_metadata(embed, metadata);
    }
}

fn style_interaction_draft(draft: &mut ApiDraft, metadata: &str) {
    let text = std::mem::take(&mut draft.text);
    let text = (!text.trim().is_empty()).then_some(text);
    if draft.embeds.is_empty() {
        let description = text.map(|text| readable_text(&text));
        if description.is_some() || !draft.attachments.is_empty() || !draft.buttons.is_empty() {
            draft.embeds.push(ApiEmbed {
                title: description
                    .is_none()
                    .then(|| "操作が完了しました".to_owned()),
                description,
                url: None,
                rgb: Some(DEFAULT_EMBED_COLOR),
                fields: Vec::new(),
            });
        }
    } else if let Some(text) = text {
        prepend_embed_text(&mut draft.embeds[0], &text);
    }
    style_embeds(&mut draft.embeds, metadata);
}

fn style_interaction_patch(patch: &mut EditMessage, metadata: &str) {
    if let Some(text) = patch.text.as_mut()
        && !text.trim().is_empty()
    {
        *text = readable_text(text);
        if let Some(embed) = patch.embeds.as_mut().and_then(|embeds| embeds.first_mut()) {
            prepend_embed_text(embed, text);
        } else {
            patch.embeds = Some(vec![ApiEmbed {
                title: None,
                description: Some(std::mem::take(text)),
                url: None,
                rgb: Some(DEFAULT_EMBED_COLOR),
                fields: Vec::new(),
            }]);
        }
        *text = String::new();
    }
    if let Some(embeds) = patch.embeds.as_mut() {
        style_embeds(embeds, metadata);
    }
}

fn prepend_embed_text(embed: &mut ApiEmbed, text: &str) {
    let text = readable_text(text);
    let description = embed.description.take().unwrap_or_default();
    embed.description = Some(if description.trim().is_empty() {
        text
    } else {
        format!("{text}\n\n{description}")
    });
}

fn merge_text_with_existing_embed(text: &mut String, embeds: &mut [ApiEmbed]) {
    if !text.trim().is_empty()
        && let Some(embed) = embeds.first_mut()
    {
        let text = std::mem::take(text);
        prepend_embed_text(embed, &text);
    }
}

fn add_embed_metadata(embed: &mut ApiEmbed, metadata: &str) {
    let metadata = metadata.replace('@', "@\u{200b}").replace('`', "ˋ");
    let description = embed.description.get_or_insert_default();
    if !description.contains(&metadata)
        && description.chars().count() + metadata.chars().count() + 6 <= 4_096
    {
        if !description.trim().is_empty() {
            description.push_str("\n\n");
        }
        description.push_str("-# ");
        description.push_str(&metadata);
    }
}

fn plugin_message_metadata(package: &Package) -> String {
    format!(
        "Plugin: {} · {} v{}",
        package.manifest().name(),
        package.identity().id(),
        package.identity().version()
    )
}

fn validate_interaction_draft(
    draft: &wit::nelfie::api::discord_types::Draft,
    files: &[File],
) -> Result<(), DiscordError> {
    if draft.embeds.len() > 10 {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    if draft.text.is_empty()
        && draft.embeds.is_empty()
        && files.is_empty()
        && draft.buttons.is_empty()
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    if draft
        .mentions
        .as_ref()
        .is_some_and(|mentions| mentions.users.contains(&0) || mentions.roles.contains(&0))
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    validate_button_rows(&draft.buttons)?;
    validate_uploads(files)
}

fn validate_interaction_patch(patch: &EditMessage, files: &[File]) -> Result<(), DiscordError> {
    if patch.text.is_none()
        && patch.embeds.is_none()
        && patch.keep_attachments.is_none()
        && files.is_empty()
        && patch.buttons.is_none()
        && patch.mentions.is_none()
        && patch.suppress_embeds.is_none()
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    if patch
        .embeds
        .as_ref()
        .is_some_and(|embeds| embeds.len() > 10)
    {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    if patch.keep_attachments.as_ref().is_some_and(|ids| {
        ids.contains(&0) || ids.iter().collect::<HashSet<_>>().len() != ids.len()
    }) || patch
        .mentions
        .as_ref()
        .is_some_and(|mentions| mentions.users.contains(&0) || mentions.roles.contains(&0))
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    if let Some(buttons) = &patch.buttons {
        validate_button_rows(buttons)?;
    }
    validate_uploads(files)
}

fn validate_interaction_kind(
    interaction: &GatewayInteraction,
    allowed: &[InteractionType],
) -> Result<(), DiscordError> {
    if allowed.contains(&interaction.kind) {
        Ok(())
    } else {
        Err(DiscordError::Call(CallError::InvalidArgument))
    }
}

async fn consume_interaction_uploads(
    accessor: &Accessor<State>,
    access: Access,
    files: Vec<File>,
) -> Result<Vec<UploadFile>, DiscordError> {
    if let Err(error) = validate_uploads(&files) {
        if discard_uploads(accessor, files).is_err() {
            return Err(DiscordError::Call(CallError::Internal));
        }
        return Err(error);
    }
    let (buffers, pending) = pipe_uploads(accessor, access.clone(), files)?;
    run(access, finish_uploads(buffers, pending)).await
}

async fn initial_interaction_action(
    access: Access,
    backend: Arc<dyn DiscordBackend>,
    record: &InteractionRecord,
    action: InteractionAction,
    response_state: InteractionResponseState,
) -> Result<Option<Message>, DiscordError> {
    record.begin_initial()?;
    match run(
        access,
        backend.interaction_action(&record.interaction, action),
    )
    .await
    {
        Ok(result) => {
            record.complete_initial(response_state)?;
            Ok(result)
        }
        Err(error) => {
            record.fail_initial();
            Err(error)
        }
    }
}

pub(crate) async fn respond_gateway_autocomplete(
    backend: Arc<dyn DiscordBackend>,
    responses: SharedInteractionResponses,
    interaction: &GatewayInteraction,
    received_at: tokio::time::Instant,
    expected: ApiArgumentKind,
    mut choices: Vec<ApiCommandChoice>,
) -> Result<(), CallError> {
    if valid_command_choices(expected, &choices).is_err() {
        choices.clear();
    }
    let interactions = InteractionStore::new(responses);
    interactions.insert(interaction.clone(), 0, received_at)?;
    let id = interaction.id.get().to_string();
    let guild = interaction
        .guild_id
        .map(|guild| guild.get())
        .ok_or(CallError::InvalidArgument)?;
    let record = interactions
        .get(&id, guild, 0)
        .map_err(command_interaction_error)?;
    if record.interaction.kind != InteractionType::ApplicationCommandAutocomplete {
        return Err(CallError::InvalidArgument);
    }
    initial_interaction_action(
        Access::core(),
        backend,
        &record,
        InteractionAction::Autocomplete { choices },
        InteractionResponseState::Autocomplete,
    )
    .await
    .map_err(command_interaction_error)?;
    Ok(())
}

pub(crate) async fn respond_command_failure(
    backend: Arc<dyn DiscordBackend>,
    responses: SharedInteractionResponses,
    interaction: &GatewayInteraction,
    received_at: tokio::time::Instant,
) -> Result<(), CallError> {
    let interactions = InteractionStore::new(responses);
    interactions.insert(interaction.clone(), 0, received_at)?;
    let id = interaction.id.get().to_string();
    let guild = interaction
        .guild_id
        .map(|guild| guild.get())
        .ok_or(CallError::InvalidArgument)?;
    let record = interactions
        .get(&id, guild, 0)
        .map_err(command_interaction_error)?;
    let message = "時間をおいて再度お試しください。";
    let response_state = *record
        .response_state
        .lock()
        .map_err(|_| CallError::Internal)?;
    let response = match response_state {
        InteractionResponseState::Pending => initial_interaction_action(
            Access::core(),
            backend,
            &record,
            InteractionAction::Respond {
                draft: wit::nelfie::api::discord_types::Draft {
                    text: String::new(),
                    embeds: vec![command_failure_embed(message)],
                    attachments: Vec::new(),
                    buttons: Vec::new(),
                    mentions: None,
                },
                attachments: Vec::new(),
                ephemeral: true,
            },
            InteractionResponseState::Message,
        )
        .await
        .map(|_| ()),
        InteractionResponseState::DeferredMessage => {
            record
                .require_original_message()
                .map_err(command_interaction_error)?;
            bounded_discord_call(backend.interaction_action(
                &record.interaction,
                InteractionAction::OriginalEdit {
                    patch: EditMessage {
                        text: Some(String::new()),
                        embeds: Some(vec![command_failure_embed(message)]),
                        keep_attachments: None,
                        add_attachments: Vec::new(),
                        buttons: None,
                        mentions: None,
                        suppress_embeds: None,
                    },
                    attachments: Vec::new(),
                },
            ))
            .await
            .map(|_| ())
        }
        _ => Ok(()),
    };
    response.map_err(command_interaction_error)
}

fn command_failure_embed(description: &str) -> ApiEmbed {
    let description = readable_text(&description.replace('@', "@\u{200b}"));
    ApiEmbed {
        title: Some("コマンドを処理できませんでした".to_owned()),
        description: Some(description),
        url: None,
        rgb: Some(0xed4245),
        fields: Vec::new(),
    }
}

fn command_interaction_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::InteractionExpired => CallError::Cancelled,
        DiscordError::AlreadyResponded => CallError::Conflict,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
    }
}

pub(crate) fn valid_command_choices(
    expected: ApiArgumentKind,
    choices: &[ApiCommandChoice],
) -> Result<(), CallError> {
    if choices.len() > 25
        || choices.iter().any(|choice| {
            !(1..=100).contains(&choice.name.chars().count())
                || match (&expected, &choice.value) {
                    (ApiArgumentKind::Text, ApiCommandChoiceValue::Text(value)) => {
                        value.chars().count() > 100
                    }
                    (ApiArgumentKind::Integer, ApiCommandChoiceValue::Integer(_)) => false,
                    (ApiArgumentKind::Number, ApiCommandChoiceValue::Number(value)) => {
                        !value.is_finite()
                    }
                    _ => true,
                }
        })
    {
        return Err(CallError::InvalidArgument);
    }
    Ok(())
}

async fn interaction_respond(
    accessor: &Accessor<State>,
    id: String,
    mut draft: wit::nelfie::api::discord_types::Draft,
    ephemeral: bool,
) -> Result<(), DiscordError> {
    validate_interaction_id(&id)?;
    let (backend, access, record, metadata) =
        interaction_access(accessor, &id, "core.discord.interaction.respond")?;
    validate_interaction_kind(
        &record.interaction,
        &[
            InteractionType::ApplicationCommand,
            InteractionType::MessageComponent,
            InteractionType::ModalSubmit,
        ],
    )?;
    style_interaction_draft(&mut draft, &metadata);
    validate_interaction_draft(&draft, &draft.attachments)?;
    let files = consume_interaction_uploads(
        accessor,
        access.clone(),
        std::mem::take(&mut draft.attachments),
    )
    .await?;
    let action = InteractionAction::Respond {
        draft,
        attachments: files,
        ephemeral,
    };
    if initial_interaction_action(
        access,
        backend,
        &record,
        action,
        InteractionResponseState::Message,
    )
    .await?
    .is_some()
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(())
}

async fn interaction_defer(
    accessor: &Accessor<State>,
    id: String,
    ephemeral: bool,
) -> Result<(), DiscordError> {
    validate_interaction_id(&id)?;
    let (backend, access, record, _metadata) =
        interaction_access(accessor, &id, "core.discord.interaction.defer")?;
    validate_interaction_kind(
        &record.interaction,
        &[
            InteractionType::ApplicationCommand,
            InteractionType::MessageComponent,
            InteractionType::ModalSubmit,
        ],
    )?;
    let action = InteractionAction::Defer { ephemeral };
    if initial_interaction_action(
        access,
        backend,
        &record,
        action,
        InteractionResponseState::DeferredMessage,
    )
    .await?
    .is_some()
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(())
}

async fn interaction_update(
    accessor: &Accessor<State>,
    id: String,
    mut patch: EditMessage,
) -> Result<(), DiscordError> {
    validate_interaction_id(&id)?;
    let (backend, access, record, metadata) =
        interaction_access(accessor, &id, "core.discord.interaction.update")?;
    validate_interaction_kind(
        &record.interaction,
        &[
            InteractionType::MessageComponent,
            InteractionType::ModalSubmit,
        ],
    )?;
    style_interaction_patch(&mut patch, &metadata);
    validate_interaction_patch(&patch, &patch.add_attachments)?;
    let files = consume_interaction_uploads(
        accessor,
        access.clone(),
        std::mem::take(&mut patch.add_attachments),
    )
    .await?;
    if patch.keep_attachments.is_some() || !files.is_empty() {
        if initial_interaction_action(
            access.clone(),
            backend.clone(),
            &record,
            InteractionAction::DeferUpdate,
            InteractionResponseState::DeferredUpdate,
        )
        .await?
        .is_some()
        {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
        let message = run(
            access,
            backend.interaction_action(
                &record.interaction,
                InteractionAction::OriginalEdit {
                    patch,
                    attachments: files,
                },
            ),
        )
        .await?
        .ok_or(DiscordError::Call(CallError::InvalidResult))?;
        if record
            .interaction
            .channel
            .as_ref()
            .is_none_or(|channel| channel.id.get() != message.channel)
        {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
    } else if initial_interaction_action(
        access,
        backend,
        &record,
        InteractionAction::Update {
            patch,
            attachments: files,
        },
        InteractionResponseState::UpdatedMessage,
    )
    .await?
    .is_some()
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(())
}

async fn interaction_modal_open(
    accessor: &Accessor<State>,
    id: String,
    form: wit::nelfie::api::discord_types::Modal,
) -> Result<(), DiscordError> {
    validate_interaction_id(&id)?;
    let (backend, access, record, _metadata) =
        interaction_access(accessor, &id, "core.discord.interaction.modal.open")?;
    validate_interaction_kind(
        &record.interaction,
        &[
            InteractionType::ApplicationCommand,
            InteractionType::MessageComponent,
        ],
    )?;
    if form.id.is_empty()
        || form.id.chars().count() > 100
        || form.title.is_empty()
        || form.title.chars().count() > 45
        || form.fields.is_empty()
        || form.fields.len() > 5
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let mut field_ids = HashSet::with_capacity(form.fields.len());
    if form.fields.iter().any(|field| {
        field.id.is_empty()
            || field.id.chars().count() > 100
            || field.label.is_empty()
            || field.label.chars().count() > 45
            || field
                .max_length
                .is_some_and(|length| !(1..=4000).contains(&length))
            || !field_ids.insert(field.id.as_str())
    }) {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let action = InteractionAction::ModalOpen(form);
    if initial_interaction_action(
        access,
        backend,
        &record,
        action,
        InteractionResponseState::Modal,
    )
    .await?
    .is_some()
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(())
}

async fn interaction_original_edit(
    accessor: &Accessor<State>,
    id: String,
    mut patch: EditMessage,
) -> Result<Message, DiscordError> {
    validate_interaction_id(&id)?;
    let (backend, access, record, metadata) =
        interaction_access(accessor, &id, "core.discord.interaction.original.edit")?;
    record.require_original_message()?;
    style_interaction_patch(&mut patch, &metadata);
    validate_interaction_patch(&patch, &patch.add_attachments)?;
    let files = consume_interaction_uploads(
        accessor,
        access.clone(),
        std::mem::take(&mut patch.add_attachments),
    )
    .await?;
    let action = InteractionAction::OriginalEdit {
        patch,
        attachments: files,
    };
    let message = run(
        access,
        backend.interaction_action(&record.interaction, action),
    )
    .await?
    .ok_or(DiscordError::Call(CallError::InvalidResult))?;
    if record
        .interaction
        .channel
        .as_ref()
        .is_none_or(|channel| channel.id.get() != message.channel)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(message)
}

async fn interaction_followup_send(
    accessor: &Accessor<State>,
    id: String,
    mut draft: wit::nelfie::api::discord_types::Draft,
    ephemeral: bool,
) -> Result<Message, DiscordError> {
    validate_interaction_id(&id)?;
    let (backend, access, record, metadata) =
        interaction_access(accessor, &id, "core.discord.interaction.followup.send")?;
    record.require_acknowledged()?;
    style_interaction_draft(&mut draft, &metadata);
    validate_interaction_draft(&draft, &draft.attachments)?;
    let files = consume_interaction_uploads(
        accessor,
        access.clone(),
        std::mem::take(&mut draft.attachments),
    )
    .await?;
    let action = InteractionAction::FollowupSend {
        draft,
        attachments: files,
        ephemeral,
    };
    let message = run(
        access,
        backend.interaction_action(&record.interaction, action),
    )
    .await?
    .ok_or(DiscordError::Call(CallError::InvalidResult))?;
    if record
        .interaction
        .channel
        .as_ref()
        .is_none_or(|channel| channel.id.get() != message.channel)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(message)
}

async fn interaction_read_attachment(
    accessor: &Accessor<State>,
    id: String,
    attachment: u64,
) -> Result<Binary, DiscordError> {
    validate_interaction_id(&id)?;
    if attachment == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let (backend, access, record) = accessor.with(|mut store| {
        let (backend, guild, _, access, caller) = store
            .data_mut()
            .discord_call("core.discord.interaction.attachment.read")?;
        let record = store
            .data_mut()
            .interactions
            .get(&id, guild, caller.activation())?;
        Ok::<_, DiscordError>((backend, access, record))
    })?;
    if !interaction_has_attachment(&record.interaction, attachment) {
        return Err(DiscordError::Call(CallError::NotFound));
    }
    let download = run(
        access.clone(),
        backend.interaction_attachment(&record.interaction, attachment),
    )
    .await?;
    if download.length > MAX_ATTACHMENT_READ_BYTES as u64 {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    if download.length != download.bytes.len() as u64 {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    accessor
        .with(|mut store| {
            let done = FutureReader::new(store.as_context_mut(), async {
                wasmtime::error::Ok(Ok::<(), CallError>(()))
            })?;
            let bytes = StreamReader::new(store.as_context_mut(), download.bytes)?;
            Ok::<_, wasmtime::Error>(Binary {
                mime: download
                    .mime
                    .unwrap_or_else(|| "application/octet-stream".to_owned()),
                length: Some(download.length),
                bytes,
                done,
            })
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))
}

fn interaction_has_attachment(interaction: &GatewayInteraction, attachment: u64) -> bool {
    let Some(data) = interaction.data.as_ref() else {
        return false;
    };
    let resolved = match data {
        InteractionData::ApplicationCommand(data) => data.resolved.as_ref(),
        InteractionData::MessageComponent(data) => data.resolved.as_ref(),
        InteractionData::ModalSubmit(data) => data.resolved.as_ref(),
        _ => None,
    };
    resolved.is_some_and(|resolved| resolved.attachments.keys().any(|id| id.get() == attachment))
}

async fn add_reaction(
    accessor: &Accessor<State>,
    target: MessageRef,
    emoji: Emoji,
) -> Result<(), DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.reaction.add"))?;
    validate_message_ref(&target)?;
    validate_emoji(&emoji)?;
    let channel = ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        target.channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await?;
    let current = run(
        access.clone(),
        backend.message(guild_id, target.channel, target.message),
    )
    .await?;
    let current = guild_message_for_target(guild_id, target.channel, target.message, current)?;
    let has_other_reaction = current
        .reactions
        .iter()
        .any(|reaction| reaction.matches(&emoji) && reaction.has_other_users());
    if !has_other_reaction {
        channel.require(Permissions::ADD_REACTIONS)?;
    }
    if let Emoji::Custom(id) = &emoji
        && run(access.clone(), backend.has_external_emoji(guild_id, *id)).await?
    {
        channel.require(Permissions::USE_EXTERNAL_EMOJIS)?;
    }
    run(
        access,
        backend.add_reaction(target.channel, target.message, emoji),
    )
    .await
}

async fn remove_own_reaction(
    accessor: &Accessor<State>,
    target: MessageRef,
    emoji: Emoji,
) -> Result<(), DiscordError> {
    let (backend, guild_id, plugin_role, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.reaction.remove-own")
    })?;
    validate_message_ref(&target)?;
    validate_emoji(&emoji)?;
    ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        target.channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await?;
    let current = run(
        access.clone(),
        backend.message(guild_id, target.channel, target.message),
    )
    .await?;
    guild_message_for_target(guild_id, target.channel, target.message, current)?;
    run(
        access,
        backend.remove_own_reaction(target.channel, target.message, emoji),
    )
    .await
}

async fn create_thread(
    accessor: &Accessor<State>,
    parent: u64,
    message: Option<u64>,
    name: String,
    kind: ThreadKind,
) -> Result<Channel, DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.thread.create"))?;
    if parent == 0
        || message.is_some_and(|message| message == 0)
        || !(1..=100).contains(&name.chars().count())
        || matches!((&kind, message), (ThreadKind::PrivateThread, Some(_)))
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }

    let create_permission = match kind {
        ThreadKind::PublicThread => Permissions::CREATE_PUBLIC_THREADS,
        ThreadKind::PrivateThread => Permissions::CREATE_PRIVATE_THREADS,
    };
    let required = create_permission
        | if message.is_some() {
            Permissions::READ_MESSAGE_HISTORY
        } else {
            Permissions::empty()
        };
    let parent_channel =
        ensure_guild_channel(&backend, &access, guild_id, plugin_role, parent, required).await?;

    let expected_kind = match (&parent_channel.channel.kind, &kind, message.is_some()) {
        (wit::nelfie::api::discord_types::ChannelKind::Text, ThreadKind::PublicThread, _) => {
            wit::nelfie::api::discord_types::ChannelKind::PublicThread
        }
        (wit::nelfie::api::discord_types::ChannelKind::Text, ThreadKind::PrivateThread, false) => {
            wit::nelfie::api::discord_types::ChannelKind::PrivateThread
        }
        (
            wit::nelfie::api::discord_types::ChannelKind::Announcement,
            ThreadKind::PublicThread,
            _,
        ) => wit::nelfie::api::discord_types::ChannelKind::AnnouncementThread,
        // Discord's create-from-message endpoint creates a public thread whose ID is the
        // source message ID. Private threads are created without a source message.
        _ => return Err(DiscordError::Call(CallError::InvalidArgument)),
    };

    if let Some(message) = message {
        let current = run(access.clone(), backend.message(guild_id, parent, message)).await?;
        guild_message_for_target(guild_id, parent, message, current)?;
    }

    let thread = run(
        access,
        backend.create_thread(
            guild_id,
            parent,
            message,
            &name,
            kind,
            expected_kind.clone(),
        ),
    )
    .await?;
    let kind_matches = matches!(
        (&expected_kind, &thread.kind),
        (
            wit::nelfie::api::discord_types::ChannelKind::PublicThread,
            wit::nelfie::api::discord_types::ChannelKind::PublicThread
        ) | (
            wit::nelfie::api::discord_types::ChannelKind::PrivateThread,
            wit::nelfie::api::discord_types::ChannelKind::PrivateThread
        ) | (
            wit::nelfie::api::discord_types::ChannelKind::AnnouncementThread,
            wit::nelfie::api::discord_types::ChannelKind::AnnouncementThread
        )
    );
    if thread.guild != guild_id
        || thread.id == 0
        || thread.parent != Some(parent)
        || !kind_matches
        || message.is_some_and(|message| thread.id != message)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(thread)
}

async fn get_user_profile(
    accessor: &Accessor<State>,
    user_id: u64,
) -> Result<UserProfile, DiscordError> {
    let (backend, _, _, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.user.profile.get")
    })?;
    if user_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let profile = run(access, backend.user_profile(user_id)).await?;
    if profile.user.id != user_id || profile.user.name.is_empty() {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(profile)
}

async fn read_profile_image(
    accessor: &Accessor<State>,
    user_id: u64,
    kind: ProfileImageKind,
) -> Result<Binary, DiscordError> {
    let (backend, _, _, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.user.profile.image.read")
    })?;
    if user_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let image = run(access, backend.profile_image(user_id, kind)).await?;
    if image.guild.is_some()
        || image.user != user_id
        || image.source != ProfileImageSource::User(kind)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    profile_image_binary(accessor, image).await
}

async fn read_member_profile_image(
    accessor: &Accessor<State>,
    user_id: u64,
    kind: MemberProfileImageKind,
) -> Result<Binary, DiscordError> {
    let (backend, guild, _, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.member.profile.image.read")
    })?;
    if user_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let image = run(access, backend.member_profile_image(guild, user_id, kind)).await?;
    if image.guild != Some(guild)
        || image.user != user_id
        || image.source != ProfileImageSource::Member(kind)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    profile_image_binary(accessor, image).await
}

async fn profile_image_binary(
    accessor: &Accessor<State>,
    image: ProfileImageDownload,
) -> Result<Binary, DiscordError> {
    if image.length > MAX_PROFILE_IMAGE_READ_BYTES as u64 {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    if image.length != image.bytes.len() as u64 {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    let mime = image
        .mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        mime.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }

    accessor
        .with(|mut store| {
            let done = FutureReader::new(store.as_context_mut(), async {
                wasmtime::error::Ok(Ok::<(), CallError>(()))
            })?;
            let bytes = StreamReader::new(store.as_context_mut(), image.bytes)?;
            Ok::<_, wasmtime::Error>(Binary {
                mime,
                length: Some(image.length),
                bytes,
                done,
            })
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))
}

async fn get_member(accessor: &Accessor<State>, user_id: u64) -> Result<Member, DiscordError> {
    let (backend, guild_id, _, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.member.get"))?;
    if user_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let member = run(access, backend.guild_member(guild_id, user_id)).await?;
    validate_member_result(guild_id, user_id, &member)?;
    Ok(member)
}

async fn search_guild_members(
    accessor: &Accessor<State>,
    query: String,
    limit: u16,
) -> Result<Vec<Member>, DiscordError> {
    let (backend, guild_id, _, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.guild.member.search")
    })?;
    if query.trim() != query
        || !(1..=100).contains(&query.chars().count())
        || query.chars().any(char::is_control)
        || !(1..=1000).contains(&limit)
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let members = run(
        access,
        backend.search_guild_members(guild_id, &query, limit),
    )
    .await?;
    if members.len() > usize::from(limit) {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    let mut ids = HashSet::with_capacity(members.len());
    for member in &members {
        validate_member_result(guild_id, member.user.id, member)?;
        if !ids.insert(member.user.id) {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
    }
    Ok(members)
}

async fn kick_member(
    accessor: &Accessor<State>,
    user_id: u64,
    reason: Option<String>,
) -> Result<(), DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.member.kick"))?;
    validate_moderation_arguments(user_id, reason.as_deref())?;
    let context = run(
        access.clone(),
        backend.moderation_context(guild_id, plugin_role),
    )
    .await?;
    validate_moderation_context(guild_id, plugin_role, &context)?;
    if !context.permissions.both_have(Permissions::KICK_MEMBERS) {
        return Err(DiscordError::Call(CallError::PermissionDenied));
    }
    let member = run(access.clone(), backend.guild_member(guild_id, user_id)).await?;
    validate_member_result(guild_id, user_id, &member)?;
    if !context.can_moderate(user_id, &member.roles) {
        return Err(DiscordError::Call(CallError::PermissionDenied));
    }
    run(
        access,
        backend.kick_member(guild_id, user_id, reason.as_deref()),
    )
    .await
}

async fn create_ban(
    accessor: &Accessor<State>,
    user_id: u64,
    reason: Option<String>,
    delete_history_seconds: u32,
) -> Result<(), DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.ban.create"))?;
    validate_moderation_arguments(user_id, reason.as_deref())?;
    if delete_history_seconds > MAX_BAN_HISTORY_SECONDS {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let context = run(
        access.clone(),
        backend.moderation_context(guild_id, plugin_role),
    )
    .await?;
    validate_moderation_context(guild_id, plugin_role, &context)?;
    if !context.permissions.both_have(Permissions::BAN_MEMBERS) {
        return Err(DiscordError::Call(CallError::PermissionDenied));
    }
    if user_id == context.owner_id || user_id == context.bot_id {
        return Err(DiscordError::Call(CallError::PermissionDenied));
    }
    match run(access.clone(), backend.guild_member(guild_id, user_id)).await {
        Ok(member) => {
            validate_member_result(guild_id, user_id, &member)?;
            if !context.can_moderate(user_id, &member.roles) {
                return Err(DiscordError::Call(CallError::PermissionDenied));
            }
        }
        Err(DiscordError::Call(CallError::NotFound)) => {}
        Err(error) => return Err(error),
    }
    run(
        access,
        backend.create_ban(guild_id, user_id, reason.as_deref(), delete_history_seconds),
    )
    .await
}

async fn delete_ban(
    accessor: &Accessor<State>,
    user_id: u64,
    reason: Option<String>,
) -> Result<(), DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.ban.delete"))?;
    validate_moderation_arguments(user_id, reason.as_deref())?;
    let context = run(
        access.clone(),
        backend.moderation_context(guild_id, plugin_role),
    )
    .await?;
    validate_moderation_context(guild_id, plugin_role, &context)?;
    if !context.permissions.both_have(Permissions::BAN_MEMBERS) {
        return Err(DiscordError::Call(CallError::PermissionDenied));
    }
    run(
        access,
        backend.delete_ban(guild_id, user_id, reason.as_deref()),
    )
    .await
}

fn validate_moderation_arguments(user_id: u64, reason: Option<&str>) -> Result<(), DiscordError> {
    if user_id == 0
        || reason.is_some_and(|reason| reason.chars().count() > MAX_MODERATION_REASON_CHARS)
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    Ok(())
}

fn validate_member_result(
    guild_id: u64,
    user_id: u64,
    member: &Member,
) -> Result<(), DiscordError> {
    if member.guild != guild_id || member.user.id != user_id || member.roles.contains(&0) {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(())
}

fn validate_moderation_context(
    guild_id: u64,
    plugin_role_id: u64,
    context: &ModerationContext,
) -> Result<(), DiscordError> {
    if context.guild_id != guild_id
        || context.plugin_role_id != plugin_role_id
        || context.owner_id == 0
        || context.bot_id == 0
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(())
}

fn validate_message_ref(target: &MessageRef) -> Result<(), DiscordError> {
    if target.channel == 0 || target.message == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    Ok(())
}

fn validate_emoji(emoji: &Emoji) -> Result<(), DiscordError> {
    if matches!(emoji, Emoji::Unicode(value) if value.is_empty())
        || matches!(emoji, Emoji::Custom(id) if *id == 0)
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    Ok(())
}

async fn delete_message(
    accessor: &Accessor<State>,
    target: MessageRef,
) -> Result<(), DiscordError> {
    let (backend, guild_id, plugin_role, access, _) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.message.delete"))?;
    if target.channel == 0 || target.message == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let channel = ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        target.channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await?;
    let result = run(
        access.clone(),
        backend.message(guild_id, target.channel, target.message),
    )
    .await?;
    let message = message_for_target(guild_id, target.channel, target.message, result)?;
    let bot_id = run(access.clone(), backend.current_user_id()).await?;
    if bot_id == 0 {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    if message.author.id != bot_id {
        channel.require(Permissions::MANAGE_MESSAGES)?;
    }
    run(
        access,
        backend.delete_message(target.channel, target.message),
    )
    .await
}

async fn send_message(
    accessor: &Accessor<State>,
    channel_id: u64,
    mut request: SendMessage,
) -> Result<Message, DiscordError> {
    let mut files = Some(request.body.attachments);
    macro_rules! reject {
        ($error:expr) => {{
            let error = $error;
            if let Some(files) = files.take()
                && discard_uploads(accessor, files).is_err()
            {
                return Err(DiscordError::Call(CallError::Internal));
            }
            return Err(error);
        }};
    }

    let (backend, guild_id, plugin_role, access, metadata) = match accessor.with(|mut store| {
        let state = store.data_mut();
        let (backend, guild, role, access, _) = state.discord_call("core.discord.message.send")?;
        Ok::<_, DiscordError>((
            backend,
            guild,
            role,
            access,
            plugin_message_metadata(&state.package),
        ))
    }) {
        Ok(call) => call,
        Err(error) => reject!(error),
    };
    merge_text_with_existing_embed(&mut request.body.text, &mut request.body.embeds);
    style_embeds(&mut request.body.embeds, &metadata);
    if channel_id == 0 {
        reject!(DiscordError::Call(CallError::InvalidArgument));
    }

    let extra_permissions = match send_permissions(
        request.body.embeds.len(),
        &request.body.buttons,
        request.body.mentions.as_ref(),
        request.reply,
        request.tts,
        request.poll.as_ref(),
        &request.stickers,
        files.as_deref().unwrap_or_default().len(),
    ) {
        Ok(required) => required,
        Err(error) => reject!(error),
    };
    if let Some(files) = files.as_deref()
        && let Err(error) = validate_uploads(files)
    {
        reject!(error);
    }
    let channel = match ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        channel_id,
        Permissions::empty(),
    )
    .await
    {
        Ok(channel) => channel,
        Err(error) => reject!(error),
    };
    if !matches!(
        channel.channel.kind,
        wit::nelfie::api::discord_types::ChannelKind::Text
            | wit::nelfie::api::discord_types::ChannelKind::Announcement
            | wit::nelfie::api::discord_types::ChannelKind::PublicThread
            | wit::nelfie::api::discord_types::ChannelKind::PrivateThread
    ) {
        reject!(DiscordError::Call(CallError::InvalidArgument));
    }
    let send_permission = if matches!(
        channel.channel.kind,
        wit::nelfie::api::discord_types::ChannelKind::PublicThread
            | wit::nelfie::api::discord_types::ChannelKind::PrivateThread
    ) {
        Permissions::SEND_MESSAGES_IN_THREADS
    } else {
        Permissions::SEND_MESSAGES
    };
    if let Err(error) = channel.require(send_permission | extra_permissions) {
        reject!(error);
    }
    if !request.stickers.is_empty() {
        let has_external = match run(
            access.clone(),
            backend.has_external_stickers(guild_id, &request.stickers),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => reject!(error),
        };
        if has_external && let Err(error) = channel.require(Permissions::USE_EXTERNAL_STICKERS) {
            reject!(error);
        }
    }

    if let Some(reply) = request.reply {
        let reply = match run(access.clone(), backend.message(guild_id, channel_id, reply)).await {
            Ok(reply) => reply,
            Err(error) => reject!(error),
        };
        if let Err(error) = message_for_target(guild_id, channel_id, request.reply.unwrap(), reply)
        {
            reject!(error);
        }
    }

    let (upload_data, upload_reads) =
        match pipe_uploads(accessor, access.clone(), files.take().unwrap_or_default()) {
            Ok(pending) => pending,
            Err(error) => return Err(error),
        };
    let attachments = match run(access.clone(), finish_uploads(upload_data, upload_reads)).await {
        Ok(attachments) => attachments,
        Err(error) => return Err(error),
    };

    let outbound = OutboundMessage {
        text: request.body.text,
        embeds: request.body.embeds,
        attachments,
        buttons: request.body.buttons,
        mentions: request.body.mentions,
        reply: request.reply,
        tts: request.tts,
        poll: request.poll,
        stickers: request.stickers,
    };
    let result = run(access, backend.send_message(guild_id, channel_id, outbound)).await?;
    if result.guild != guild_id || result.message.channel != channel_id || result.message.id == 0 {
        tracing::error!(
            expected_guild = guild_id,
            actual_guild = result.guild,
            expected_channel = channel_id,
            actual_channel = result.message.channel,
            message_id = result.message.id,
            "Discord message send returned an inconsistent result"
        );
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(result.message)
}

async fn edit_message(
    accessor: &Accessor<State>,
    target: MessageRef,
    mut patch: EditMessage,
) -> Result<Message, DiscordError> {
    let mut files = Some(patch.add_attachments);
    macro_rules! reject {
        ($error:expr) => {{
            let error = $error;
            if let Some(files) = files.take()
                && discard_uploads(accessor, files).is_err()
            {
                return Err(DiscordError::Call(CallError::Internal));
            }
            return Err(error);
        }};
    }

    let (backend, guild_id, plugin_role, access, metadata) = match accessor.with(|mut store| {
        let state = store.data_mut();
        let (backend, guild, role, access, _) = state.discord_call("core.discord.message.edit")?;
        Ok::<_, DiscordError>((
            backend,
            guild,
            role,
            access,
            plugin_message_metadata(&state.package),
        ))
    }) {
        Ok(call) => call,
        Err(error) => reject!(error),
    };
    if let Some(embeds) = patch.embeds.as_mut() {
        if let Some(text) = patch.text.as_mut() {
            merge_text_with_existing_embed(text, embeds);
        }
        style_embeds(embeds, &metadata);
    }
    if target.channel == 0 || target.message == 0 {
        reject!(DiscordError::Call(CallError::InvalidArgument));
    }
    let mut keep_attachments = patch.keep_attachments;
    if keep_attachments.as_ref().is_some_and(|ids| {
        ids.contains(&0) || ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len()
    }) {
        reject!(DiscordError::Call(CallError::InvalidArgument));
    }
    if patch
        .mentions
        .as_ref()
        .is_some_and(|mentions| mentions.users.contains(&0) || mentions.roles.contains(&0))
    {
        reject!(DiscordError::Call(CallError::InvalidArgument));
    }
    if let Some(embeds) = &patch.embeds
        && embeds.len() > 10
    {
        reject!(DiscordError::Call(CallError::LimitExceeded));
    }
    if let Some(buttons) = &patch.buttons
        && let Err(error) = validate_button_rows(buttons)
    {
        reject!(error);
    }
    if patch.text.is_none()
        && patch.embeds.is_none()
        && keep_attachments.is_none()
        && files.as_deref().is_none_or(|files| files.is_empty())
        && patch.buttons.is_none()
        && patch.mentions.is_none()
        && patch.suppress_embeds.is_none()
    {
        reject!(DiscordError::Call(CallError::InvalidArgument));
    }
    if let Some(files) = files.as_deref()
        && let Err(error) = validate_uploads(files)
    {
        reject!(error);
    }

    let channel = match ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        target.channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await
    {
        Ok(channel) => channel,
        Err(error) => reject!(error),
    };
    let result = match run(
        access.clone(),
        backend.message(guild_id, target.channel, target.message),
    )
    .await
    {
        Ok(result) => result,
        Err(error) => reject!(error),
    };
    let current = match message_for_target(guild_id, target.channel, target.message, result) {
        Ok(message) => message,
        Err(error) => reject!(error),
    };
    let bot_id = match run(access.clone(), backend.current_user_id()).await {
        Ok(id) if id != 0 => id,
        Ok(_) => reject!(DiscordError::Call(CallError::InvalidResult)),
        Err(error) => reject!(error),
    };

    if current.author.id != bot_id {
        let suppress_only = patch.text.is_none()
            && patch.embeds.is_none()
            && keep_attachments.is_none()
            && files.as_deref().is_none_or(|files| files.is_empty())
            && patch.buttons.is_none()
            && patch.mentions.is_none()
            && patch.suppress_embeds == Some(true);
        if !suppress_only {
            reject!(DiscordError::Call(CallError::PermissionDenied));
        }
        if let Err(error) = channel.require(Permissions::MANAGE_MESSAGES) {
            reject!(error);
        }
    } else {
        if let Some(ids) = keep_attachments.as_deref()
            && !ids.is_empty()
        {
            let Some(body) = current.body.as_ref() else {
                reject!(DiscordError::ContentUnavailable);
            };
            if ids.iter().any(|id| {
                !body
                    .attachments
                    .iter()
                    .any(|attachment| attachment.id == *id)
            }) {
                reject!(DiscordError::Call(CallError::InvalidArgument));
            }
        }
        let mut required = Permissions::empty();
        if !files.as_deref().is_none_or(|files| files.is_empty()) {
            required |= Permissions::ATTACH_FILES;
        }
        if patch
            .embeds
            .as_ref()
            .is_some_and(|embeds| !embeds.is_empty())
        {
            required |= Permissions::EMBED_LINKS;
        }
        if patch
            .mentions
            .as_ref()
            .is_some_and(|mentions| mentions.everyone)
        {
            required |= Permissions::MENTION_EVERYONE;
        }
        if let Err(error) = channel.require(required) {
            reject!(error);
        }
        if keep_attachments.is_none()
            && files
                .as_deref()
                .is_some_and(|attachments| !attachments.is_empty())
        {
            let Some(body) = current.body.as_ref() else {
                reject!(DiscordError::ContentUnavailable);
            };
            keep_attachments = Some(
                body.attachments
                    .iter()
                    .map(|attachment| attachment.id)
                    .collect(),
            );
        }
    }

    let (upload_data, upload_reads) =
        match pipe_uploads(accessor, access.clone(), files.take().unwrap_or_default()) {
            Ok(pending) => pending,
            Err(error) => return Err(error),
        };
    let add_attachments = match run(access.clone(), finish_uploads(upload_data, upload_reads)).await
    {
        Ok(attachments) => attachments,
        Err(error) => return Err(error),
    };
    let patch = MessageEdit {
        text: patch.text,
        embeds: patch.embeds,
        keep_attachments: keep_attachments.take(),
        add_attachments,
        buttons: patch.buttons,
        mentions: patch.mentions,
        suppress_embeds: patch.suppress_embeds,
    };
    let result = run(
        access,
        backend.edit_message(guild_id, target.channel, target.message, patch),
    )
    .await?;
    if result.guild != guild_id
        || result.message.channel != target.channel
        || result.message.id != target.message
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(result.message)
}

fn send_permissions(
    embed_count: usize,
    buttons: &[Vec<wit::nelfie::api::discord_types::Button>],
    mentions: Option<&wit::nelfie::api::discord_types::MentionPolicy>,
    reply: Option<u64>,
    tts: bool,
    poll: Option<&wit::nelfie::api::discord_types::Poll>,
    stickers: &[u64],
    attachment_count: usize,
) -> Result<Permissions, DiscordError> {
    if attachment_count > MAX_MESSAGE_ATTACHMENTS || stickers.len() > 3 {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    if stickers.contains(&0)
        || mentions
            .is_some_and(|mentions| mentions.users.contains(&0) || mentions.roles.contains(&0))
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    if reply == Some(0) {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    if let Some(poll) = poll
        && (poll.question.trim().is_empty()
            || poll.question.chars().count() > 300
            || !(2..=10).contains(&poll.answers.len())
            || poll
                .answers
                .iter()
                .any(|answer| answer.trim().is_empty() || answer.chars().count() > 55)
            || !(1..=768).contains(&poll.duration_hours))
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    validate_button_rows(buttons)?;

    let mut required = Permissions::empty();
    if embed_count != 0 {
        required |= Permissions::EMBED_LINKS;
    }
    if attachment_count != 0 {
        required |= Permissions::ATTACH_FILES;
    }
    if reply.is_some() {
        required |= Permissions::READ_MESSAGE_HISTORY;
    }
    if tts {
        required |= Permissions::SEND_TTS_MESSAGES;
    }
    if poll.is_some() {
        required |= Permissions::SEND_POLLS;
    }
    if mentions.is_some_and(|mentions| mentions.everyone) {
        required |= Permissions::MENTION_EVERYONE;
    }
    Ok(required)
}

fn validate_button_rows(
    rows: &[Vec<wit::nelfie::api::discord_types::Button>],
) -> Result<(), DiscordError> {
    use wit::nelfie::api::discord_types::ButtonTarget;

    if rows.len() > 5
        || rows.iter().any(|row| {
            row.is_empty()
                || row.len() > 5
                || row.iter().any(|button| {
                    button.label.is_empty()
                        || button.label.chars().count() > 80
                        || match &button.target {
                            ButtonTarget::CustomId(id) => id.is_empty() || id.chars().count() > 100,
                            ButtonTarget::Url(url) => url.is_empty() || url.chars().count() > 512,
                        }
                })
        })
    {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    Ok(())
}

fn discard_uploads(accessor: &Accessor<State>, files: Vec<File>) -> wasmtime::Result<()> {
    accessor.with(|mut store| {
        for file in files {
            let mut bytes = file.data.bytes;
            let mut done = file.data.done;
            bytes.close(store.as_context_mut())?;
            done.close(store.as_context_mut())?;
        }
        Ok(())
    })
}

fn validate_uploads(files: &[File]) -> Result<(), DiscordError> {
    if files.len() > MAX_MESSAGE_ATTACHMENTS {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    let mut expected_total = 0u64;
    for file in files {
        if file.name.is_empty()
            || file.name == "."
            || file.name == ".."
            || file
                .name
                .chars()
                .any(|character| matches!(character, '/' | '\\' | '\0'))
        {
            return Err(DiscordError::Call(CallError::InvalidArgument));
        }
        if let Some(length) = file.data.length {
            expected_total = expected_total
                .checked_add(length)
                .ok_or(DiscordError::Call(CallError::LimitExceeded))?;
        }
    }
    if expected_total > MAX_MESSAGE_UPLOAD_BYTES as u64 {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    Ok(())
}

#[derive(Default)]
struct UploadBuffers {
    total: usize,
    files: Vec<Vec<u8>>,
    failure: Option<CallError>,
}

struct PendingUpload {
    name: String,
    expected_length: Option<u64>,
    finished: oneshot::Receiver<()>,
    done: oneshot::Receiver<Result<(), CallError>>,
}

struct UploadStream {
    lease: Access,
    buffers: Arc<Mutex<UploadBuffers>>,
    index: usize,
    expected_length: Option<usize>,
    finished: Option<oneshot::Sender<()>>,
    pending_waker: Option<Waker>,
}

impl StreamConsumer<State> for UploadStream {
    type Item = u8;

    fn poll_consume(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        store: StoreContextMut<'_, State>,
        source: Source<'_, u8>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.get_mut();
        let mut source = source.as_direct(store);
        let chunk_len = source.remaining().len();
        if chunk_len == 0 {
            return if finish {
                this.pending_waker = None;
                Poll::Ready(Ok(StreamResult::Cancelled))
            } else {
                this.pending_waker = Some(cx.waker().clone());
                Poll::Pending
            };
        }
        this.pending_waker = None;
        if !this.lease.is_live() {
            set_upload_failure(&this.buffers, CallError::Cancelled);
            return Poll::Ready(Ok(StreamResult::Dropped));
        }

        let mut buffers = match this.buffers.lock() {
            Ok(buffers) => buffers,
            Err(_) => {
                return Poll::Ready(Err(wasmtime::format_err!("upload buffer lock poisoned")));
            }
        };
        let file_len = buffers.files[this.index].len();
        let limit_exceeded = buffers.total.saturating_add(chunk_len) > MAX_MESSAGE_UPLOAD_BYTES
            || this
                .expected_length
                .is_some_and(|expected| file_len.saturating_add(chunk_len) > expected);
        if limit_exceeded || buffers.files[this.index].try_reserve(chunk_len).is_err() {
            buffers.failure = Some(CallError::LimitExceeded);
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        buffers.total += chunk_len;
        buffers.files[this.index].extend_from_slice(source.remaining());
        source.mark_read(chunk_len);
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl Drop for UploadStream {
    fn drop(&mut self) {
        if let Some(finished) = self.finished.take() {
            let _ = finished.send(());
        }
    }
}

struct UploadDone(Option<oneshot::Sender<Result<(), CallError>>>);

impl FutureConsumer<State> for UploadDone {
    type Item = Result<(), CallError>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        _: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let mut values = Vec::with_capacity(1);
        source.read(store.as_context_mut(), &mut values)?;
        if let Some(value) = values.pop()
            && let Some(sender) = self.0.take()
        {
            let _ = sender.send(value);
        }
        Poll::Ready(Ok(()))
    }
}

fn pipe_uploads(
    accessor: &Accessor<State>,
    lease: Access,
    files: Vec<File>,
) -> Result<(Arc<Mutex<UploadBuffers>>, Vec<PendingUpload>), DiscordError> {
    let buffers = Arc::new(Mutex::new(UploadBuffers {
        files: (0..files.len()).map(|_| Vec::new()).collect(),
        ..UploadBuffers::default()
    }));
    let mut pending = Vec::with_capacity(files.len());
    accessor
        .with(|mut store| -> wasmtime::Result<()> {
            for (index, file) in files.into_iter().enumerate() {
                let (finish_tx, finished) = oneshot::channel();
                let (done_tx, done) = oneshot::channel();
                let expected_length = file
                    .data
                    .length
                    .and_then(|length| usize::try_from(length).ok());
                file.data.bytes.pipe(
                    store.as_context_mut(),
                    UploadStream {
                        lease: lease.clone(),
                        buffers: Arc::clone(&buffers),
                        index,
                        expected_length,
                        finished: Some(finish_tx),
                        pending_waker: None,
                    },
                )?;
                file.data
                    .done
                    .pipe(store.as_context_mut(), UploadDone(Some(done_tx)))?;
                pending.push(PendingUpload {
                    name: file.name,
                    expected_length: file.data.length,
                    finished,
                    done,
                });
            }
            Ok(())
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))?;
    Ok((buffers, pending))
}

async fn finish_uploads(
    buffers: Arc<Mutex<UploadBuffers>>,
    pending: Vec<PendingUpload>,
) -> Result<Vec<UploadFile>, DiscordError> {
    let mut metadata = Vec::with_capacity(pending.len());
    let mut completion_error = None;
    for upload in pending {
        let (finished, done) = tokio::join!(upload.finished, upload.done);
        if finished.is_err() || done.is_err() {
            completion_error.get_or_insert(CallError::Cancelled);
        }
        if let Ok(Err(error)) = done {
            completion_error.get_or_insert(error);
        }
        metadata.push((upload.name, upload.expected_length));
    }
    let mut buffers = buffers
        .lock()
        .map_err(|_| DiscordError::Call(CallError::Internal))?;
    if let Some(error) = buffers.failure.take() {
        return Err(DiscordError::Call(error));
    }
    if let Some(error) = completion_error {
        return Err(DiscordError::Call(error));
    }
    pending_upload_files(metadata, &mut buffers)
}

fn pending_upload_files(
    metadata: Vec<(String, Option<u64>)>,
    buffers: &mut UploadBuffers,
) -> Result<Vec<UploadFile>, DiscordError> {
    if metadata.len() != buffers.files.len() {
        return Err(DiscordError::Call(CallError::Internal));
    }
    metadata
        .into_iter()
        .zip(std::mem::take(&mut buffers.files))
        .map(|((name, expected_length), bytes)| {
            if expected_length.is_some_and(|expected| expected != bytes.len() as u64) {
                return Err(DiscordError::Call(CallError::InvalidArgument));
            }
            Ok(UploadFile { name, bytes })
        })
        .collect()
}

fn set_upload_failure(buffers: &Mutex<UploadBuffers>, error: CallError) {
    if let Ok(mut buffers) = buffers.lock()
        && buffers.failure.is_none()
    {
        buffers.failure = Some(error);
    }
}

fn message_for_target(
    guild: u64,
    channel: u64,
    message: u64,
    result: GuildMessage,
) -> Result<Message, DiscordError> {
    Ok(guild_message_for_target(guild, channel, message, result)?.message)
}

fn guild_message_for_target(
    guild: u64,
    channel: u64,
    message: u64,
    result: GuildMessage,
) -> Result<GuildMessage, DiscordError> {
    if result.guild != guild || result.message.channel != channel || result.message.id != message {
        return Err(DiscordError::Call(CallError::NotFound));
    }
    Ok(result)
}

pub(super) async fn ensure_guild_channel(
    backend: &Arc<dyn DiscordBackend>,
    access: &Access,
    guild: u64,
    plugin_role: u64,
    channel: u64,
    required: Permissions,
) -> Result<ChannelAccess, DiscordError> {
    let result = run(
        access.clone(),
        backend.channel_access(guild, plugin_role, channel),
    )
    .await?;
    result.require(required)?;
    channel_for_guild(guild, channel, result.channel.clone())?;
    if !access.is_live() {
        return Err(DiscordError::Call(CallError::Cancelled));
    }
    if !access.observe_channel(channel) {
        return Err(DiscordError::Call(CallError::LimitExceeded));
    }
    Ok(result)
}

fn channel_for_guild(
    guild: u64,
    channel_id: u64,
    channel: Channel,
) -> Result<Channel, DiscordError> {
    if channel.guild != guild || channel.id != channel_id {
        return Err(DiscordError::Call(CallError::NotFound));
    }
    Ok(channel)
}

async fn list_messages(
    accessor: &Accessor<State>,
    channel: u64,
    page: PageRequest,
) -> Result<MessagePage, DiscordError> {
    let (backend, guild_id, plugin_role, access, caller) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.message.list"))?;
    if channel == 0 || !(1..=100).contains(&page.limit) {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let before = page
        .after
        .as_deref()
        .map(|cursor| {
            decode_message_cursor(
                cursor,
                caller.activation(),
                guild_id,
                &caller.instance().plugin,
                channel,
            )
        })
        .transpose()
        .map_err(DiscordError::Call)?;

    ensure_guild_channel(
        &backend,
        &access,
        guild_id,
        plugin_role,
        channel,
        Permissions::READ_MESSAGE_HISTORY,
    )
    .await?;
    let rows = run(
        access,
        backend.messages(guild_id, channel, before, page.limit),
    )
    .await?;
    if rows
        .iter()
        .any(|row| row.guild != guild_id || row.message.channel != channel || row.message.id == 0)
        || rows.len() > usize::from(page.limit)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    let has_more = rows.len() == usize::from(page.limit);
    let next = if has_more {
        rows.last()
            .map(|last| {
                serde_json::to_string(&MessageCursor {
                    activation: caller.activation(),
                    guild: guild_id,
                    plugin: caller.instance().plugin.clone(),
                    channel,
                    before: last.message.id,
                })
                .map_err(|_| DiscordError::Call(CallError::Internal))
            })
            .transpose()?
    } else {
        None
    };
    Ok(MessagePage {
        items: rows.into_iter().map(|row| row.message).collect(),
        next,
    })
}

#[cfg(test)]
mod tests {
    use semver::Version;
    use twilight_model::guild::Permissions;

    use super::{
        CallError, ChannelAccess, DiscordError, Identity, MessageCursor, channel_for_guild,
        decode_message_cursor,
    };
    use crate::plugin::discord_permissions::EffectivePermissions;
    use crate::plugin::execution::wit::nelfie::api::discord_types::{Channel, ChannelKind};

    fn identity() -> Identity {
        Identity {
            id: "example.plugin".to_owned(),
            version: Version::new(1, 2, 3),
            sha256: [7; 32],
        }
    }

    fn cursor(plugin: Identity) -> String {
        serde_json::to_string(&MessageCursor {
            activation: 4,
            guild: 5,
            plugin,
            channel: 6,
            before: 7,
        })
        .unwrap()
    }

    #[test]
    fn message_cursor_is_bound_to_call_context_and_channel() {
        let plugin = identity();
        let value = cursor(plugin.clone());
        assert_eq!(decode_message_cursor(&value, 4, 5, &plugin, 6), Ok(7));
        assert_eq!(
            decode_message_cursor(&value, 4, 5, &plugin, 8),
            Err(CallError::InvalidArgument)
        );
        assert_eq!(
            decode_message_cursor(&value, 9, 5, &plugin, 6),
            Err(CallError::InvalidArgument)
        );
    }

    #[test]
    fn channel_access_is_bound_to_the_callers_guild() {
        let channel = Channel {
            id: 6,
            guild: 5,
            name: "general".to_owned(),
            kind: ChannelKind::Text,
            position: Some(0),
            parent: None,
            topic: None,
        };
        assert!(channel_for_guild(5, 6, channel.clone()).is_ok());
        assert!(matches!(
            channel_for_guild(9, 6, channel),
            Err(super::DiscordError::Call(CallError::NotFound))
        ));
    }

    #[test]
    fn channel_reads_require_plugin_and_bot_permissions() {
        let channel = Channel {
            id: 6,
            guild: 5,
            name: "general".to_owned(),
            kind: ChannelKind::Text,
            position: Some(0),
            parent: None,
            topic: None,
        };
        let access = |plugin, bot| ChannelAccess {
            channel: channel.clone(),
            permissions: EffectivePermissions { plugin, bot },
        };

        assert!(matches!(
            access(Permissions::empty(), Permissions::VIEW_CHANNEL).require(Permissions::empty()),
            Err(DiscordError::Call(CallError::NotFound))
        ));
        assert!(matches!(
            access(
                Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY,
                Permissions::VIEW_CHANNEL,
            )
            .require(Permissions::READ_MESSAGE_HISTORY),
            Err(DiscordError::Call(CallError::PermissionDenied))
        ));
        assert!(
            access(
                Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY,
                Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY,
            )
            .require(Permissions::READ_MESSAGE_HISTORY)
            .is_ok()
        );
    }
}
