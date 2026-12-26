use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use tokio::sync::{OnceCell, broadcast, watch};
use twilight_http::{
    Client,
    error::ErrorType,
    request::{AuditLogReason, channel::reaction::RequestReactionType},
};
use twilight_model::{
    application::{
        command::{
            CommandOption, CommandOptionChoice, CommandOptionChoiceValue, CommandOptionType,
            CommandType,
        },
        interaction::{Interaction as GatewayInteraction, InteractionData},
    },
    channel::{
        Attachment as TwilightChannelAttachment, Channel as TwilightChannel, ChannelType,
        Message as TwilightMessage,
        message::{
            AllowedMentions, EmojiReactionType, MentionType, MessageFlags,
            component::{
                ActionRow as TwilightActionRow, Button as TwilightButton,
                ButtonStyle as TwilightButtonStyle, Component as TwilightComponent,
                Label as TwilightLabel, TextInput as TwilightTextInput,
                TextInputStyle as TwilightTextInputStyle,
            },
            embed::{Embed as TwilightEmbed, EmbedField as TwilightEmbedField},
        },
        permission_overwrite::{
            PermissionOverwrite as TwilightPermissionOverwrite, PermissionOverwriteType,
        },
    },
    gateway::Intents,
    guild::{Member as TwilightGuildMember, Permissions},
    http::attachment::Attachment as TwilightAttachment,
    http::interaction::{
        InteractionResponse as TwilightInteractionResponse,
        InteractionResponseData as TwilightInteractionResponseData,
        InteractionResponseType as TwilightInteractionResponseType,
    },
    id::{
        Id,
        marker::{ApplicationMarker, AttachmentMarker, GuildMarker, RoleMarker, UserMarker},
    },
    poll::{Poll as TwilightPoll, PollAnswer as TwilightPollAnswer, PollLayoutType, PollMedia},
    user::User as TwilightUser,
    util::Timestamp,
};
use twilight_validate::message as validate_message;
use url::Url;

use super::{
    DiscordBackend,
    discord_api::{
        AttachmentDownload, ChannelAccess, GatewayEventEnvelope, GatewayEventSource, GuildMessage,
        InteractionAction, InteractionDownload, MAX_ATTACHMENT_READ_BYTES,
        MAX_PROFILE_IMAGE_READ_BYTES, MessageEdit, MessageReaction, OutboundMessage,
        ProfileImageDownload, ProfileImageSource, ReactionEmoji, UploadFile,
    },
    discord_cache::DiscordCache,
    discord_permissions::{
        EffectivePermissions, ModerationContext as ScopeModerationContext, OverwriteTarget,
        PermissionContext, PermissionOverwrite as ScopePermissionOverwrite, RolePermissions,
    },
    discord_voice::{VoiceBackend, VoiceHub},
    execution::wit,
};

use wit::nelfie::api::common::CallError;
use wit::nelfie::api::discord_types::{
    ArgumentKind as ApiArgumentKind, ArgumentSpec as ApiArgumentSpec, Attachment, Button,
    ButtonTarget, Channel, ChannelKind, CommandChoice as ApiCommandChoice,
    CommandChoiceValue as ApiCommandChoiceValue, CommandDefinition as ApiCommandDefinition,
    DiscordError, EditMessage as ApiEditMessage, Embed, EmbedField, Emoji, Guild,
    MemberProfileImageKind, Message, MessageBody, Modal as ApiModal, Poll, ProfileImageKind,
    ThreadKind, UpstreamError, UserProfile,
};

pub(super) struct TwilightDiscordBackend {
    client: Arc<Client>,
    cache: Arc<DiscordCache>,
    bot_user_id_cache: OnceCell<u64>,
    cdn: reqwest::Client,
    confirmed_intents: watch::Receiver<Option<Intents>>,
    events: Option<broadcast::Sender<Arc<GatewayEventEnvelope>>>,
    voice: Option<Arc<VoiceHub>>,
}

struct GuildPermissionSource {
    guild_id: u64,
    plugin_role_id: u64,
    bot_id: u64,
    bot_role_ids: Vec<u64>,
    roles: Vec<RolePermissions>,
}

async fn cached_or<T, E, F, Fut>(cached: Option<T>, fallback: F) -> Result<T, E>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    match cached {
        Some(value) => Ok(value),
        None => fallback().await,
    }
}

impl GuildPermissionSource {
    fn validate(&self) -> Result<(), DiscordError> {
        PermissionContext {
            guild_id: self.guild_id,
            plugin_role_id: self.plugin_role_id,
            bot_id: self.bot_id,
            bot_role_ids: &self.bot_role_ids,
            roles: &self.roles,
        }
        .validate()
        .map_err(map_permission_error)
    }

    fn calculate(
        &self,
        overwrites: Option<&[TwilightPermissionOverwrite]>,
        channel: Option<ChannelType>,
    ) -> Result<EffectivePermissions, DiscordError> {
        let overwrites = overwrites.ok_or(DiscordError::Call(CallError::Internal))?;
        let overwrites = overwrites
            .iter()
            .map(|overwrite| ScopePermissionOverwrite {
                target: match overwrite.kind {
                    PermissionOverwriteType::Role => OverwriteTarget::Role(overwrite.id.get()),
                    PermissionOverwriteType::Member => OverwriteTarget::Member(overwrite.id.get()),
                    PermissionOverwriteType::Unknown(_) => OverwriteTarget::Unknown,
                    _ => OverwriteTarget::Unknown,
                },
                allow: overwrite.allow,
                deny: overwrite.deny,
            })
            .collect::<Vec<_>>();
        PermissionContext {
            guild_id: self.guild_id,
            plugin_role_id: self.plugin_role_id,
            bot_id: self.bot_id,
            bot_role_ids: &self.bot_role_ids,
            roles: &self.roles,
        }
        .calculate_for_channel(&overwrites, channel)
        .map_err(map_permission_error)
    }
}

impl TwilightDiscordBackend {
    pub(super) fn new(
        client: Arc<Client>,
        cache: Arc<DiscordCache>,
        confirmed_intents: watch::Receiver<Option<Intents>>,
        events: Option<broadcast::Sender<Arc<GatewayEventEnvelope>>>,
        voice: Option<Arc<VoiceHub>>,
    ) -> anyhow::Result<Self> {
        let cdn = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            client,
            cache,
            bot_user_id_cache: OnceCell::new(),
            cdn,
            confirmed_intents,
            events,
            voice,
        })
    }

    fn message_content_available(&self) -> bool {
        message_content_available(self.confirmed_intents.borrow().as_ref())
    }

    async fn user_by_id(&self, user_id: u64) -> Result<TwilightUser, DiscordError> {
        if let Some(user) = self.cache.user(user_id) {
            return Ok(user);
        }
        let user = self
            .client
            .user(Id::new(user_id))
            .await
            .map_err(|error| {
                if is_not_found(&error) {
                    DiscordError::Call(CallError::NotFound)
                } else {
                    map_http_error(error)
                }
            })?
            .model()
            .await
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        if user.id.get() != user_id {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
        Ok(user)
    }

    async fn guild_member_by_id(
        &self,
        guild: u64,
        user: u64,
    ) -> Result<TwilightGuildMember, DiscordError> {
        self.client
            .guild_member(Id::new(guild), Id::new(user))
            .await
            .map_err(|error| {
                if is_not_found(&error) {
                    DiscordError::Call(CallError::NotFound)
                } else {
                    map_http_error(error)
                }
            })?
            .model()
            .await
            .map_err(|_| DiscordError::Call(CallError::Internal))
    }

    async fn download_profile_image(
        &self,
        user: u64,
        guild: Option<u64>,
        source: ProfileImageSource,
        raw_url: &str,
    ) -> Result<ProfileImageDownload, DiscordError> {
        let response = self
            .cdn
            .get(discord_cdn_url(raw_url)?)
            .send()
            .await
            .map_err(map_cdn_request_error)?;
        let status = response.status();
        if status.as_u16() == 404 {
            return Err(DiscordError::Call(CallError::NotFound));
        }
        if !status.is_success() {
            return Err(DiscordError::Upstream(UpstreamError {
                status: status.as_u16(),
                code: None,
                retry_after_ms: None,
            }));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PROFILE_IMAGE_READ_BYTES as u64)
        {
            return Err(DiscordError::Call(CallError::LimitExceeded));
        }
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .ok_or(DiscordError::Call(CallError::InvalidResult))?
            .to_owned();
        let mut bytes = Vec::new();
        let mut body = response.bytes_stream();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(map_cdn_request_error)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_PROFILE_IMAGE_READ_BYTES {
                return Err(DiscordError::Call(CallError::LimitExceeded));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
        Ok(ProfileImageDownload {
            guild,
            user,
            source,
            mime,
            length: bytes.len() as u64,
            bytes,
        })
    }

    async fn permission_source(
        &self,
        guild: u64,
        plugin_role: u64,
    ) -> Result<GuildPermissionSource, DiscordError> {
        let bot_user_id = self.bot_user_id().await?;
        let guild_id = Id::<GuildMarker>::new(guild);
        let cached_roles = self.cache.roles(guild);
        let cached_member_roles = guild_members_available(self.confirmed_intents.borrow().as_ref())
            .then(|| self.cache.member_roles(guild, bot_user_id))
            .flatten();
        let roles = cached_or(cached_roles.clone(), || async {
            self.client
                .roles(guild_id)
                .await
                .map_err(map_http_error)?
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))
        })
        .await?;
        let bot_role_ids = cached_or(cached_member_roles.clone(), || async {
            self.client
                .guild_member(guild_id, Id::new(bot_user_id))
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map(|member| member.roles.into_iter().map(|role| role.get()).collect())
                .map_err(|_| DiscordError::Call(CallError::Internal))
        })
        .await?;
        let source = permission_source(guild, plugin_role, bot_user_id, roles, bot_role_ids);
        if source.validate().is_err() && (cached_roles.is_some() || cached_member_roles.is_some()) {
            let roles = self
                .client
                .roles(guild_id)
                .await
                .map_err(map_http_error)?
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let member = self
                .client
                .guild_member(guild_id, Id::new(bot_user_id))
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let source = permission_source(
                guild,
                plugin_role,
                bot_user_id,
                roles,
                member.roles.into_iter().map(|role| role.get()).collect(),
            );
            source.validate()?;
            return Ok(source);
        }
        source.validate()?;
        Ok(source)
    }

    async fn bot_user_id(&self) -> Result<u64, DiscordError> {
        if let Some(user_id) = self.cache.current_user_id() {
            return Ok(user_id);
        }
        let user_id = self
            .bot_user_id_cache
            .get_or_try_init(|| async {
                let response = self.client.current_user().await.map_err(map_http_error)?;
                let user = response
                    .model()
                    .await
                    .map_err(|_| DiscordError::Call(CallError::Internal))?;
                Ok::<_, DiscordError>(user.id.get())
            })
            .await?;
        Ok(*user_id)
    }

    async fn channel_access(
        &self,
        guild: u64,
        plugin_role: u64,
        channel_id: u64,
    ) -> Result<ChannelAccess, DiscordError> {
        let raw = cached_or(self.cache.channel(channel_id), || async {
            self.client
                .channel(Id::new(channel_id))
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))
        })
        .await?;
        if raw.guild_id.map(Id::get) != Some(guild) || raw.id.get() != channel_id {
            return Err(DiscordError::Call(CallError::NotFound));
        }

        let source = self.permission_source(guild, plugin_role).await?;
        let (permission_channel, is_private_thread) = match raw.kind {
            ChannelType::AnnouncementThread
            | ChannelType::PublicThread
            | ChannelType::PrivateThread => {
                let parent_id = raw
                    .parent_id
                    .ok_or(DiscordError::Call(CallError::InvalidResult))?;
                let parent = cached_or(self.cache.channel(parent_id.get()), || async {
                    self.client
                        .channel(parent_id)
                        .await
                        .map_err(map_http_error)?
                        .model()
                        .await
                        .map_err(|_| DiscordError::Call(CallError::Internal))
                })
                .await?;
                if parent.guild_id.map(Id::get) != Some(guild) || parent.id != parent_id {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                (parent, raw.kind == ChannelType::PrivateThread)
            }
            _ => (raw.clone(), false),
        };
        let mut permissions = source.calculate(
            permission_channel.permission_overwrites.as_deref(),
            Some(permission_channel.kind),
        )?;
        if let Some(cached) = self
            .cache
            .bot_permissions(permission_channel.id.get(), source.bot_id)
        {
            permissions.bot = cached;
        }

        if is_private_thread
            && !permissions.bot.contains(Permissions::MANAGE_THREADS)
            && !self.bot_is_thread_member(channel_id, source.bot_id).await?
        {
            permissions.bot.remove(Permissions::VIEW_CHANNEL);
        }

        Ok(ChannelAccess {
            channel: to_channel(raw)?,
            permissions,
        })
    }

    async fn bot_is_thread_member(&self, thread: u64, bot: u64) -> Result<bool, DiscordError> {
        match self
            .client
            .thread_member(Id::new(thread), Id::new(bot))
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if is_not_found(&error) => Ok(false),
            Err(error) => Err(map_http_error(error)),
        }
    }
}

fn permission_source(
    guild: u64,
    plugin_role: u64,
    bot_id: u64,
    roles: Vec<twilight_model::guild::Role>,
    bot_role_ids: Vec<u64>,
) -> GuildPermissionSource {
    GuildPermissionSource {
        guild_id: guild,
        plugin_role_id: plugin_role,
        bot_id,
        bot_role_ids,
        roles: roles
            .into_iter()
            .map(|role| RolePermissions {
                id: role.id.get(),
                permissions: role.permissions,
                position: role.position,
            })
            .collect(),
    }
}

impl DiscordBackend for TwilightDiscordBackend {
    fn voice_backend(&self) -> Option<Arc<dyn VoiceBackend>> {
        self.voice
            .as_ref()
            .map(|voice| Arc::clone(voice) as Arc<dyn VoiceBackend>)
    }

    fn gateway_event_source(&self) -> Option<GatewayEventSource> {
        Some(GatewayEventSource {
            events: self.events.as_ref()?.subscribe(),
            confirmed_intents: self.confirmed_intents.clone(),
        })
    }

    fn interaction_action<'a>(
        &'a self,
        interaction: &'a GatewayInteraction,
        action: InteractionAction,
    ) -> BoxFuture<'a, Result<Option<Message>, DiscordError>> {
        Box::pin(async move {
            let interaction_client = self.client.interaction(interaction.application_id);
            let id = interaction.id;
            let token = interaction.token.as_str();
            let guild = interaction
                .guild_id
                .ok_or(DiscordError::Call(CallError::InvalidResult))?
                .get();
            let channel = interaction
                .channel
                .as_ref()
                .ok_or(DiscordError::Call(CallError::InvalidResult))?
                .id
                .get();

            match action {
                InteractionAction::Autocomplete { choices } => {
                    let response = TwilightInteractionResponse {
                        kind: TwilightInteractionResponseType::ApplicationCommandAutocompleteResult,
                        data: Some(TwilightInteractionResponseData {
                            choices: Some(to_twilight_command_choices(choices)),
                            ..TwilightInteractionResponseData::default()
                        }),
                    };
                    interaction_client
                        .create_response(id, token, &response)
                        .await
                        .map_err(map_http_error)?;
                    Ok(None)
                }
                InteractionAction::Respond {
                    draft,
                    attachments,
                    ephemeral,
                } => {
                    let response = TwilightInteractionResponse {
                        kind: TwilightInteractionResponseType::ChannelMessageWithSource,
                        data: Some(interaction_response_data(
                            draft.text,
                            draft.embeds,
                            draft.buttons,
                            draft.mentions,
                            attachments,
                            ephemeral,
                        )?),
                    };
                    interaction_client
                        .create_response(id, token, &response)
                        .await
                        .map_err(map_http_error)?;
                    Ok(None)
                }
                InteractionAction::Defer { ephemeral } => {
                    interaction_client
                        .create_response(
                            id,
                            token,
                            &TwilightInteractionResponse {
                                kind: TwilightInteractionResponseType::DeferredChannelMessageWithSource,
                                data: ephemeral.then(|| TwilightInteractionResponseData {
                                    flags: Some(MessageFlags::EPHEMERAL),
                                    ..TwilightInteractionResponseData::default()
                                }),
                            },
                        )
                        .await
                        .map_err(map_http_error)?;
                    Ok(None)
                }
                InteractionAction::DeferUpdate => {
                    interaction_client
                        .create_response(
                            id,
                            token,
                            &TwilightInteractionResponse {
                                kind: TwilightInteractionResponseType::DeferredUpdateMessage,
                                data: None,
                            },
                        )
                        .await
                        .map_err(map_http_error)?;
                    Ok(None)
                }
                InteractionAction::Update { patch, attachments } => {
                    let embeds = patch.embeds.map(to_twilight_embeds);
                    let components = patch.buttons.map(to_twilight_components);
                    let attachments = to_twilight_attachments(attachments);
                    validate_interaction_message(
                        patch.text.as_deref(),
                        embeds.as_deref(),
                        components.as_deref(),
                        &attachments,
                    )?;
                    let response = TwilightInteractionResponse {
                        kind: TwilightInteractionResponseType::UpdateMessage,
                        data: Some(TwilightInteractionResponseData {
                            allowed_mentions: patch
                                .mentions
                                .map(|mentions| to_twilight_mentions(Some(mentions))),
                            attachments: (!attachments.is_empty()).then_some(attachments),
                            components,
                            content: patch.text,
                            embeds,
                            flags: patch.suppress_embeds.map(|suppress| {
                                if suppress {
                                    MessageFlags::SUPPRESS_EMBEDS
                                } else {
                                    MessageFlags::empty()
                                }
                            }),
                            ..TwilightInteractionResponseData::default()
                        }),
                    };
                    interaction_client
                        .create_response(id, token, &response)
                        .await
                        .map_err(map_http_error)?;
                    Ok(None)
                }
                InteractionAction::ModalOpen(form) => {
                    let components = to_twilight_modal_components(&form);
                    let response = TwilightInteractionResponse {
                        kind: TwilightInteractionResponseType::Modal,
                        data: Some(TwilightInteractionResponseData {
                            custom_id: Some(form.id),
                            title: Some(form.title),
                            components: Some(components),
                            ..TwilightInteractionResponseData::default()
                        }),
                    };
                    interaction_client
                        .create_response(id, token, &response)
                        .await
                        .map_err(map_http_error)?;
                    Ok(None)
                }
                InteractionAction::OriginalEdit { patch, attachments } => {
                    let message = edit_interaction_original(
                        &self.client,
                        interaction.application_id.get(),
                        token,
                        guild,
                        channel,
                        patch,
                        attachments,
                    )
                    .await?;
                    Ok(Some(message))
                }
                InteractionAction::FollowupSend {
                    draft,
                    attachments,
                    ephemeral,
                } => {
                    let allowed_mentions = to_twilight_mentions(draft.mentions);
                    let embeds = to_twilight_embeds(draft.embeds);
                    let components = to_twilight_components(draft.buttons);
                    let attachments = to_twilight_attachments(attachments);
                    let mut request = interaction_client
                        .create_followup(token)
                        .allowed_mentions(Some(&allowed_mentions))
                        .content(&draft.text);
                    if !embeds.is_empty() {
                        request = request.embeds(&embeds);
                    }
                    if !components.is_empty() {
                        request = request.components(&components);
                    }
                    if !attachments.is_empty() {
                        request = request.attachments(&attachments);
                    }
                    if ephemeral {
                        request = request.flags(MessageFlags::EPHEMERAL);
                    }
                    let model = request
                        .await
                        .map_err(map_http_error)?
                        .model()
                        .await
                        .map_err(|_| DiscordError::Call(CallError::Internal))?;
                    let result = to_message(model, guild, true, None)?;
                    if result.message.channel != channel {
                        return Err(DiscordError::Call(CallError::InvalidResult));
                    }
                    Ok(Some(result.message))
                }
            }
        })
    }

    fn interaction_attachment<'a>(
        &'a self,
        interaction: &'a GatewayInteraction,
        attachment_id: u64,
    ) -> BoxFuture<'a, Result<InteractionDownload, DiscordError>> {
        Box::pin(async move {
            let attachment = interaction
                .data
                .as_ref()
                .and_then(resolved_interaction_attachments)
                .and_then(|attachments| attachments.get(&Id::new(attachment_id)))
                .ok_or(DiscordError::Call(CallError::NotFound))?;
            if attachment.size > MAX_ATTACHMENT_READ_BYTES as u64 {
                return Err(DiscordError::Call(CallError::LimitExceeded));
            }
            let url = discord_cdn_url(&attachment.url)?;
            let response = self
                .cdn
                .get(url)
                .send()
                .await
                .map_err(map_cdn_request_error)?;
            let status = response.status();
            if status.as_u16() == 404 {
                return Err(DiscordError::Call(CallError::NotFound));
            }
            if !status.is_success() {
                return Err(DiscordError::Upstream(UpstreamError {
                    status: status.as_u16(),
                    code: None,
                    retry_after_ms: None,
                }));
            }
            let mut bytes = Vec::with_capacity(attachment.size as usize);
            let mut body = response.bytes_stream();
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(map_cdn_request_error)?;
                let next_length = bytes
                    .len()
                    .checked_add(chunk.len())
                    .ok_or(DiscordError::Call(CallError::LimitExceeded))?;
                if next_length > MAX_ATTACHMENT_READ_BYTES || next_length as u64 > attachment.size {
                    return Err(DiscordError::Call(CallError::LimitExceeded));
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.len() as u64 != attachment.size {
                return Err(DiscordError::Call(CallError::InvalidResult));
            }
            Ok(InteractionDownload {
                length: attachment.size,
                mime: attachment.content_type.clone(),
                bytes,
            })
        })
    }

    fn guild_commands<'a>(
        &'a self,
        guild: u64,
    ) -> BoxFuture<'a, Result<Vec<(u64, String, CommandType)>, DiscordError>> {
        Box::pin(async move {
            let application = self
                .client
                .current_user_application()
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let commands = self
                .client
                .interaction(application.id)
                .guild_commands(Id::new(guild))
                .await
                .map_err(map_http_error)?
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            commands
                .into_iter()
                .map(|command| {
                    Ok((
                        command
                            .id
                            .ok_or(DiscordError::Call(CallError::InvalidResult))?
                            .get(),
                        command.name,
                        command.kind,
                    ))
                })
                .collect()
        })
    }

    fn upsert_guild_command<'a>(
        &'a self,
        guild: u64,
        command_id: Option<u64>,
        root: &'a str,
        definition: &'a ApiCommandDefinition,
    ) -> BoxFuture<'a, Result<u64, DiscordError>> {
        Box::pin(async move {
            let application = self
                .client
                .current_user_application()
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let options = to_twilight_command_options(definition)?;
            let interaction = self.client.interaction(application.id);
            let response = if let Some(id) = command_id {
                interaction
                    .update_guild_command(Id::new(guild), Id::new(id))
                    .name(root)
                    .description(&definition.description)
                    .command_options(&options)
                    .await
            } else {
                interaction
                    .create_guild_command(Id::new(guild))
                    .chat_input(root, &definition.description)
                    .command_options(&options)
                    .await
            }
            .map_err(map_http_error)?;
            let command = response
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            command
                .id
                .map(|id| id.get())
                .filter(|id| *id != 0)
                .ok_or(DiscordError::Call(CallError::InvalidResult))
        })
    }

    fn delete_guild_command<'a>(
        &'a self,
        guild: u64,
        command_id: u64,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let application = self
                .client
                .current_user_application()
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            match self
                .client
                .interaction(application.id)
                .delete_guild_command(Id::new(guild), Id::new(command_id))
                .await
            {
                Ok(_) => Ok(()),
                Err(error) if is_not_found(&error) => Ok(()),
                Err(error) => Err(map_http_error(error)),
            }
        })
    }

    fn create_plugin_role<'a>(
        &'a self,
        guild: u64,
        plugin_id: &'a str,
    ) -> BoxFuture<'a, Result<u64, DiscordError>> {
        Box::pin(async move {
            let name = format!("Nelfie {plugin_id}");
            let response = self
                .client
                .create_role(Id::new(guild))
                .name(&name)
                .permissions(Permissions::empty())
                .hoist(false)
                .mentionable(false)
                .await
                .map_err(map_http_error)?;
            let role = response
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            Ok(role.id.get())
        })
    }

    fn plugin_role_permissions<'a>(
        &'a self,
        guild: u64,
        role: u64,
    ) -> BoxFuture<'a, Result<Permissions, DiscordError>> {
        Box::pin(async move {
            let roles = self
                .client
                .roles(Id::new(guild))
                .await
                .map_err(map_http_error)?
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            roles
                .into_iter()
                .find(|item| item.id.get() == role)
                .map(|item| item.permissions)
                .ok_or(DiscordError::Call(CallError::NotFound))
        })
    }

    fn set_plugin_role_permissions<'a>(
        &'a self,
        guild: u64,
        role: u64,
        permissions: Permissions,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            if guild == 0 || role == 0 || permissions.contains(Permissions::ADMINISTRATOR) {
                return Err(DiscordError::Call(CallError::InvalidArgument));
            }
            self.client
                .update_role(Id::new(guild), Id::new(role))
                .permissions(permissions)
                .await
                .map_err(map_http_error)?;
            Ok(())
        })
    }

    fn delete_plugin_role<'a>(
        &'a self,
        guild: u64,
        role: u64,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            self.client
                .delete_role(Id::new(guild), Id::new(role))
                .await
                .map_err(map_http_error)?;
            Ok(())
        })
    }

    fn current_user_id<'a>(&'a self) -> BoxFuture<'a, Result<u64, DiscordError>> {
        Box::pin(self.bot_user_id())
    }

    fn guild<'a>(&'a self, guild: u64) -> BoxFuture<'a, Result<Guild, DiscordError>> {
        Box::pin(async move {
            let (id, name) = cached_or(self.cache.guild(guild), || async {
                let response = self
                    .client
                    .guild(Id::new(guild))
                    .await
                    .map_err(map_http_error)?;
                let model = response
                    .model()
                    .await
                    .map_err(|_| DiscordError::Call(CallError::Internal))?;
                Ok((model.id.get(), model.name))
            })
            .await?;
            Ok(Guild { id, name })
        })
    }

    fn guild_member<'a>(
        &'a self,
        guild: u64,
        user: u64,
    ) -> BoxFuture<'a, Result<wit::nelfie::api::discord_types::Member, DiscordError>> {
        Box::pin(async move {
            self.guild_member_by_id(guild, user)
                .await
                .map(|member| to_member(guild, member))
        })
    }

    fn user_profile<'a>(
        &'a self,
        user_id: u64,
    ) -> BoxFuture<'a, Result<UserProfile, DiscordError>> {
        Box::pin(async move {
            let user = self.user_by_id(user_id).await?;
            let created_at_ms = (user.id.get() >> 22) + 1_420_070_400_000;
            Ok(UserProfile {
                user: wit::nelfie::api::discord_types::User {
                    id: user.id.get(),
                    name: user.name,
                    global_name: user.global_name,
                    bot: user.bot,
                },
                discriminator: user.discriminator,
                system: user.system,
                created_at_ms,
                avatar_hash: user.avatar.map(|hash| hash.to_string()),
                banner_hash: user.banner.map(|hash| hash.to_string()),
                avatar_decoration_hash: user
                    .avatar_decoration_data
                    .map(|decoration| decoration.asset)
                    .or(user.avatar_decoration)
                    .map(|hash| hash.to_string()),
                accent_color: user.accent_color,
            })
        })
    }

    fn profile_image<'a>(
        &'a self,
        user_id: u64,
        kind: ProfileImageKind,
    ) -> BoxFuture<'a, Result<ProfileImageDownload, DiscordError>> {
        Box::pin(async move {
            let user = self.user_by_id(user_id).await?;
            let raw_url = match kind {
                ProfileImageKind::Avatar => {
                    let hash = user.avatar.ok_or(DiscordError::Call(CallError::NotFound))?;
                    let extension = if hash.is_animated() { "gif" } else { "png" };
                    format!(
                        "https://cdn.discordapp.com/avatars/{user_id}/{hash}.{extension}?size=1024"
                    )
                }
                ProfileImageKind::Banner => {
                    let hash = user.banner.ok_or(DiscordError::Call(CallError::NotFound))?;
                    let extension = if hash.is_animated() { "gif" } else { "png" };
                    format!(
                        "https://cdn.discordapp.com/banners/{user_id}/{hash}.{extension}?size=1024"
                    )
                }
                ProfileImageKind::AvatarDecoration => {
                    let hash = user
                        .avatar_decoration_data
                        .map(|decoration| decoration.asset)
                        .or(user.avatar_decoration)
                        .ok_or(DiscordError::Call(CallError::NotFound))?;
                    format!(
                        "https://cdn.discordapp.com/avatar-decoration-presets/{hash}.png?size=1024"
                    )
                }
            };
            self.download_profile_image(user_id, None, ProfileImageSource::User(kind), &raw_url)
                .await
        })
    }

    fn member_profile_image<'a>(
        &'a self,
        guild: u64,
        user_id: u64,
        kind: MemberProfileImageKind,
    ) -> BoxFuture<'a, Result<ProfileImageDownload, DiscordError>> {
        Box::pin(async move {
            let member = self.guild_member_by_id(guild, user_id).await?;
            let raw_url = match kind {
                MemberProfileImageKind::Avatar => {
                    let hash = member
                        .avatar
                        .ok_or(DiscordError::Call(CallError::NotFound))?;
                    let extension = if hash.is_animated() { "gif" } else { "png" };
                    format!(
                        "https://cdn.discordapp.com/guilds/{guild}/users/{user_id}/avatars/{hash}.{extension}?size=1024"
                    )
                }
                MemberProfileImageKind::Banner => {
                    let hash = member
                        .banner
                        .ok_or(DiscordError::Call(CallError::NotFound))?;
                    let extension = if hash.is_animated() { "gif" } else { "png" };
                    format!(
                        "https://cdn.discordapp.com/guilds/{guild}/users/{user_id}/banners/{hash}.{extension}?size=1024"
                    )
                }
                MemberProfileImageKind::AvatarDecoration => {
                    let hash = member
                        .avatar_decoration_data
                        .map(|decoration| decoration.asset)
                        .ok_or(DiscordError::Call(CallError::NotFound))?;
                    format!(
                        "https://cdn.discordapp.com/avatar-decoration-presets/{hash}.png?size=1024"
                    )
                }
            };
            self.download_profile_image(
                user_id,
                Some(guild),
                ProfileImageSource::Member(kind),
                &raw_url,
            )
            .await
        })
    }

    fn search_guild_members<'a>(
        &'a self,
        guild: u64,
        query: &'a str,
        limit: u16,
    ) -> BoxFuture<'a, Result<Vec<wit::nelfie::api::discord_types::Member>, DiscordError>> {
        Box::pin(async move {
            if !guild_members_available(self.confirmed_intents.borrow().as_ref()) {
                return Err(DiscordError::Call(CallError::Unavailable));
            }
            let response = self
                .client
                .search_guild_members(Id::new(guild), query)
                .limit(limit)
                .await
                .map_err(map_http_error)?;
            let members = response
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            Ok(members
                .into_iter()
                .map(|member| to_member(guild, member))
                .collect())
        })
    }

    fn moderation_context<'a>(
        &'a self,
        guild: u64,
        plugin_role: u64,
    ) -> BoxFuture<'a, Result<ScopeModerationContext, DiscordError>> {
        Box::pin(async move {
            let guild_id = Id::new(guild);
            let guild_request = async {
                let response = self.client.guild(guild_id).await.map_err(map_http_error)?;
                response
                    .model()
                    .await
                    .map_err(|_| DiscordError::Call(CallError::Internal))
            };
            let (guild_model, source) =
                tokio::try_join!(guild_request, self.permission_source(guild, plugin_role))?;
            if guild_model.id.get() != guild {
                return Err(DiscordError::Call(CallError::InvalidResult));
            }
            let permissions = source.calculate(Some(&[]), None)?;
            Ok(ScopeModerationContext {
                guild_id: guild,
                owner_id: guild_model.owner_id.get(),
                plugin_role_id: plugin_role,
                bot_id: source.bot_id,
                bot_role_ids: source.bot_role_ids,
                permissions,
                roles: source.roles,
            })
        })
    }

    fn kick_member<'a>(
        &'a self,
        guild: u64,
        user: u64,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let request = self
                .client
                .remove_guild_member(Id::new(guild), Id::new(user));
            match reason {
                Some(reason) => request.reason(reason).await.map_err(map_http_error)?,
                None => request.await.map_err(map_http_error)?,
            };
            Ok(())
        })
    }

    fn create_ban<'a>(
        &'a self,
        guild: u64,
        user: u64,
        reason: Option<&'a str>,
        delete_history_seconds: u32,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let request = self
                .client
                .create_ban(Id::new(guild), Id::new(user))
                .delete_message_seconds(delete_history_seconds);
            match reason {
                Some(reason) => request.reason(reason).await.map_err(map_http_error)?,
                None => request.await.map_err(map_http_error)?,
            };
            Ok(())
        })
    }

    fn delete_ban<'a>(
        &'a self,
        guild: u64,
        user: u64,
        reason: Option<&'a str>,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let request = self.client.delete_ban(Id::new(guild), Id::new(user));
            match reason {
                Some(reason) => request.reason(reason).await.map_err(map_http_error)?,
                None => request.await.map_err(map_http_error)?,
            };
            Ok(())
        })
    }

    fn guild_channels<'a>(
        &'a self,
        guild: u64,
        plugin_role: u64,
    ) -> BoxFuture<'a, Result<Vec<Channel>, DiscordError>> {
        Box::pin(async move {
            let models = cached_or(self.cache.guild_channels(guild), || async {
                let response = self
                    .client
                    .guild_channels(Id::new(guild))
                    .await
                    .map_err(map_http_error)?;
                response
                    .models()
                    .await
                    .map_err(|_| DiscordError::Call(CallError::Internal))
            })
            .await?;
            let permissions = self.permission_source(guild, plugin_role).await?;
            let mut visible = Vec::with_capacity(models.len());
            for model in models {
                let Some(overwrites) = model.permission_overwrites.as_deref() else {
                    continue;
                };
                let effective = match permissions.calculate(Some(overwrites), Some(model.kind)) {
                    Ok(effective) => effective,
                    Err(DiscordError::Call(CallError::PermissionDenied)) => continue,
                    Err(error) => return Err(error),
                };
                if effective.can_view_channel() {
                    visible.push(to_channel(model)?);
                }
            }
            Ok(visible)
        })
    }

    fn has_external_stickers<'a>(
        &'a self,
        guild: u64,
        stickers: &'a [u64],
    ) -> BoxFuture<'a, Result<bool, DiscordError>> {
        Box::pin(async move {
            let response = self
                .client
                .guild_stickers(Id::new(guild))
                .await
                .map_err(map_http_error)?;
            let guild_stickers = response
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let guild_sticker_ids = guild_stickers
                .into_iter()
                .filter(|sticker| sticker.guild_id.is_some_and(|id| id.get() == guild))
                .map(|sticker| sticker.id.get())
                .collect::<HashSet<_>>();
            Ok(stickers
                .iter()
                .any(|sticker| !guild_sticker_ids.contains(sticker)))
        })
    }

    fn has_external_emoji<'a>(
        &'a self,
        guild: u64,
        emoji: u64,
    ) -> BoxFuture<'a, Result<bool, DiscordError>> {
        Box::pin(async move {
            let response = self
                .client
                .emojis(Id::new(guild))
                .await
                .map_err(map_http_error)?;
            let emojis = response
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            Ok(!emojis
                .into_iter()
                .any(|candidate| candidate.id.get() == emoji))
        })
    }

    fn channel_access<'a>(
        &'a self,
        guild: u64,
        plugin_role: u64,
        channel: u64,
    ) -> BoxFuture<'a, Result<ChannelAccess, DiscordError>> {
        Box::pin(self.channel_access(guild, plugin_role, channel))
    }

    fn trigger_typing<'a>(&'a self, channel: u64) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            self.client
                .create_typing_trigger(Id::new(channel))
                .await
                .map_err(map_http_error)?;
            Ok(())
        })
    }

    fn message<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        message: u64,
    ) -> BoxFuture<'a, Result<GuildMessage, DiscordError>> {
        Box::pin(async move {
            if let Some(model) = self.cache.message(message)
                && model.id.get() == message
                && model.channel_id.get() == channel
                && model.guild_id.map(Id::get) == Some(guild)
            {
                let content_available = self.message_content_available();
                let bot_user_id = if content_available {
                    None
                } else {
                    Some(self.bot_user_id().await?)
                };
                return to_message(model, guild, content_available, bot_user_id);
            }
            let response = self
                .client
                .message(Id::new(channel), Id::new(message))
                .await
                .map_err(map_http_error)?;
            let model = response
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let message_content_available = self.message_content_available();
            let bot_user_id = if message_content_available {
                None
            } else {
                Some(self.bot_user_id().await?)
            };
            to_message(model, guild, message_content_available, bot_user_id)
        })
    }

    fn read_attachment<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        message: u64,
        attachment: u64,
    ) -> BoxFuture<'a, Result<AttachmentDownload, DiscordError>> {
        Box::pin(async move {
            if !self.message_content_available() {
                return Err(DiscordError::ContentUnavailable);
            }
            let model = self
                .client
                .message(Id::new(channel), Id::new(message))
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            if model.id.get() != message
                || model.channel_id.get() != channel
                || model
                    .guild_id
                    .is_some_and(|message_guild| message_guild.get() != guild)
            {
                return Err(DiscordError::Call(CallError::NotFound));
            }
            let metadata = model
                .attachments
                .into_iter()
                .find(|item| item.id.get() == attachment)
                .ok_or(DiscordError::Call(CallError::NotFound))?;
            if metadata.size > MAX_ATTACHMENT_READ_BYTES as u64 {
                return Err(DiscordError::Call(CallError::LimitExceeded));
            }
            let url = discord_cdn_url(&metadata.url)?;
            let response = self
                .cdn
                .get(url)
                .send()
                .await
                .map_err(map_cdn_request_error)?;
            let status = response.status();
            if status.as_u16() == 404 {
                return Err(DiscordError::Call(CallError::NotFound));
            }
            if !status.is_success() {
                return Err(DiscordError::Upstream(UpstreamError {
                    status: status.as_u16(),
                    code: None,
                    retry_after_ms: None,
                }));
            }

            let mut bytes = Vec::with_capacity(metadata.size as usize);
            let mut body = response.bytes_stream();
            while let Some(chunk) = body.next().await {
                let chunk = chunk.map_err(map_cdn_request_error)?;
                let next_length = bytes
                    .len()
                    .checked_add(chunk.len())
                    .ok_or(DiscordError::Call(CallError::LimitExceeded))?;
                if next_length > MAX_ATTACHMENT_READ_BYTES {
                    return Err(DiscordError::Call(CallError::LimitExceeded));
                }
                if next_length as u64 > metadata.size {
                    return Err(DiscordError::Call(CallError::InvalidResult));
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.len() as u64 != metadata.size {
                return Err(DiscordError::Call(CallError::InvalidResult));
            }

            Ok(AttachmentDownload {
                guild,
                channel,
                message,
                attachment,
                length: metadata.size,
                mime: metadata.content_type,
                bytes,
            })
        })
    }

    fn messages<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        before: Option<u64>,
        limit: u16,
    ) -> BoxFuture<'a, Result<Vec<GuildMessage>, DiscordError>> {
        Box::pin(async move {
            let response = if let Some(before) = before {
                self.client
                    .channel_messages(Id::new(channel))
                    .before(Id::new(before))
                    .limit(limit)
                    .await
            } else {
                self.client
                    .channel_messages(Id::new(channel))
                    .limit(limit)
                    .await
            }
            .map_err(map_http_error)?;
            let models = response
                .models()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let message_content_available = self.message_content_available();
            let bot_user_id = if message_content_available {
                None
            } else {
                Some(self.bot_user_id().await?)
            };
            models
                .into_iter()
                .map(|model| to_message(model, guild, message_content_available, bot_user_id))
                .collect()
        })
    }

    fn delete_message<'a>(
        &'a self,
        channel: u64,
        message: u64,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            self.client
                .delete_message(Id::new(channel), Id::new(message))
                .await
                .map_err(map_http_error)?;
            Ok(())
        })
    }

    fn send_message<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        request: OutboundMessage,
    ) -> BoxFuture<'a, Result<GuildMessage, DiscordError>> {
        Box::pin(async move {
            let embeds = to_twilight_embeds(request.embeds);
            let components = to_twilight_components(request.buttons);
            let attachments = to_twilight_attachments(request.attachments);
            let allowed_mentions = to_twilight_mentions(request.mentions);
            let poll = request.poll.map(to_twilight_poll).transpose()?;
            let sticker_ids = request
                .stickers
                .into_iter()
                .map(Id::new)
                .collect::<Vec<_>>();

            let mut builder = self
                .client
                .create_message(Id::new(channel))
                .allowed_mentions(Some(&allowed_mentions))
                .attachments(&attachments)
                .components(&components)
                .content(&request.text)
                .embeds(&embeds)
                .sticker_ids(&sticker_ids)
                .tts(request.tts);
            if let Some(reply) = request.reply {
                builder = builder.reply(Id::new(reply));
            }
            if let Some(poll) = &poll {
                builder = builder.poll(poll);
            }
            let model = builder
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            to_message(model, guild, true, None)
        })
    }

    fn edit_message<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        message: u64,
        patch: MessageEdit,
    ) -> BoxFuture<'a, Result<GuildMessage, DiscordError>> {
        Box::pin(async move {
            let embeds = patch.embeds.map(to_twilight_embeds);
            let components = patch.buttons.map(to_twilight_components);
            let attachments = to_twilight_attachments(patch.add_attachments);
            let allowed_mentions = patch
                .mentions
                .map(|mentions| to_twilight_mentions(Some(mentions)));
            let keep_attachments = patch
                .keep_attachments
                .map(|ids| ids.into_iter().map(Id::new).collect::<Vec<_>>());

            let mut builder = self
                .client
                .update_message(Id::new(channel), Id::new(message));
            if let Some(text) = &patch.text {
                builder = builder.content(Some(text));
            }
            if let Some(embeds) = embeds.as_deref() {
                builder = builder.embeds(Some(embeds));
            }
            if !attachments.is_empty() {
                builder = builder.attachments(&attachments);
            }
            if let Some(keep) = keep_attachments.as_deref() {
                builder = builder.keep_attachment_ids(keep);
            }
            if let Some(components) = components.as_deref() {
                builder = builder.components(Some(components));
            }
            if let Some(allowed_mentions) = allowed_mentions.as_ref() {
                builder = builder.allowed_mentions(Some(allowed_mentions));
            }
            if let Some(suppress) = patch.suppress_embeds {
                builder = builder.flags(if suppress {
                    MessageFlags::SUPPRESS_EMBEDS
                } else {
                    MessageFlags::empty()
                });
            }
            let model = builder
                .await
                .map_err(map_http_error)?
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            to_message(model, guild, true, None)
        })
    }

    fn add_reaction<'a>(
        &'a self,
        channel: u64,
        message: u64,
        emoji: Emoji,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let reaction = to_reaction_type(&emoji);
            self.client
                .create_reaction(Id::new(channel), Id::new(message), &reaction)
                .await
                .map_err(map_http_error)?;
            Ok(())
        })
    }

    fn remove_own_reaction<'a>(
        &'a self,
        channel: u64,
        message: u64,
        emoji: Emoji,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let reaction = to_reaction_type(&emoji);
            self.client
                .delete_current_user_reaction(Id::new(channel), Id::new(message), &reaction)
                .await
                .map_err(map_http_error)?;
            Ok(())
        })
    }

    fn create_thread<'a>(
        &'a self,
        _: u64,
        channel: u64,
        message: Option<u64>,
        name: &'a str,
        kind: ThreadKind,
        result_kind: ChannelKind,
    ) -> BoxFuture<'a, Result<Channel, DiscordError>> {
        Box::pin(async move {
            let response = if let Some(message) = message {
                if !matches!(
                    (&kind, &result_kind),
                    (
                        ThreadKind::PublicThread,
                        ChannelKind::PublicThread | ChannelKind::AnnouncementThread
                    )
                ) {
                    return Err(DiscordError::Call(CallError::InvalidArgument));
                }
                self.client
                    .create_thread_from_message(Id::new(channel), Id::new(message), name)
                    .await
            } else {
                let channel_kind = match (&kind, &result_kind) {
                    (ThreadKind::PublicThread, ChannelKind::PublicThread) => {
                        ChannelType::PublicThread
                    }
                    (ThreadKind::PrivateThread, ChannelKind::PrivateThread) => {
                        ChannelType::PrivateThread
                    }
                    (ThreadKind::PublicThread, ChannelKind::AnnouncementThread) => {
                        ChannelType::AnnouncementThread
                    }
                    _ => return Err(DiscordError::Call(CallError::InvalidArgument)),
                };
                self.client
                    .create_thread(Id::new(channel), name, channel_kind)
                    .await
            }
            .map_err(map_http_error)?;
            let thread = response
                .model()
                .await
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            to_channel(thread)
        })
    }
}

fn to_reaction_type(emoji: &Emoji) -> RequestReactionType<'_> {
    match emoji {
        Emoji::Unicode(name) => RequestReactionType::Unicode { name },
        Emoji::Custom(id) => RequestReactionType::Custom {
            id: Id::new(*id),
            name: None,
        },
    }
}

async fn edit_interaction_original(
    client: &Client,
    application_id: u64,
    token: &str,
    guild: u64,
    channel: u64,
    patch: ApiEditMessage,
    attachments: Vec<UploadFile>,
) -> Result<Message, DiscordError> {
    let embeds = patch.embeds.map(to_twilight_embeds);
    let components = patch.buttons.map(to_twilight_components);
    let attachments = to_twilight_attachments(attachments);
    let allowed_mentions = patch
        .mentions
        .map(|mentions| to_twilight_mentions(Some(mentions)));
    let mut keep_attachments = patch.keep_attachments.map(|ids| {
        ids.into_iter()
            .map(Id::<AttachmentMarker>::new)
            .collect::<Vec<_>>()
    });

    let interaction = client.interaction(Id::<ApplicationMarker>::new(application_id));
    if keep_attachments.is_none() && !attachments.is_empty() {
        let existing = interaction
            .response(token)
            .await
            .map_err(map_http_error)?
            .model()
            .await
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        if existing.channel_id.get() != channel {
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
        keep_attachments = Some(
            existing
                .attachments
                .iter()
                .map(|attachment| attachment.id)
                .collect(),
        );
    }
    let mut request = interaction.update_response(token);
    if let Some(text) = patch.text.as_deref() {
        request = request.content(Some(text));
    }
    if let Some(embeds) = embeds.as_deref() {
        request = request.embeds(Some(embeds));
    }
    if !attachments.is_empty() {
        request = request.attachments(&attachments);
    }
    if let Some(keep_attachments) = keep_attachments.as_deref() {
        request = request.keep_attachment_ids(keep_attachments);
    }
    if let Some(components) = components.as_deref() {
        request = request.components(Some(components));
    }
    if let Some(allowed_mentions) = allowed_mentions.as_ref() {
        request = request.allowed_mentions(Some(allowed_mentions));
    }
    if let Some(suppress) = patch.suppress_embeds {
        request = request.flags(if suppress {
            MessageFlags::SUPPRESS_EMBEDS
        } else {
            MessageFlags::empty()
        });
    }
    let model = request
        .await
        .map_err(map_http_error)?
        .model()
        .await
        .map_err(|_| DiscordError::Call(CallError::Internal))?;
    let result = to_message(model, guild, true, None)?;
    if result.message.channel != channel {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(result.message)
}

fn interaction_response_data(
    text: String,
    embeds: Vec<Embed>,
    buttons: Vec<Vec<Button>>,
    mentions: Option<wit::nelfie::api::discord_types::MentionPolicy>,
    attachments: Vec<UploadFile>,
    ephemeral: bool,
) -> Result<TwilightInteractionResponseData, DiscordError> {
    let embeds = to_twilight_embeds(embeds);
    let components = to_twilight_components(buttons);
    let attachments = to_twilight_attachments(attachments);
    validate_interaction_message(Some(&text), Some(&embeds), Some(&components), &attachments)?;
    Ok(TwilightInteractionResponseData {
        allowed_mentions: Some(to_twilight_mentions(mentions)),
        attachments: (!attachments.is_empty()).then_some(attachments),
        components: (!components.is_empty()).then_some(components),
        content: Some(text),
        embeds: (!embeds.is_empty()).then_some(embeds),
        flags: ephemeral.then_some(MessageFlags::EPHEMERAL),
        ..TwilightInteractionResponseData::default()
    })
}

fn validate_interaction_message(
    text: Option<&str>,
    embeds: Option<&[TwilightEmbed]>,
    components: Option<&[TwilightComponent]>,
    attachments: &[TwilightAttachment],
) -> Result<(), DiscordError> {
    if let Some(text) = text {
        validate_message::content(text)
            .map_err(|_| DiscordError::Call(CallError::InvalidArgument))?;
    }
    if let Some(embeds) = embeds {
        validate_message::embeds(embeds)
            .map_err(|_| DiscordError::Call(CallError::InvalidArgument))?;
    }
    if let Some(components) = components {
        validate_message::components(components, false)
            .map_err(|_| DiscordError::Call(CallError::InvalidArgument))?;
    }
    for attachment in attachments {
        validate_message::attachment(attachment)
            .map_err(|_| DiscordError::Call(CallError::InvalidArgument))?;
    }
    Ok(())
}

#[allow(deprecated)]
fn to_twilight_command_options(
    definition: &ApiCommandDefinition,
) -> Result<Vec<CommandOption>, DiscordError> {
    if !definition.arguments.is_empty() {
        return Ok(definition
            .arguments
            .iter()
            .map(to_twilight_argument_option)
            .collect());
    }

    let mut options = Vec::new();
    let mut groups = BTreeMap::<String, Vec<CommandOption>>::new();
    for subcommand in &definition.subcommands {
        match subcommand.path.as_slice() {
            [name] => options.push(CommandOption {
                options: Some(
                    subcommand
                        .arguments
                        .iter()
                        .map(to_twilight_argument_option)
                        .collect(),
                ),
                ..empty_command_option(
                    name.clone(),
                    subcommand.description.clone(),
                    CommandOptionType::SubCommand,
                )
            }),
            [group, name] => groups
                .entry(group.clone())
                .or_default()
                .push(CommandOption {
                    options: Some(
                        subcommand
                            .arguments
                            .iter()
                            .map(to_twilight_argument_option)
                            .collect(),
                    ),
                    ..empty_command_option(
                        name.clone(),
                        subcommand.description.clone(),
                        CommandOptionType::SubCommand,
                    )
                }),
            _ => return Err(DiscordError::Call(CallError::InvalidResult)),
        }
    }
    let descriptions = definition
        .groups
        .iter()
        .map(|group| (group.name.as_str(), group.description.as_str()))
        .collect::<BTreeMap<_, _>>();
    for (name, children) in groups {
        let description = descriptions
            .get(name.as_str())
            .ok_or(DiscordError::Call(CallError::InvalidResult))?;
        options.push(CommandOption {
            options: Some(children),
            ..empty_command_option(
                name,
                (*description).to_owned(),
                CommandOptionType::SubCommandGroup,
            )
        });
    }
    Ok(options)
}

fn to_twilight_argument_option(argument: &ApiArgumentSpec) -> CommandOption {
    let kind = match argument.kind {
        ApiArgumentKind::Text => CommandOptionType::String,
        ApiArgumentKind::Integer => CommandOptionType::Integer,
        ApiArgumentKind::Number => CommandOptionType::Number,
        ApiArgumentKind::Boolean => CommandOptionType::Boolean,
        ApiArgumentKind::User => CommandOptionType::User,
        ApiArgumentKind::Channel => CommandOptionType::Channel,
        ApiArgumentKind::Role => CommandOptionType::Role,
        ApiArgumentKind::Attachment => CommandOptionType::Attachment,
    };
    CommandOption {
        autocomplete: argument.autocomplete.then_some(true),
        choices: (!argument.choices.is_empty()).then(|| {
            argument
                .choices
                .iter()
                .map(|choice| CommandOptionChoice {
                    name: choice.name.clone(),
                    name_localizations: None,
                    value: match &choice.value {
                        ApiCommandChoiceValue::Text(value) => {
                            CommandOptionChoiceValue::String(value.clone())
                        }
                        ApiCommandChoiceValue::Integer(value) => {
                            CommandOptionChoiceValue::Integer(*value)
                        }
                        ApiCommandChoiceValue::Number(value) => {
                            CommandOptionChoiceValue::Number(*value)
                        }
                    },
                })
                .collect()
        }),
        required: Some(argument.required),
        ..empty_command_option(argument.name.clone(), argument.description.clone(), kind)
    }
}

fn to_twilight_command_choices(choices: Vec<ApiCommandChoice>) -> Vec<CommandOptionChoice> {
    choices
        .into_iter()
        .map(|choice| CommandOptionChoice {
            name: choice.name,
            name_localizations: None,
            value: match choice.value {
                ApiCommandChoiceValue::Text(value) => CommandOptionChoiceValue::String(value),
                ApiCommandChoiceValue::Integer(value) => CommandOptionChoiceValue::Integer(value),
                ApiCommandChoiceValue::Number(value) => CommandOptionChoiceValue::Number(value),
            },
        })
        .collect()
}

fn empty_command_option(
    name: String,
    description: String,
    kind: CommandOptionType,
) -> CommandOption {
    CommandOption {
        autocomplete: None,
        channel_types: None,
        choices: None,
        description,
        description_localizations: None,
        kind,
        max_length: None,
        max_value: None,
        min_length: None,
        min_value: None,
        name,
        name_localizations: None,
        options: None,
        file_types: None,
        required: None,
    }
}

#[allow(deprecated)]
fn to_twilight_modal_components(form: &ApiModal) -> Vec<TwilightComponent> {
    form.fields
        .iter()
        .map(|field| {
            TwilightComponent::Label(TwilightLabel {
                component: Box::new(TwilightComponent::TextInput(TwilightTextInput {
                    custom_id: field.id.clone(),
                    id: None,
                    label: None,
                    max_length: field.max_length,
                    min_length: None,
                    placeholder: None,
                    required: Some(field.required),
                    style: if field.paragraph {
                        TwilightTextInputStyle::Paragraph
                    } else {
                        TwilightTextInputStyle::Short
                    },
                    value: None,
                })),
                description: None,
                id: None,
                label: field.label.clone(),
            })
        })
        .collect()
}

fn resolved_interaction_attachments(
    data: &InteractionData,
) -> Option<&HashMap<Id<AttachmentMarker>, TwilightChannelAttachment>> {
    match data {
        InteractionData::ApplicationCommand(data) => {
            data.resolved.as_ref().map(|resolved| &resolved.attachments)
        }
        InteractionData::MessageComponent(data) => {
            data.resolved.as_ref().map(|resolved| &resolved.attachments)
        }
        InteractionData::ModalSubmit(data) => {
            data.resolved.as_ref().map(|resolved| &resolved.attachments)
        }
        _ => None,
    }
}

fn to_twilight_attachments(files: Vec<UploadFile>) -> Vec<TwilightAttachment> {
    files
        .into_iter()
        .enumerate()
        .map(|(index, file)| TwilightAttachment::from_bytes(file.name, file.bytes, index as u64))
        .collect()
}

fn to_twilight_embeds(embeds: Vec<Embed>) -> Vec<TwilightEmbed> {
    embeds
        .into_iter()
        .map(|embed| TwilightEmbed {
            author: None,
            color: embed.rgb,
            description: embed.description,
            fields: embed
                .fields
                .into_iter()
                .map(|field| TwilightEmbedField {
                    inline: field.inline,
                    name: field.name,
                    value: field.value,
                })
                .collect(),
            flags: None,
            footer: None,
            image: None,
            kind: "rich".to_owned(),
            provider: None,
            thumbnail: None,
            timestamp: None,
            title: embed.title,
            url: embed.url,
            video: None,
        })
        .collect()
}

fn to_twilight_components(rows: Vec<Vec<Button>>) -> Vec<TwilightComponent> {
    rows.into_iter()
        .map(|buttons| {
            TwilightComponent::ActionRow(TwilightActionRow {
                components: buttons
                    .into_iter()
                    .map(|button| {
                        let (style, custom_id, url) = match button.target {
                            ButtonTarget::CustomId(id) => {
                                (TwilightButtonStyle::Primary, Some(id), None)
                            }
                            ButtonTarget::Url(url) => (TwilightButtonStyle::Link, None, Some(url)),
                        };
                        TwilightComponent::Button(TwilightButton {
                            custom_id,
                            disabled: button.disabled,
                            emoji: None,
                            id: None,
                            label: Some(button.label),
                            sku_id: None,
                            style,
                            url,
                        })
                    })
                    .collect(),
                id: None,
            })
        })
        .collect()
}

fn to_twilight_mentions(
    mentions: Option<wit::nelfie::api::discord_types::MentionPolicy>,
) -> AllowedMentions {
    let Some(mentions) = mentions else {
        return AllowedMentions::default();
    };
    AllowedMentions {
        parse: if mentions.everyone {
            vec![MentionType::Everyone]
        } else {
            Vec::new()
        },
        replied_user: mentions.replied_user,
        roles: mentions
            .roles
            .into_iter()
            .map(Id::<RoleMarker>::new)
            .collect(),
        users: mentions
            .users
            .into_iter()
            .map(Id::<UserMarker>::new)
            .collect(),
    }
}

fn to_twilight_poll(poll: Poll) -> Result<TwilightPoll, DiscordError> {
    let now_micros = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| DiscordError::Call(CallError::Internal))?
        .as_micros();
    let now_micros =
        i64::try_from(now_micros).map_err(|_| DiscordError::Call(CallError::Internal))?;
    let expiry_micros = now_micros
        .checked_add(i64::from(poll.duration_hours) * 3_600_000_000)
        .ok_or(DiscordError::Call(CallError::InvalidArgument))?;
    let expiry = Timestamp::from_micros(expiry_micros)
        .map_err(|_| DiscordError::Call(CallError::InvalidArgument))?;
    let answers = poll
        .answers
        .into_iter()
        .enumerate()
        .map(|(index, text)| TwilightPollAnswer {
            answer_id: (index + 1) as u8,
            poll_media: PollMedia {
                emoji: None,
                text: Some(text),
            },
        })
        .collect();
    Ok(TwilightPoll {
        answers,
        allow_multiselect: poll.allow_multiple,
        expiry: Some(expiry),
        layout_type: PollLayoutType::Default,
        question: PollMedia {
            emoji: None,
            text: Some(poll.question),
        },
        results: None,
    })
}

fn message_content_available(confirmed: Option<&Intents>) -> bool {
    confirmed.is_some_and(|intents| intents.contains(Intents::MESSAGE_CONTENT))
}

fn guild_members_available(confirmed: Option<&Intents>) -> bool {
    confirmed.is_some_and(|intents| intents.contains(Intents::GUILD_MEMBERS))
}

fn to_member(guild: u64, member: TwilightGuildMember) -> wit::nelfie::api::discord_types::Member {
    wit::nelfie::api::discord_types::Member {
        guild,
        user: wit::nelfie::api::discord_types::User {
            id: member.user.id.get(),
            name: member.user.name,
            global_name: member.user.global_name,
            bot: member.user.bot,
        },
        nick: member.nick,
        roles: member.roles.into_iter().map(|role| role.get()).collect(),
        joined_at_ms: member
            .joined_at
            .and_then(|joined| u64::try_from(joined.as_micros() / 1_000).ok()),
        avatar_hash: member.avatar.map(|hash| hash.to_string()),
        banner_hash: member.banner.map(|hash| hash.to_string()),
        avatar_decoration_hash: member
            .avatar_decoration_data
            .map(|decoration| decoration.asset.to_string()),
    }
}

fn gate_message_body<T>(available: bool, make_body: impl FnOnce() -> Option<T>) -> Option<T> {
    available.then(make_body).flatten()
}

fn to_message(
    message: TwilightMessage,
    guild: u64,
    message_content_available: bool,
    bot_user_id: Option<u64>,
) -> Result<GuildMessage, DiscordError> {
    if message
        .guild_id
        .is_some_and(|message_guild| message_guild.get() != guild)
    {
        return Err(DiscordError::Call(CallError::NotFound));
    }
    let bot_mentioned = bot_user_id.is_some_and(|bot_user_id| {
        message
            .mentions
            .iter()
            .any(|mention| mention.id.get() == bot_user_id)
    });
    let reactions = message
        .reactions
        .into_iter()
        .map(|reaction| MessageReaction {
            emoji: match reaction.emoji {
                EmojiReactionType::Custom { id, .. } => ReactionEmoji::Custom(id.get()),
                EmojiReactionType::Unicode { name } => ReactionEmoji::Unicode(name),
            },
            count: reaction.count,
            me: reaction.me,
        })
        .collect();
    let timestamp_micros = message.timestamp.as_micros();
    let created_at_ms = match u64::try_from(timestamp_micros / 1_000) {
        Ok(value) => value,
        Err(_) => {
            tracing::error!(
                timestamp_micros,
                "Discord message send returned an invalid timestamp"
            );
            return Err(DiscordError::Call(CallError::InvalidResult));
        }
    };
    let embeds = message
        .embeds
        .into_iter()
        .map(|embed| Embed {
            title: embed.title,
            description: embed.description,
            url: embed.url,
            rgb: embed.color,
            fields: embed
                .fields
                .into_iter()
                .map(|field| EmbedField {
                    name: field.name,
                    value: field.value,
                    inline: field.inline,
                })
                .collect(),
        })
        .collect::<Vec<_>>();
    let attachments = message
        .attachments
        .into_iter()
        .map(|attachment| Attachment {
            id: attachment.id.get(),
            name: attachment.filename,
            length: attachment.size,
            mime: attachment.content_type,
        })
        .collect::<Vec<_>>();
    let buttons = button_rows(&message.components);
    let poll = message.poll.map(|poll| to_poll(poll, timestamp_micros));
    let body = gate_message_body(message_content_available || bot_mentioned, || {
        to_body(message.content, embeds, attachments, buttons, poll)
    });

    Ok(GuildMessage {
        guild,
        reactions,
        message: Message {
            id: message.id.get(),
            channel: message.channel_id.get(),
            author: wit::nelfie::api::discord_types::User {
                id: message.author.id.get(),
                name: message.author.name,
                global_name: message.author.global_name,
                bot: message.author.bot,
            },
            created_at_ms,
            body,
        },
    })
}

fn to_body(
    text: String,
    embeds: Vec<Embed>,
    attachments: Vec<Attachment>,
    buttons: Vec<Vec<Button>>,
    poll: Option<Poll>,
) -> Option<MessageBody> {
    (!text.is_empty()
        || !embeds.is_empty()
        || !attachments.is_empty()
        || !buttons.is_empty()
        || poll.is_some())
    .then_some(MessageBody {
        text,
        embeds,
        attachments,
        buttons,
        poll,
    })
}

fn button_rows(components: &[TwilightComponent]) -> Vec<Vec<Button>> {
    components
        .iter()
        .filter_map(|component| match component {
            TwilightComponent::ActionRow(row) => {
                let buttons = row
                    .components
                    .iter()
                    .filter_map(to_button_component)
                    .collect::<Vec<_>>();
                (!buttons.is_empty()).then_some(buttons)
            }
            TwilightComponent::Button(button) => to_button(button).map(|button| vec![button]),
            _ => None,
        })
        .collect()
}

fn to_button(button: &TwilightButton) -> Option<Button> {
    let target = if let Some(custom_id) = &button.custom_id {
        ButtonTarget::CustomId(custom_id.clone())
    } else if let Some(url) = &button.url {
        ButtonTarget::Url(url.clone())
    } else {
        return None;
    };
    Some(Button {
        label: button.label.clone().unwrap_or_default(),
        target,
        disabled: button.disabled,
    })
}

fn to_button_component(component: &TwilightComponent) -> Option<Button> {
    match component {
        TwilightComponent::Button(button) => to_button(button),
        _ => None,
    }
}

fn to_poll(poll: twilight_model::poll::Poll, message_timestamp_micros: i64) -> Poll {
    let answers = poll
        .answers
        .into_iter()
        .map(|answer| {
            answer
                .poll_media
                .text
                .or_else(|| answer.poll_media.emoji.and_then(|emoji| emoji.name))
                .unwrap_or_default()
        })
        .collect();
    let duration_hours = poll.expiry.map_or(0, |expiry| {
        let micros = expiry
            .as_micros()
            .saturating_sub(message_timestamp_micros)
            .max(0);
        let hours = micros.saturating_add(3_599_999_999) / 3_600_000_000;
        u16::try_from(hours.min(i64::from(u16::MAX))).unwrap_or(u16::MAX)
    });
    Poll {
        question: poll.question.text.unwrap_or_default(),
        answers,
        duration_hours,
        allow_multiple: poll.allow_multiselect,
    }
}

fn to_channel(channel: TwilightChannel) -> Result<Channel, DiscordError> {
    let guild = channel
        .guild_id
        .map(|guild| guild.get())
        .ok_or(DiscordError::Call(CallError::NotFound))?;
    Ok(Channel {
        id: channel.id.get(),
        guild,
        name: channel.name.unwrap_or_default(),
        kind: channel_kind(channel.kind),
        position: channel.position,
        parent: channel.parent_id.map(|id| id.get()),
        topic: channel.topic,
    })
}

fn channel_kind(kind: ChannelType) -> ChannelKind {
    match kind {
        ChannelType::GuildText => ChannelKind::Text,
        ChannelType::GuildAnnouncement => ChannelKind::Announcement,
        ChannelType::GuildVoice => ChannelKind::Voice,
        ChannelType::GuildStageVoice => ChannelKind::Stage,
        ChannelType::GuildCategory => ChannelKind::Category,
        ChannelType::GuildForum => ChannelKind::Forum,
        ChannelType::GuildMedia => ChannelKind::Media,
        ChannelType::AnnouncementThread => ChannelKind::AnnouncementThread,
        ChannelType::PublicThread => ChannelKind::PublicThread,
        ChannelType::PrivateThread => ChannelKind::PrivateThread,
        other => ChannelKind::Other(other.into()),
    }
}

fn map_http_error(error: twilight_http::Error) -> DiscordError {
    match error.kind() {
        ErrorType::Validation => DiscordError::Call(CallError::InvalidArgument),
        ErrorType::Response { status, .. } => DiscordError::Upstream(UpstreamError {
            status: status.get(),
            code: None,
            retry_after_ms: None,
        }),
        ErrorType::Unauthorized => DiscordError::Upstream(UpstreamError {
            status: 401,
            code: None,
            retry_after_ms: None,
        }),
        ErrorType::RequestTimedOut => DiscordError::Call(CallError::Timeout),
        ErrorType::RequestCanceled => DiscordError::Call(CallError::Cancelled),
        _ => DiscordError::Call(CallError::Internal),
    }
}

pub(crate) fn discord_cdn_url(raw: &str) -> Result<Url, DiscordError> {
    let url = Url::parse(raw).map_err(|_| DiscordError::Call(CallError::InvalidResult))?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("cdn.discordapp.com" | "media.discordapp.net")
        )
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|port| port != 443)
    {
        return Err(DiscordError::Call(CallError::InvalidResult));
    }
    Ok(url)
}

fn map_cdn_request_error(error: reqwest::Error) -> DiscordError {
    if error.is_timeout() {
        DiscordError::Call(CallError::Timeout)
    } else {
        DiscordError::Call(CallError::Unavailable)
    }
}

fn is_not_found(error: &twilight_http::Error) -> bool {
    matches!(error.kind(), ErrorType::Response { status, .. } if status.get() == 404)
}

fn map_permission_error(error: super::discord_permissions::PermissionError) -> DiscordError {
    use super::discord_permissions::PermissionError;
    match error {
        PermissionError::MissingPluginRole => DiscordError::Call(CallError::NotFound),
        PermissionError::UnknownOverwrite => DiscordError::Call(CallError::PermissionDenied),
        PermissionError::InvalidContext
        | PermissionError::MissingEveryoneRole
        | PermissionError::MissingBotRole => DiscordError::Call(CallError::Internal),
    }
}

#[cfg(test)]
mod tests {
    use twilight_model::channel::ChannelType;
    use twilight_model::gateway::Intents;

    use super::{
        cached_or, channel_kind, discord_cdn_url, gate_message_body, guild_members_available,
        message_content_available, to_body,
    };
    use crate::plugin::execution::wit::nelfie::api::discord_types::ChannelKind;

    #[test]
    fn maps_known_and_future_channel_types() {
        assert!(matches!(
            channel_kind(ChannelType::GuildText),
            ChannelKind::Text
        ));
        assert!(matches!(
            channel_kind(ChannelType::AnnouncementThread),
            ChannelKind::AnnouncementThread
        ));
        assert!(matches!(
            channel_kind(ChannelType::PublicThread),
            ChannelKind::PublicThread
        ));
        assert!(matches!(
            channel_kind(ChannelType::Unknown(91)),
            ChannelKind::Other(91)
        ));
    }

    #[test]
    fn omitted_message_content_is_not_exposed_as_an_empty_body() {
        assert!(to_body(String::new(), Vec::new(), Vec::new(), Vec::new(), None).is_none());
        assert!(to_body("hello".to_owned(), Vec::new(), Vec::new(), Vec::new(), None).is_some());
    }

    #[test]
    fn message_body_requires_confirmed_message_content_intent() {
        assert!(!message_content_available(None));
        assert!(!message_content_available(Some(&Intents::GUILDS)));
        assert!(message_content_available(Some(&Intents::MESSAGE_CONTENT)));
        assert_eq!(gate_message_body(false, || Some("body")), None);
        assert_eq!(gate_message_body(true, || Some("body")), Some("body"));
    }

    #[test]
    fn member_search_requires_the_confirmed_members_intent() {
        assert!(!guild_members_available(None));
        assert!(!guild_members_available(Some(&Intents::GUILDS)));
        assert!(guild_members_available(Some(&Intents::GUILD_MEMBERS)));
    }

    #[tokio::test]
    async fn cached_reads_skip_rest_and_misses_use_the_existing_fallback() {
        let mut fallback_calls = 0;
        let value = cached_or(Some(7), || async {
            fallback_calls += 1;
            Ok::<_, ()>(9)
        })
        .await;
        assert_eq!(value, Ok(7));
        assert_eq!(fallback_calls, 0);

        let value = cached_or(None, || async {
            fallback_calls += 1;
            Ok::<_, ()>(9)
        })
        .await;
        assert_eq!(value, Ok(9));
        assert_eq!(fallback_calls, 1);
    }

    #[test]
    fn attachment_urls_are_limited_to_discord_cdn_hosts() {
        assert!(discord_cdn_url("https://cdn.discordapp.com/attachments/a/b/file.png").is_ok());
        assert!(discord_cdn_url("https://media.discordapp.net/attachments/a/b/file.png").is_ok());
        assert!(discord_cdn_url("http://cdn.discordapp.com/attachments/a/b/file.png").is_err());
        assert!(discord_cdn_url("https://example.com/attachments/a/b/file.png").is_err());
        assert!(
            discord_cdn_url("https://user@cdn.discordapp.com/attachments/a/b/file.png").is_err()
        );
        assert!(
            discord_cdn_url("https://cdn.discordapp.com:444/attachments/a/b/file.png").is_err()
        );
    }
}
