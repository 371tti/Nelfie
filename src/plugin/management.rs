use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use futures_util::StreamExt;
use twilight_http::Client;
use twilight_model::application::command::{
    Command, CommandOption, CommandOptionChoice, CommandOptionChoiceValue, CommandOptionType,
    CommandType,
};
use twilight_model::application::interaction::application_command::{
    CommandData, CommandDataOption, CommandOptionValue,
};
use twilight_model::application::interaction::{
    Interaction as GatewayInteraction, InteractionContextType, InteractionData, InteractionType,
    modal::ModalInteractionComponent,
};
use twilight_model::channel::message::{
    AllowedMentions, MessageFlags,
    component::{ActionRow, Button, ButtonStyle, Component, TextInput, TextInputStyle},
    embed::{Embed, EmbedField, EmbedFooter},
};
use twilight_model::guild::Permissions;
use twilight_model::http::interaction::InteractionResponseType;
use twilight_model::http::interaction::{InteractionResponse, InteractionResponseData};
use twilight_model::id::{Id, marker::AttachmentMarker};
use twilight_model::oauth::team::TeamMembershipState;
use twilight_model::oauth::{Application, ApplicationIntegrationType};

use super::catalog::approval_scope_matches;
use super::execution::RunningPlugin;
use super::message::{detail_description, readable_text};
use super::{Administrator, Approval, Binding, InstanceId, PluginStatus, Registry};

const COMMAND_NAME: &str = "plugin";
const HTTP_SEND_SCOPE: &str = "core.wasi.http.client.send";
const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;
const LIST_PAGE_SIZE: usize = 5;
const LIST_PAGE_PREFIX: &str = "nelfie:plugin:list:";
const APPROVAL_PREFIX: &str = "nelfie:plugin:approval:";
const SETTINGS_MODAL_PREFIX: &str = "nelfie:plugin:settings:";
const CARD_FIELD_PREFIX: &str = "\u{001f}card:";
const COLOR_INFO: u32 = 0x5865f2;
const COLOR_SUCCESS: u32 = 0x57f287;
const COLOR_ERROR: u32 = 0xed4245;
const PLUGIN_ROLE_PERMISSIONS: &[(&str, Permissions)] = &[
    ("VIEW_CHANNEL", Permissions::VIEW_CHANNEL),
    ("READ_MESSAGE_HISTORY", Permissions::READ_MESSAGE_HISTORY),
    ("SEND_MESSAGES", Permissions::SEND_MESSAGES),
    (
        "SEND_MESSAGES_IN_THREADS",
        Permissions::SEND_MESSAGES_IN_THREADS,
    ),
    ("ATTACH_FILES", Permissions::ATTACH_FILES),
    ("EMBED_LINKS", Permissions::EMBED_LINKS),
    ("MENTION_EVERYONE", Permissions::MENTION_EVERYONE),
    ("USE_EXTERNAL_EMOJIS", Permissions::USE_EXTERNAL_EMOJIS),
    ("USE_EXTERNAL_STICKERS", Permissions::USE_EXTERNAL_STICKERS),
    ("ADD_REACTIONS", Permissions::ADD_REACTIONS),
    ("MANAGE_MESSAGES", Permissions::MANAGE_MESSAGES),
    ("MANAGE_THREADS", Permissions::MANAGE_THREADS),
    ("CREATE_PUBLIC_THREADS", Permissions::CREATE_PUBLIC_THREADS),
    (
        "CREATE_PRIVATE_THREADS",
        Permissions::CREATE_PRIVATE_THREADS,
    ),
    ("CONNECT", Permissions::CONNECT),
    ("SPEAK", Permissions::SPEAK),
    ("KICK_MEMBERS", Permissions::KICK_MEMBERS),
    ("BAN_MEMBERS", Permissions::BAN_MEMBERS),
    ("SEND_POLLS", Permissions::SEND_POLLS),
    ("SEND_TTS_MESSAGES", Permissions::SEND_TTS_MESSAGES),
];

pub type RunningPlugins = Arc<tokio::sync::Mutex<BTreeMap<InstanceId, RunningPlugin>>>;

struct ManagementResponse {
    embeds: Vec<Embed>,
    components: Vec<Component>,
}

impl ManagementResponse {
    fn card(title: &str, description: &str, color: u32) -> Self {
        Self {
            embeds: vec![embed(title, description, color, Vec::new())],
            components: Vec::new(),
        }
    }

    fn error(description: &str) -> Self {
        Self::card(
            "Plugin操作を完了できませんでした",
            &format!("処理を完了できませんでした。\n\n### 詳細情報\n{description}"),
            COLOR_ERROR,
        )
    }

    fn interaction_data(&self) -> InteractionResponseData {
        InteractionResponseData {
            allowed_mentions: Some(AllowedMentions::default()),
            components: Some(self.components.clone()),
            embeds: Some(self.rendered_embeds()),
            ..InteractionResponseData::default()
        }
    }

    fn rendered_embeds(&self) -> Vec<Embed> {
        self.embeds
            .iter()
            .cloned()
            .map(|mut embed| {
                if !embed.fields.is_empty() {
                    let fields = std::mem::take(&mut embed.fields);
                    let items = fields.iter().map(|field| {
                        let card_title = field.name.strip_prefix(CARD_FIELD_PREFIX);
                        (
                            card_title.unwrap_or(&field.name).to_owned(),
                            field.value.clone(),
                            card_title.is_some(),
                        )
                    });
                    let description =
                        detail_description(embed.description.as_deref().unwrap_or_default(), items);
                    if description.chars().count() <= 4_096 {
                        embed.description = Some(description);
                    } else {
                        embed.fields = fields
                            .into_iter()
                            .map(|mut field| {
                                if let Some(name) = field.name.strip_prefix(CARD_FIELD_PREFIX) {
                                    field.name = name.to_owned();
                                }
                                field.value = readable_text(&field.value);
                                field
                            })
                            .collect();
                    }
                }
                embed
            })
            .collect()
    }
}

#[derive(Clone)]
struct GuildInfo {
    id: u64,
    name: String,
    owner_id: u64,
}

impl ManagementResponse {
    fn add_guild_context(&mut self, guild: &GuildInfo) {
        let footer = guild_footer(guild);
        for embed in &mut self.embeds {
            embed.footer = Some(footer.clone());
        }
    }
}

fn guild_footer(guild: &GuildInfo) -> EmbedFooter {
    EmbedFooter {
        icon_url: None,
        proxy_icon_url: None,
        text: format!("Guild: {} · ID: {}", safe_text(&guild.name), guild.id),
    }
}

fn embed(title: &str, description: &str, color: u32, fields: Vec<EmbedField>) -> Embed {
    let title = clip_chars(&safe_text(title), 256);
    let description = clip_chars(&readable_text(description), 4_096);
    Embed {
        author: None,
        color: Some(color),
        description: Some(description),
        fields,
        flags: None,
        footer: None,
        image: None,
        kind: "rich".to_owned(),
        provider: None,
        thumbnail: None,
        timestamp: None,
        title: Some(title),
        url: None,
        video: None,
    }
}

fn field(name: String, value: String, inline: bool) -> EmbedField {
    EmbedField {
        name: clip_chars(&safe_text(&name), 256),
        value: clip_chars(&readable_text(&value), 1_024),
        inline,
    }
}

fn card_field(name: String, value: String) -> EmbedField {
    let mut field = field(name, value, false);
    field.name = format!("{CARD_FIELD_PREFIX}{}", field.name);
    field
}

fn collection_field(name: String, value: String, count: usize) -> EmbedField {
    if count > 1 {
        card_field(name, value)
    } else {
        field(name, value, false)
    }
}

pub(crate) struct PluginManagement {
    registry: Arc<Mutex<Registry>>,
    client: Arc<Client>,
    command_id: u64,
    bot_admins: BTreeSet<u64>,
    guild_names: tokio::sync::RwLock<BTreeMap<u64, String>>,
    running: RunningPlugins,
    ready: Arc<AtomicBool>,
    serial: tokio::sync::Mutex<()>,
}

impl PluginManagement {
    pub(crate) async fn start(
        registry: Arc<Mutex<Registry>>,
        client: Arc<Client>,
        application: Application,
        running: RunningPlugins,
        ready: Arc<AtomicBool>,
    ) -> Result<Arc<Self>> {
        let bot_admins = bot_admins(&application)?;
        ensure!(
            !bot_admins.is_empty(),
            "no Bot administrator is configured; set NELFIE_BOT_ADMIN_IDS"
        );
        // Validate the emergency administrator configuration before changing
        // any global application commands.
        let command_id = sync_command(&client, &application).await?;
        registry
            .lock()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?
            .set_bot_admins(bot_admins.clone());
        let management = Arc::new(Self {
            registry,
            client,
            command_id,
            bot_admins,
            guild_names: tokio::sync::RwLock::new(BTreeMap::new()),
            running,
            ready,
            serial: tokio::sync::Mutex::new(()),
        });
        let guilds = management
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("plugin registry lock poisoned"))?
            .plugin_guild_ids();
        let cache = Arc::clone(&management);
        tokio::spawn(async move {
            for guild in guilds {
                let _ = cache.guild_info(guild).await;
            }
        });
        Ok(management)
    }

    pub(crate) fn handles(&self, interaction: &GatewayInteraction) -> bool {
        match interaction.data.as_ref() {
            Some(InteractionData::ApplicationCommand(data)) => {
                data.name == COMMAND_NAME && data.id.get() == self.command_id
            }
            Some(InteractionData::MessageComponent(data)) => {
                data.custom_id.starts_with(LIST_PAGE_PREFIX)
                    || data.custom_id.starts_with(APPROVAL_PREFIX)
            }
            Some(InteractionData::ModalSubmit(data)) => {
                data.custom_id.starts_with(SETTINGS_MODAL_PREFIX)
            }
            _ => false,
        }
    }

    pub(crate) async fn handle(&self, interaction: GatewayInteraction) {
        if interaction.kind == InteractionType::ApplicationCommandAutocomplete {
            self.handle_autocomplete(&interaction).await;
            return;
        }
        if let Some(InteractionData::MessageComponent(data)) = interaction.data.as_ref() {
            let custom_id = data.custom_id.clone();
            if custom_id.starts_with(LIST_PAGE_PREFIX) {
                self.handle_list_page(&interaction, &custom_id).await;
            } else {
                self.handle_approval_button(&interaction, &custom_id).await;
            }
            return;
        }
        if let Some(InteractionData::ModalSubmit(data)) = interaction.data.as_ref() {
            if data.custom_id.starts_with(SETTINGS_MODAL_PREFIX) {
                self.handle_settings_submit(&interaction).await;
            }
            return;
        }
        if command_action(&interaction) == Some("settings") {
            self.open_settings_modal(&interaction).await;
            return;
        }
        if let Err(error) = self.defer(&interaction).await {
            tracing::warn!(?error, "failed to acknowledge /plugin interaction");
            return;
        }

        if !self.ready.load(Ordering::Acquire) {
            let mut response = ManagementResponse::error(
                "Nelfieの起動処理中です。少し待ってから再実行してください。",
            );
            self.decorate_response(&interaction, &mut response).await;
            if let Err(error) = self.respond(&interaction, &response).await {
                tracing::warn!(
                    ?error,
                    "failed to respond to a startup-time /plugin interaction"
                );
            }
            return;
        }

        let result = {
            let _serial = self.serial.lock().await;
            self.execute(&interaction).await
        };
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(?error, "plugin management request failed");
                ManagementResponse::error(&error.to_string())
            }
        };
        self.decorate_response(&interaction, &mut response).await;
        if let Err(error) = self.respond(&interaction, &response).await {
            tracing::warn!(?error, "failed to send /plugin response");
        }
    }

    async fn decorate_response(
        &self,
        interaction: &GatewayInteraction,
        response: &mut ManagementResponse,
    ) {
        if let Some(guild) = response_guild_id(interaction)
            && let Ok(guild) = self.guild_info(guild).await
        {
            response.add_guild_context(&guild);
        }
    }

    async fn decorate_response_from_cache(
        &self,
        interaction: &GatewayInteraction,
        response: &mut ManagementResponse,
    ) {
        if let Some(guild) = response_guild_id(interaction)
            && let Some(name) = self.guild_names.read().await.get(&guild).cloned()
        {
            response.add_guild_context(&GuildInfo {
                id: guild,
                name,
                owner_id: 0,
            });
        }
    }

    async fn handle_autocomplete(&self, interaction: &GatewayInteraction) {
        let choices = match self.autocomplete_choices(interaction).await {
            Ok(choices) => choices,
            Err(error) => {
                tracing::warn!(
                    ?error,
                    interaction_id = interaction.id.get(),
                    guild_id = interaction.guild_id.map(|id| id.get()),
                    "could not build /plugin autocomplete choices"
                );
                Vec::new()
            }
        };
        let response = InteractionResponse {
            kind: InteractionResponseType::ApplicationCommandAutocompleteResult,
            data: Some(InteractionResponseData {
                choices: Some(choices),
                ..InteractionResponseData::default()
            }),
        };
        if let Err(error) = self
            .client
            .interaction(interaction.application_id)
            .create_response(interaction.id, &interaction.token, &response)
            .await
        {
            tracing::warn!(
                ?error,
                interaction_id = interaction.id.get(),
                guild_id = interaction.guild_id.map(|id| id.get()),
                "could not respond to /plugin autocomplete"
            );
        }
    }

    async fn autocomplete_choices(
        &self,
        interaction: &GatewayInteraction,
    ) -> Result<Vec<CommandOptionChoice>> {
        if !self.ready.load(Ordering::Acquire) {
            return Ok(Vec::new());
        }
        let data = match interaction.data.as_ref() {
            Some(InteractionData::ApplicationCommand(data))
                if interaction.kind == InteractionType::ApplicationCommandAutocomplete
                    && data.name == COMMAND_NAME
                    && data.id.get() == self.command_id =>
            {
                data
            }
            _ => return Ok(Vec::new()),
        };
        let (action, options) = parse_subcommand(data)?;
        let Some((focused, query)) = focused_option(options) else {
            return Ok(Vec::new());
        };
        let is_bot_admin = interaction
            .author_id()
            .is_some_and(|id| self.bot_admins.contains(&id.get()));
        let guilds = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_guild_ids();

        let choices = match focused {
            "guild_id" => {
                let guilds = if let Some(guild) = interaction.guild_id {
                    vec![guild.get()]
                } else if is_bot_admin {
                    guilds.into_iter().collect()
                } else {
                    Vec::new()
                };
                let mut choices = Vec::new();
                for guild in guilds {
                    let cached = self.guild_names.read().await.get(&guild).cloned();
                    let name = match cached {
                        Some(name) => name,
                        None if interaction.guild_id.is_some_and(|id| id.get() == guild) => self
                            .guild_name(guild)
                            .await
                            .unwrap_or_else(|_| format!("Guild {guild}")),
                        None => format!("Guild {guild}"),
                    };
                    let label = format!("{} · {}", clip_chars(&name, 65), guild);
                    if matches_query(&label, &guild.to_string(), query) {
                        choices.push((label, guild.to_string()));
                    }
                    if choices.len() == 25 {
                        break;
                    }
                }
                choices
            }
            "plugin_id" => {
                if interaction.guild_id.is_none() && !is_bot_admin {
                    return Ok(Vec::new());
                }
                let registry = self
                    .registry
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
                let target_guilds = autocomplete_target_guilds(interaction, options, &guilds);
                let mut plugins = BTreeMap::new();
                for guild in target_guilds {
                    for plugin in registry.plugin_statuses(guild) {
                        let id = plugin.identity.id().to_owned();
                        let name = format!("{} ({id})", plugin.name);
                        plugins.entry(id).or_insert(name);
                    }
                }
                plugins
                    .into_iter()
                    .filter(|(id, name)| matches_query(name, id, query))
                    .map(|(id, name)| (name, id))
                    .take(25)
                    .collect()
            }
            "scope" if action == "approve" => {
                let Some(plugin_id) = string_option(options, "plugin_id") else {
                    return Ok(Vec::new());
                };
                let registry = self
                    .registry
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
                let target_guilds = autocomplete_target_guilds(interaction, options, &guilds);
                let mut scopes = BTreeSet::new();
                for guild in target_guilds {
                    if let Ok(status) = registry.plugin_status(guild, plugin_id) {
                        scopes.extend(
                            status
                                .scopes
                                .into_iter()
                                .filter(|scope| {
                                    !scope.granted
                                        && scope.scope != HTTP_SEND_SCOPE
                                        && scope.scope.chars().count() <= 100
                                        && matches!(
                                            scope.approval,
                                            Approval::GuildAdmin | Approval::BotAdmin
                                        )
                                })
                                .map(|scope| scope.scope),
                        );
                    }
                }
                scopes
                    .into_iter()
                    .map(|scope| (format!("{} · {}", scope_summary(&scope), scope), scope))
                    .filter(|(name, value)| matches_query(name, value, query))
                    .take(25)
                    .collect()
            }
            _ => Vec::new(),
        };
        Ok(choices
            .into_iter()
            .map(|(name, value)| CommandOptionChoice {
                name: clip_chars(&safe_text(&name), 100),
                name_localizations: None,
                value: CommandOptionChoiceValue::String(value),
            })
            .collect())
    }

    async fn handle_list_page(&self, interaction: &GatewayInteraction, custom_id: &str) {
        let mut response = match parse_list_page(custom_id) {
            Some((target_guild, page))
                if interaction.guild_id.map(|id| id.get()) == Some(target_guild) =>
            {
                self.list_output(target_guild, page)
                    .unwrap_or_else(|error| ManagementResponse::error(&error.to_string()))
            }
            _ => ManagementResponse::error(
                "このPlugin一覧ページは利用できません。Guild内で `/plugin list` を開き直してください。",
            ),
        };
        self.decorate_response_from_cache(interaction, &mut response)
            .await;
        let result = self
            .client
            .interaction(interaction.application_id)
            .create_response(
                interaction.id,
                &interaction.token,
                &InteractionResponse {
                    kind: InteractionResponseType::UpdateMessage,
                    data: Some(response.interaction_data()),
                },
            )
            .await;
        if let Err(error) = result {
            tracing::warn!(?error, "failed to update /plugin list page");
        }
    }

    async fn handle_approval_button(&self, interaction: &GatewayInteraction, custom_id: &str) {
        if let Err(error) = self.defer(interaction).await {
            tracing::warn!(?error, "failed to acknowledge Plugin approval button");
            return;
        }
        let result = {
            let _serial = self.serial.lock().await;
            self.apply_approval_button(interaction, custom_id).await
        };
        match result {
            Ok(mut response) => {
                self.decorate_response(interaction, &mut response).await;
                if let Some(message) = interaction.message.as_ref()
                    && !message
                        .flags
                        .is_some_and(|flags| flags.contains(MessageFlags::EPHEMERAL))
                {
                    let components =
                        parse_approval_button(custom_id).map(|(guild, plugin, class, _)| {
                            self.remaining_approval_buttons(guild, plugin, class)
                        });
                    let components = match components {
                        Some(components) => components.await,
                        None => Vec::new(),
                    };
                    let update = self
                        .client
                        .update_message(message.channel_id, message.id)
                        .allowed_mentions(Some(&AllowedMentions::default()))
                        .embeds(Some(&response.rendered_embeds()))
                        .components(Some(&components))
                        .await;
                    if let Err(error) = update {
                        tracing::warn!(?error, "could not close Plugin approval buttons");
                    }
                }
                response.components.clear();
                if let Err(error) = self.respond(interaction, &response).await {
                    tracing::warn!(?error, "could not acknowledge Plugin approval result");
                }
            }
            Err(error) => {
                let mut response = ManagementResponse::error(&error.to_string());
                self.decorate_response(interaction, &mut response).await;
                if let Err(error) = self.respond(interaction, &response).await {
                    tracing::warn!(?error, "could not respond to Plugin approval button");
                }
            }
        }
    }

    async fn remaining_approval_buttons(
        &self,
        guild: u64,
        plugin: &str,
        completed_class: &str,
    ) -> Vec<Component> {
        let (pending, has_http_origins) = self
            .registry
            .lock()
            .ok()
            .and_then(|registry| registry.plugin_status(guild, plugin).ok())
            .map(|status| {
                (
                    pending_scopes(&status)
                        .into_iter()
                        .cloned()
                        .collect::<Vec<_>>(),
                    !status.http_origins.is_empty(),
                )
            })
            .unwrap_or_default();
        let mut components = Vec::new();
        if completed_class != "guild"
            && pending
                .iter()
                .any(|scope| scope.approval == Approval::GuildAdmin)
        {
            components.extend(approval_buttons(guild, plugin, "guild"));
        }
        if completed_class != "bot"
            && pending
                .iter()
                .any(|scope| scope.approval == Approval::BotAdmin && scope.scope != HTTP_SEND_SCOPE)
        {
            components.extend(approval_buttons(guild, plugin, "bot"));
        }
        if completed_class != "http"
            && pending
                .iter()
                .any(|scope| scope.approval == Approval::BotAdmin && scope.scope == HTTP_SEND_SCOPE)
        {
            components.extend(if has_http_origins {
                approval_buttons(guild, plugin, "http")
            } else {
                rejection_buttons(guild, plugin, "http")
            });
        }
        components
    }

    async fn apply_approval_button(
        &self,
        interaction: &GatewayInteraction,
        custom_id: &str,
    ) -> Result<ManagementResponse> {
        let (guild, plugin_id, class, action) =
            parse_approval_button(custom_id).context("この承認ボタンは利用できません")?;
        let actor = actor_id(interaction)?;
        let needs_guild = class == "guild";
        let needs_bot = matches!(class, "bot" | "http");
        ensure!(needs_guild || needs_bot, "不明な承認区分です");
        if needs_guild {
            require_bot_dm(interaction)?;
        } else {
            require_bot_approval_context(interaction, guild, &self.bot_admins)?;
        }
        let guild_info = self.guild_info(guild).await?;
        let guild_owner = if needs_guild {
            Some(guild_info.owner_id)
        } else {
            None
        };
        authorize_approval(actor, guild_owner, needs_guild, needs_bot, &self.bot_admins)?;

        let (id, status, pending) = {
            let registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let status = registry.plugin_status(guild, plugin_id)?;
            let pending = pending_scopes(&status)
                .into_iter()
                .filter(|scope| match class {
                    "guild" => scope.approval == Approval::GuildAdmin,
                    "bot" => scope.approval == Approval::BotAdmin && scope.scope != HTTP_SEND_SCOPE,
                    "http" => {
                        scope.approval == Approval::BotAdmin && scope.scope == HTTP_SEND_SCOPE
                    }
                    _ => false,
                })
                .map(|scope| scope.scope.clone())
                .collect::<Vec<_>>();
            (registry.find_instance(guild, plugin_id)?, status, pending)
        };
        if pending.is_empty() {
            return Ok(ManagementResponse::card(
                "この承認依頼は処理済みです",
                "未承認の権限はありません。",
                COLOR_INFO,
            ));
        }

        match action {
            "allow" => {
                let mut registry = self
                    .registry
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
                match class {
                    "guild" => {
                        registry.approve(Administrator::Guild(guild), &id, "*", None)?;
                    }
                    "bot" => {
                        registry.approve_bot_scopes(Administrator::Bot, &id, "*")?;
                    }
                    "http" => {
                        ensure!(
                            !status.http_origins.is_empty(),
                            "このPluginはHTTP(S)接続先を提示していません。"
                        );
                        let origins = status
                            .http_origins
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>();
                        registry.approve_http(Administrator::Bot, &id, &origins)?;
                    }
                    _ => anyhow::bail!("不明な承認区分です"),
                }
            }
            "deny" => {}
            _ => anyhow::bail!("不明な承認操作です"),
        }

        let status_after = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_status(guild, plugin_id)?;
        let (activated, follow_up_error) =
            if action == "allow" && pending_scopes(&status_after).is_empty() {
                self.activate_after_change(&id, guild).await
            } else {
                (false, None)
            };
        let title = if action == "allow" {
            "承認しました"
        } else {
            "拒否しました"
        };
        let action_name = if action == "allow" {
            "承認"
        } else {
            "拒否"
        };
        let summary = format!("{} の権限要求を{}しました。", status.name, action_name);
        let mut response = ManagementResponse::card(
            title,
            &summary,
            if action == "allow" {
                COLOR_SUCCESS
            } else {
                COLOR_ERROR
            },
        );
        response.embeds[0].fields.push(plugin_field(&status));
        if class == "http" {
            let value = format_origins(&status.http_origins);
            response.embeds[0]
                .fields
                .push(if status.http_origins.is_empty() {
                    field("HTTP(S)接続先".to_owned(), value, false)
                } else {
                    collection_field("HTTP(S)接続先".to_owned(), value, status.http_origins.len())
                });
        } else {
            response.embeds[0].fields.push(collection_field(
                "対象権限".to_owned(),
                format_scope_names(&pending),
                pending.len(),
            ));
        }
        let remaining = pending_scopes(&status_after);
        let state = if action == "deny" {
            "今回は拒否しました。権限は付与されていません。".to_owned()
        } else if activated {
            "すべての承認が揃い、Pluginを起動しました。".to_owned()
        } else if !remaining.is_empty() {
            format!("追加の承認待ちがあります。\n{}", format_pending(&remaining))
        } else {
            "承認を保存しました。".to_owned()
        };
        response.embeds[0]
            .fields
            .push(field("結果".to_owned(), state, false));
        if let Some(error) = follow_up_error {
            response.embeds[0].fields.push(field(
                "後続処理".to_owned(),
                format!("承認は保存しました。\n{error}"),
                false,
            ));
        }
        Ok(response)
    }

    async fn open_settings_modal(&self, interaction: &GatewayInteraction) {
        let result = self.settings_modal(interaction).await;
        let response = match result {
            Ok(data) => InteractionResponse {
                kind: InteractionResponseType::Modal,
                data: Some(data),
            },
            Err(error) => InteractionResponse {
                kind: InteractionResponseType::ChannelMessageWithSource,
                data: {
                    let mut message = ManagementResponse::error(&error.to_string());
                    self.decorate_response_from_cache(interaction, &mut message)
                        .await;
                    Some(InteractionResponseData {
                        flags: Some(MessageFlags::EPHEMERAL),
                        ..message.interaction_data()
                    })
                },
            },
        };
        if let Err(error) = self
            .client
            .interaction(interaction.application_id)
            .create_response(interaction.id, &interaction.token, &response)
            .await
        {
            tracing::warn!(?error, "could not open Plugin settings modal");
        }
    }

    async fn settings_modal(
        &self,
        interaction: &GatewayInteraction,
    ) -> Result<InteractionResponseData> {
        ensure!(
            self.ready.load(Ordering::Acquire),
            "Nelfieの起動処理中です。少し待ってから再実行してください。"
        );
        require_bot_and_guild_admin(interaction, &self.bot_admins)?;
        let guild = interaction
            .guild_id
            .context("Guild内で実行してください")?
            .get();
        let plugin_id = command_data(interaction)?;
        let (action, options) = parse_subcommand(plugin_id)?;
        ensure!(
            action == "settings",
            "`/plugin settings` を実行してください"
        );
        let plugin_id = string_option(options, "plugin_id").context("plugin_id が必要です")?;
        let (status, origins, role_id, backend) = {
            let registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let id = registry.find_instance(guild, plugin_id)?;
            (
                registry.plugin_status(guild, plugin_id)?,
                registry.plugin_http_origins(guild, plugin_id)?,
                registry
                    .installed_role_id(&id)?
                    .context("Plugin専用Roleがありません")?,
                registry
                    .discord_backend()
                    .context("Discord接続がありません")?,
            )
        };
        let role_permissions = backend
            .plugin_role_permissions(guild, role_id)
            .await
            .map_err(|error| anyhow::anyhow!("Plugin専用Roleの権限を読み取れません: {error:?}"))?;
        ensure!(
            !role_permissions.contains(Permissions::ADMINISTRATOR),
            "Plugin専用RoleにAdministratorが設定されています。Discordでこの権限を外してから再実行してください。"
        );
        let modal_id = format!("{SETTINGS_MODAL_PREFIX}{plugin_id}");
        ensure!(
            modal_id.chars().count() <= 100,
            "Plugin IDが設定画面の上限を超えています"
        );
        let guild_scopes = status
            .scopes
            .iter()
            .filter(|scope| scope.approval == Approval::GuildAdmin && scope.granted)
            .map(|scope| scope.scope.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let bot_scopes = status
            .scopes
            .iter()
            .filter(|scope| {
                scope.approval == Approval::BotAdmin
                    && scope.granted
                    && scope.scope != HTTP_SEND_SCOPE
            })
            .map(|scope| scope.scope.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let role_scopes = plugin_role_permission_text(role_permissions);
        let origins = origins.join("\n");
        ensure!(
            [
                origins.as_str(),
                role_scopes.as_str(),
                guild_scopes.as_str(),
                bot_scopes.as_str()
            ]
            .iter()
            .all(|value| value.chars().count() <= 4_000),
            "現在のHTTP(S)接続先またはScopeが設定フォームの上限を超えています"
        );
        let title = clip_chars(&format!("Plugin設定 · {plugin_id}"), 45);
        Ok(InteractionResponseData {
            allowed_mentions: Some(AllowedMentions::default()),
            components: Some(vec![
                settings_input(
                    "http_origins",
                    "HTTP(S)接続先 (Manifest内)",
                    &origins,
                    "Manifestにある接続先のみ。空欄ですべて解除",
                ),
                settings_input(
                    "discord_permissions",
                    "Discord権限",
                    &role_scopes,
                    "Coreが使う権限名を1行に1つ。ADMINISTRATOR不可",
                ),
                settings_input(
                    "guild_scopes",
                    "Guild権限",
                    &guild_scopes,
                    "1 Scope/行。意味は/plugin detailで確認。空欄ですべて解除",
                ),
                settings_input(
                    "bot_scopes",
                    "Bot権限",
                    &bot_scopes,
                    "1 Scope/行。意味は/plugin detailで確認。空欄ですべて解除",
                ),
            ]),
            custom_id: Some(modal_id),
            title: Some(title),
            ..InteractionResponseData::default()
        })
    }

    async fn handle_settings_submit(&self, interaction: &GatewayInteraction) {
        if let Err(error) = self.defer(interaction).await {
            tracing::warn!(?error, "failed to acknowledge Plugin settings modal");
            return;
        }
        let result = {
            let _serial = self.serial.lock().await;
            self.apply_settings_modal(interaction).await
        };
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(?error, "Plugin settings update failed");
                ManagementResponse::error(&error.to_string())
            }
        };
        self.decorate_response(interaction, &mut response).await;
        if let Err(error) = self.respond(interaction, &response).await {
            tracing::warn!(?error, "could not respond to Plugin settings modal");
        }
    }

    async fn apply_settings_modal(
        &self,
        interaction: &GatewayInteraction,
    ) -> Result<ManagementResponse> {
        ensure!(
            self.ready.load(Ordering::Acquire),
            "Nelfieの起動処理中です。少し待ってから再実行してください。"
        );
        require_bot_and_guild_admin(interaction, &self.bot_admins)?;
        let guild = interaction
            .guild_id
            .context("Guild内で実行してください")?
            .get();
        let data = match interaction.data.as_ref() {
            Some(InteractionData::ModalSubmit(data)) => data,
            _ => anyhow::bail!("設定フォームの入力を読み取れません"),
        };
        let plugin_id = data
            .custom_id
            .strip_prefix(SETTINGS_MODAL_PREFIX)
            .context("設定フォームのIDが不正です")?;
        let values = modal_text_inputs(&data.components);
        let origins = split_lines(values.get("http_origins"));
        let permission_names = split_lines(values.get("discord_permissions"));
        let scopes = split_lines(values.get("guild_scopes"))
            .into_iter()
            .chain(split_lines(values.get("bot_scopes")))
            .collect::<Vec<_>>();
        let (id, role_id, backend) = {
            let registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let id = registry.find_instance(guild, plugin_id)?;
            (
                id.clone(),
                registry
                    .installed_role_id(&id)?
                    .context("Plugin専用Roleがありません")?,
                registry
                    .discord_backend()
                    .context("Discord接続がありません")?,
            )
        };
        let current_permissions = backend
            .plugin_role_permissions(guild, role_id)
            .await
            .map_err(|error| anyhow::anyhow!("Plugin専用Roleの権限を読み取れません: {error:?}"))?;
        let desired_permissions =
            parse_plugin_role_permissions(&permission_names, current_permissions)?;
        let role_changed = desired_permissions != current_permissions;
        if role_changed {
            backend
                .set_plugin_role_permissions(guild, role_id, desired_permissions)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Plugin専用Roleの権限を保存できません: {error:?}")
                })?;
        }
        let configuration = (|| -> Result<()> {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            ensure!(
                registry.installed_role_id(&id)? == Some(role_id),
                "Plugin専用Roleが変更されました。設定画面を開き直してください。"
            );
            registry.configure_plugin_access(Administrator::Bot, &id, &origins, &scopes)
        })();
        if let Err(error) = configuration {
            if role_changed
                && let Err(rollback) = backend
                    .set_plugin_role_permissions(guild, role_id, current_permissions)
                    .await
            {
                return Err(error.context(format!(
                    "権限変更は失敗し、Discord Role権限の復元にも失敗しました: {rollback:?}"
                )));
            }
            return Err(error);
        }
        let status = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_status(guild, plugin_id)?;
        let pending = pending_scopes(&status);
        let (activated, follow_up_error) = if pending.is_empty() {
            self.activate_after_change(&id, guild).await
        } else {
            let error = super::discord_api::sync_guild_commands(Arc::clone(&self.registry), guild)
                .await
                .err()
                .map(|error| format!("古いGuild Slash Commandの整理に失敗しました: {error:?}"));
            (false, error)
        };
        let mut response = ManagementResponse::card(
            "Plugin設定を更新しました",
            "変更内容をGuildに保存しました。",
            COLOR_SUCCESS,
        );
        response.embeds[0].fields.extend([
            plugin_field(&status),
            collection_field(
                "Discord権限".to_owned(),
                format!(
                    "{}件\n{}",
                    permission_names.len(),
                    permission_names.join(" · ")
                ),
                permission_names.len(),
            ),
            collection_field(
                "HTTP(S)接続先".to_owned(),
                if origins.is_empty() {
                    "許可したHTTP(S)接続先はありません。".to_owned()
                } else {
                    format_origins(&origins)
                },
                origins.len(),
            ),
            collection_field(
                "承認Scope".to_owned(),
                if scopes.is_empty() {
                    "手動承認Scopeはありません。".to_owned()
                } else {
                    format_scope_names(&scopes)
                },
                scopes.len(),
            ),
        ]);
        if activated {
            response.embeds[0].fields.push(field(
                "状態".to_owned(),
                "すべての承認が揃い、Pluginを起動しました。".to_owned(),
                false,
            ));
        } else if !pending.is_empty() {
            response.embeds[0].fields.push(collection_field(
                "残りの承認".to_owned(),
                format_pending(&pending),
                pending.len(),
            ));
        }
        if let Some(error) = follow_up_error {
            response.embeds[0].fields.push(field(
                "後続処理".to_owned(),
                format!("設定を保存しました。\n{error}"),
                false,
            ));
        }
        Ok(response)
    }

    async fn execute(&self, interaction: &GatewayInteraction) -> Result<ManagementResponse> {
        let data = command_data(interaction)?;
        let (action, options) = parse_subcommand(data)?;
        match action {
            "help" => Ok(help_output()),
            "list" => {
                let guild = interaction
                    .guild_id
                    .context("Guild内で `/plugin list` を実行してください")?
                    .get();
                self.list_output(guild, 0)
            }
            "detail" | "status" => {
                let guild = interaction
                    .guild_id
                    .context("Guild内で実行してください")?
                    .get();
                let plugin_id =
                    string_option(options, "plugin_id").context("plugin_id が必要です")?;
                let status = self
                    .registry
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
                    .plugin_status(guild, plugin_id)?;
                if action == "detail" {
                    Ok(detail_output(&status))
                } else {
                    Ok(status_output(&status))
                }
            }
            "install" => self.install(interaction, options).await,
            "uninstall" => self.uninstall(interaction, options).await,
            "approve" => self.approve(interaction, options).await,
            "approve-http" => self.approve_http(interaction, options).await,
            _ => anyhow::bail!("不明な操作です。`/plugin help` を確認してください"),
        }
    }

    fn list_output(&self, guild: u64, page: usize) -> Result<ManagementResponse> {
        let plugins = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_statuses(guild);
        Ok(list_output(guild, &plugins, page))
    }

    async fn install(
        &self,
        interaction: &GatewayInteraction,
        options: &[CommandDataOption],
    ) -> Result<ManagementResponse> {
        require_bot_guild_admin(interaction, &self.bot_admins)?;
        let guild = interaction
            .guild_id
            .context("対象Guild内で `/plugin install` を実行してください")?
            .get();
        // Reject an unknown Guild or a Guild the bot cannot access before
        // downloading and committing the package.
        let guild_info = self.guild_info(guild).await?;
        let guild_owner = guild_info.owner_id;
        let attachment_id = attachment_option(options, "package")?;
        let attachment = command_data(interaction)?
            .resolved
            .as_ref()
            .and_then(|resolved| {
                resolved
                    .attachments
                    .get(&Id::<AttachmentMarker>::new(attachment_id))
            })
            .context("Plugin ZIP 添付が見つかりません")?;
        ensure!(
            attachment.filename.to_ascii_lowercase().ends_with(".zip"),
            "ZIP形式のPluginパッケージを添付してください"
        );
        let package_bytes = download_package(attachment).await?;

        let (prepared, backend) = {
            let registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let prepared = registry.prepare_install(Administrator::Bot, guild, &package_bytes)?;
            (prepared, registry.discord_backend())
        };
        let role_id = if prepared.needs_role() {
            let backend = backend
                .as_ref()
                .context("Discord client is not configured")?;
            let role_id = backend
                .create_plugin_role(guild, prepared.plugin_id())
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Plugin用Roleを作成できませんでした: {error:?}")
                })?;
            ensure!(role_id != 0, "Discordが不正なRole IDを返しました");
            Some(role_id)
        } else {
            None
        };

        let commit = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            registry.commit_install(Administrator::Bot, prepared, role_id)
        };
        let id = match commit {
            Ok(id) => id,
            Err(error) => {
                if let (Some(backend), Some(role_id)) = (&backend, role_id) {
                    match backend.delete_plugin_role(guild, role_id).await {
                        Ok(())
                        | Err(
                            super::execution::wit::nelfie::api::discord_types::DiscordError::Call(
                                super::execution::wit::nelfie::api::common::CallError::NotFound,
                            ),
                        ) => {}
                        Err(rollback) => {
                            let queued = self
                                .registry
                                .lock()
                                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
                                .queue_role_cleanup(guild, role_id);
                            return Err(error.context(format!(
                                "Pluginの登録とRoleの削除に失敗しました: {rollback:?}; cleanup queued: {}",
                                queued.is_ok()
                            )));
                        }
                    }
                }
                return Err(error);
            }
        };
        let status = {
            let registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            registry.plugin_status(guild, id.plugin.id())?
        };

        self.running.lock().await.remove(&id);
        let pending = pending_scopes(&status);
        let mut notification_failures = Vec::new();
        if pending
            .iter()
            .any(|scope| scope.approval == Approval::GuildAdmin)
        {
            let message = guild_approval_message(&guild_info, &status, &pending);
            if !self.send_dm(guild_owner, &message).await {
                notification_failures.push("Guild所有者へのDM".to_owned());
            }
        }
        if pending
            .iter()
            .any(|scope| scope.approval == Approval::BotAdmin)
        {
            let message = bot_approval_message(&guild_info, &status, &pending);
            for admin in &self.bot_admins {
                if !self.send_dm(*admin, &message).await {
                    notification_failures.push("Bot管理者へのDM".to_owned());
                }
            }
        }

        let (activated, follow_up_error) = if pending.is_empty() {
            self.activate_after_change(&id, guild).await
        } else {
            let error = super::discord_api::sync_guild_commands(Arc::clone(&self.registry), guild)
                .await
                .err()
                .map(|error| format!("古いGuild Slash Commandの整理に失敗しました: {error:?}"));
            (false, error)
        };

        notification_failures.sort();
        notification_failures.dedup();
        let summary = if activated {
            "PluginをGuildへ登録して起動しました。"
        } else if pending.is_empty() {
            "Pluginを登録しましたが、起動できませんでした。状態を確認してください。"
        } else {
            "Pluginを登録しました。必要な承認が揃うと利用できます。"
        };
        let mut response = ManagementResponse::card("Pluginを導入しました", summary, COLOR_SUCCESS);
        response.embeds[0].fields.extend([
            plugin_field(&status),
            field(
                "状態".to_owned(),
                if activated {
                    "稼働中".to_owned()
                } else if !pending.is_empty() {
                    "承認待ち".to_owned()
                } else {
                    "停止中".to_owned()
                },
                true,
            ),
        ]);
        if !pending.is_empty() {
            response.embeds[0].fields.push(collection_field(
                "承認待ち".to_owned(),
                format_pending(&pending),
                pending.len(),
            ));
        }
        if pending
            .iter()
            .any(|scope| scope.scope == HTTP_SEND_SCOPE && scope.approval == Approval::BotAdmin)
        {
            response.embeds[0].fields.push(collection_field(
                "HTTP(S)接続先".to_owned(),
                requested_origins(&status.http_origins),
                status.http_origins.len(),
            ));
        }
        if !notification_failures.is_empty() {
            let mut notification = format!(
                "承認DMを送信できませんでした: {}。",
                notification_failures.join("、")
            );
            if notification_failures.contains(&"Bot管理者へのDM".to_owned())
                && pending
                    .iter()
                    .any(|scope| scope.approval == Approval::BotAdmin)
            {
                notification.push_str("\nこの応答のButtonからBot権限を承認できます。");
            }
            if notification_failures.contains(&"Guild所有者へのDM".to_owned()) {
                notification.push_str("\nGuild所有者にも承認依頼を共有してください。");
            }
            response.embeds[0]
                .fields
                .push(field("通知".to_owned(), notification, false));
        }
        if let Some(error) = follow_up_error {
            response.embeds[0].fields.push(field(
                "後続処理".to_owned(),
                format!("導入は完了しました。\n{error}"),
                false,
            ));
        }
        if pending
            .iter()
            .any(|scope| scope.approval == Approval::BotAdmin && scope.scope != HTTP_SEND_SCOPE)
        {
            response
                .components
                .extend(approval_buttons(guild, id.plugin.id(), "bot"));
        }
        if pending
            .iter()
            .any(|scope| scope.approval == Approval::BotAdmin && scope.scope == HTTP_SEND_SCOPE)
        {
            response
                .components
                .extend(if status.http_origins.is_empty() {
                    rejection_buttons(guild, id.plugin.id(), "http")
                } else {
                    approval_buttons(guild, id.plugin.id(), "http")
                });
        }
        Ok(response)
    }

    async fn uninstall(
        &self,
        interaction: &GatewayInteraction,
        options: &[CommandDataOption],
    ) -> Result<ManagementResponse> {
        require_bot_admin(interaction, &self.bot_admins)?;
        let guild = target_guild(interaction, options)?;
        let plugin_id = string_option(options, "plugin_id").context("plugin_id が必要です")?;
        let (id, status, role_id, backend) = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let id = registry.find_instance(guild, plugin_id)?;
            let status = registry.plugin_status(guild, plugin_id)?;
            let role_id = registry.installed_role_id(&id)?;
            let backend = registry.discord_backend();
            registry.unregister(Administrator::Bot, &id)?;
            (id, status, role_id, backend)
        };
        self.running.lock().await.remove(&id);
        let mut follow_up_errors = Vec::new();
        if let Some(role_id) = role_id {
            let deleted = if let Some(backend) = &backend {
                match backend.delete_plugin_role(guild, role_id).await {
                    Ok(())
                    | Err(super::execution::wit::nelfie::api::discord_types::DiscordError::Call(
                        super::execution::wit::nelfie::api::common::CallError::NotFound,
                    )) => true,
                    Err(error) => {
                        follow_up_errors.push(format!(
                            "専用Roleの削除に失敗しました（起動時に再試行します）: {error:?}"
                        ));
                        false
                    }
                }
            } else {
                follow_up_errors.push(
                    "Discord接続がなく専用Roleを削除できません（起動時に再試行します）".to_owned(),
                );
                false
            };
            if deleted {
                let result = self
                    .registry
                    .lock()
                    .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
                    .finish_role_cleanup(guild, role_id);
                if let Err(error) = result {
                    follow_up_errors.push(format!("Role削除記録の更新に失敗しました: {error:#}"));
                }
            }
        }
        if let Err(error) =
            super::discord_api::sync_guild_commands(Arc::clone(&self.registry), guild).await
        {
            follow_up_errors.push(format!(
                "Guild Slash Commandの同期に失敗しました: {error:?}"
            ));
        }
        let mut response = ManagementResponse::card(
            "Pluginを削除しました",
            "GuildからPluginをアンインストールしました。",
            COLOR_SUCCESS,
        );
        response.embeds[0].fields.extend([
            plugin_field(&status),
            field("状態".to_owned(), "アンインストール済み".to_owned(), true),
        ]);
        if !follow_up_errors.is_empty() {
            response.embeds[0].fields.push(field(
                "後処理".to_owned(),
                format!(
                    "一部の後処理を完了できませんでした。\n{}",
                    follow_up_errors
                        .iter()
                        .map(|error| format!("• {error}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                false,
            ));
        }
        Ok(response)
    }

    async fn approve(
        &self,
        interaction: &GatewayInteraction,
        options: &[CommandDataOption],
    ) -> Result<ManagementResponse> {
        let guild = target_guild(interaction, options)?;
        let plugin_id = string_option(options, "plugin_id").context("plugin_id が必要です")?;
        let pattern = string_option(options, "scope").context("scope が必要です")?;
        let actor = actor_id(interaction)?;
        let status = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_status(guild, plugin_id)?;
        let matching = status
            .scopes
            .iter()
            .filter(|scope| !scope.granted && approval_scope_matches(pattern, &scope.scope))
            .collect::<Vec<_>>();
        ensure!(!matching.is_empty(), "承認対象の未承認Scopeがありません");
        ensure!(
            matching
                .iter()
                .all(|scope| matches!(scope.approval, Approval::GuildAdmin | Approval::BotAdmin)),
            "自動GrantのScopeは手動承認できません"
        );
        ensure!(
            matching.iter().all(|scope| scope.scope != HTTP_SEND_SCOPE),
            "HTTP(S)通信は`/plugin approve-http`でManifestに記載されたHTTP(S)接続先を承認してください"
        );

        let needs_guild = matching
            .iter()
            .any(|scope| scope.approval == Approval::GuildAdmin);
        let needs_bot = matching
            .iter()
            .any(|scope| scope.approval == Approval::BotAdmin);
        ensure!(
            !(needs_guild && needs_bot),
            "Guild ScopeとBot Scopeは別々に承認してください。Scope Patternを狭めて再実行してください"
        );
        let guild_owner = if needs_guild {
            Some(self.guild_info(guild).await?.owner_id)
        } else {
            None
        };
        authorize_approval(actor, guild_owner, needs_guild, needs_bot, &self.bot_admins)?;

        let id = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let id = registry.find_instance(guild, plugin_id)?;
            if needs_guild {
                registry.approve(Administrator::Guild(guild), &id, pattern, None)?;
            }
            if needs_bot {
                registry.approve_bot_scopes(Administrator::Bot, &id, pattern)?;
            }
            id
        };
        let status = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_status(guild, plugin_id)?;
        let (activated, follow_up_error) = if pending_scopes(&status).is_empty() {
            self.activate_after_change(&id, guild).await
        } else {
            (false, None)
        };
        let mut response = ManagementResponse::card(
            "権限を承認しました",
            &format!("{}の選択した権限を承認しました。", status.name),
            COLOR_SUCCESS,
        );
        response.embeds[0].fields.extend([
            plugin_field(&status),
            collection_field(
                "承認したScope".to_owned(),
                format_scope_names(
                    &matching
                        .iter()
                        .map(|scope| scope.scope.clone())
                        .collect::<Vec<_>>(),
                ),
                matching.len(),
            ),
            field(
                "状態".to_owned(),
                if activated {
                    "すべての承認が揃い、Pluginを起動しました。".to_owned()
                } else if pending_scopes(&status).is_empty() {
                    "承認を保存しました。".to_owned()
                } else {
                    format!(
                        "追加の承認待ちがあります。\n{}",
                        format_pending(&pending_scopes(&status))
                    )
                },
                false,
            ),
        ]);
        if let Some(error) = follow_up_error {
            response.embeds[0].fields.push(field(
                "後続処理".to_owned(),
                format!("承認は保存しました。\n{error}"),
                false,
            ));
        }
        Ok(response)
    }

    async fn approve_http(
        &self,
        interaction: &GatewayInteraction,
        options: &[CommandDataOption],
    ) -> Result<ManagementResponse> {
        require_bot_admin(interaction, &self.bot_admins)?;
        let guild = target_guild(interaction, options)?;
        let plugin_id = string_option(options, "plugin_id").context("plugin_id が必要です")?;
        let (id, requested_origins, status) = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            let id = registry.find_instance(guild, plugin_id)?;
            let status = registry.plugin_status(guild, plugin_id)?;
            ensure!(
                status
                    .scopes
                    .iter()
                    .any(|scope| scope.scope == HTTP_SEND_SCOPE && !scope.granted),
                "このPluginにHTTP(S)通信の承認待ちはありません"
            );
            ensure!(
                !status.http_origins.is_empty(),
                "このPluginはHTTP(S)接続先を提示していません。"
            );
            let origins = status.http_origins.clone();
            let origin_refs = origins.iter().map(String::as_str).collect::<Vec<_>>();
            registry.approve_http(Administrator::Bot, &id, &origin_refs)?;
            (id, origins, status)
        };
        let updated_status = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_status(guild, plugin_id)?;
        let (activated, follow_up_error) = if pending_scopes(&updated_status).is_empty() {
            self.activate_after_change(&id, guild).await
        } else {
            (false, None)
        };
        let mut response = ManagementResponse::card(
            "HTTP(S)接続先を承認しました",
            &format!("{}が要求した接続先への通信を承認しました。", status.name),
            COLOR_SUCCESS,
        );
        response.embeds[0].fields.extend([
            plugin_field(&status),
            collection_field(
                "承認した接続先".to_owned(),
                format_origins(&requested_origins),
                requested_origins.len(),
            ),
            field(
                "状態".to_owned(),
                if activated {
                    "すべての承認が揃い、Pluginを起動しました。".to_owned()
                } else if pending_scopes(&updated_status).is_empty() {
                    "承認を保存しました。".to_owned()
                } else {
                    format!(
                        "追加の承認待ちがあります。\n{}",
                        format_pending(&pending_scopes(&updated_status))
                    )
                },
                false,
            ),
        ]);
        if let Some(error) = follow_up_error {
            response.embeds[0].fields.push(field(
                "後続処理".to_owned(),
                format!("承認は保存しました。\n{error}"),
                false,
            ));
        }
        Ok(response)
    }

    async fn activate_after_change(&self, id: &InstanceId, guild: u64) -> (bool, Option<String>) {
        let activated = match self.activate(id).await {
            Ok(activated) => activated,
            Err(error) => return (false, Some(format!("Pluginを起動できません: {error:#}"))),
        };
        if activated
            && let Err(error) =
                super::discord_api::sync_guild_commands(Arc::clone(&self.registry), guild).await
        {
            return (
                true,
                Some(format!("Slash Commandの更新に失敗しました: {error:#}")),
            );
        }
        (activated, None)
    }

    async fn activate(&self, id: &InstanceId) -> Result<bool> {
        let status = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?
            .plugin_status(id.guild, id.plugin.id())?;
        if !pending_scopes(&status).is_empty() {
            return Ok(false);
        }
        {
            let mut running = self.running.lock().await;
            if running
                .get(id)
                .is_some_and(|plugin| plugin.context().is_live())
            {
                return Ok(true);
            }
            running.remove(id);
        }
        let selected = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            registry.select_unclaimed_bindings(Administrator::Bot, id)?
        };
        let context_result = {
            let mut registry = self
                .registry
                .lock()
                .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
            registry.start(Administrator::Bot, id)
        };
        let context = match context_result {
            Ok(context) => context,
            Err(error) => {
                return match self.clear_new_bindings(id, selected) {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(error.context(format!(
                        "failed to clear newly selected bindings: {cleanup:#}"
                    ))),
                };
            }
        };
        match RunningPlugin::launch(Arc::clone(&self.registry), context).await {
            Ok(plugin) => {
                self.running.lock().await.insert(id.clone(), plugin);
                Ok(true)
            }
            Err(error) => {
                if let Ok(mut registry) = self.registry.lock() {
                    let _ = registry.stop(Administrator::Bot, id);
                }
                let error = error.context(format!("Plugin `{}` を起動できません", id.plugin.id()));
                match self.clear_new_bindings(id, selected) {
                    Ok(()) => Err(error),
                    Err(cleanup) => Err(error.context(format!(
                        "failed to clear newly selected bindings: {cleanup:#}"
                    ))),
                }
            }
        }
    }

    fn clear_new_bindings(&self, id: &InstanceId, bindings: Vec<Binding>) -> Result<()> {
        if bindings.is_empty() {
            return Ok(());
        }
        let mut registry = self
            .registry
            .lock()
            .map_err(|_| anyhow::anyhow!("Plugin registry lock poisoned"))?;
        let mut errors = Vec::new();
        for binding in bindings {
            if registry.selected_binding(id.guild, binding.clone()) == Some(id.clone())
                && let Err(error) = registry.clear_binding(Administrator::Bot, id, binding)
            {
                errors.push(format!("{error:#}"));
            }
        }
        ensure!(errors.is_empty(), "{}", errors.join("; "));
        Ok(())
    }

    async fn guild_info(&self, guild: u64) -> Result<GuildInfo> {
        let model = self
            .client
            .guild(Id::new(guild))
            .await
            .context("Guild情報を取得できません")?
            .model()
            .await
            .context("Guild情報を読み取れません")?;
        let info = GuildInfo {
            id: guild,
            name: model.name,
            owner_id: model.owner_id.get(),
        };
        self.guild_names
            .write()
            .await
            .insert(guild, info.name.clone());
        Ok(info)
    }

    async fn guild_name(&self, guild: u64) -> Result<String> {
        if let Some(name) = self.guild_names.read().await.get(&guild) {
            return Ok(name.clone());
        }
        Ok(self.guild_info(guild).await?.name)
    }

    async fn send_dm(&self, user: u64, response: &ManagementResponse) -> bool {
        let allowed_mentions = AllowedMentions::default();
        let result = async {
            let channel = self
                .client
                .create_private_channel(Id::new(user))
                .await?
                .model()
                .await?;
            self.client
                .create_message(channel.id)
                .allowed_mentions(Some(&allowed_mentions))
                .embeds(&response.rendered_embeds())
                .components(&response.components)
                .await?;
            anyhow::Ok(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(?error, user_id = user, "could not send plugin approval DM");
            false
        } else {
            true
        }
    }

    async fn defer(&self, interaction: &GatewayInteraction) -> Result<()> {
        let response = InteractionResponse {
            kind: InteractionResponseType::DeferredChannelMessageWithSource,
            data: Some(InteractionResponseData {
                allowed_mentions: Some(AllowedMentions::default()),
                flags: (interaction.guild_id.is_some()
                    || matches!(
                        interaction.kind,
                        InteractionType::MessageComponent | InteractionType::ModalSubmit
                    ))
                .then_some(MessageFlags::EPHEMERAL),
                ..Default::default()
            }),
        };
        self.client
            .interaction(interaction.application_id)
            .create_response(interaction.id, &interaction.token, &response)
            .await
            .context("interactionの応答を開始できません")?;
        Ok(())
    }

    async fn respond(
        &self,
        interaction: &GatewayInteraction,
        response: &ManagementResponse,
    ) -> Result<()> {
        self.client
            .interaction(interaction.application_id)
            .update_response(&interaction.token)
            .allowed_mentions(Some(&AllowedMentions::default()))
            .embeds(Some(&response.rendered_embeds()))
            .components(Some(&response.components))
            .await
            .context("interactionの応答を更新できません")?;
        Ok(())
    }
}

async fn sync_command(client: &Client, application: &Application) -> Result<u64> {
    let interaction = client.interaction(application.id);
    let commands = interaction
        .global_commands()
        .await
        .context("Global Slash Commandを取得できません")?
        .models()
        .await
        .context("Global Slash Commandを読み取れません")?;
    // Keep the Core command and remove stale global commands from older Bot versions.
    let command = commands
        .into_iter()
        .find(|item| item.kind == CommandType::ChatInput && item.name == COMMAND_NAME)
        .map(|existing| Command {
            id: existing.id,
            version: existing.version,
            ..plugin_command()
        })
        .unwrap_or_else(plugin_command);
    let commands = interaction
        .set_global_commands(&[command])
        .await
        .context("/plugin Global Commandを登録できません")?
        .models()
        .await
        .context("登録したGlobal Commandを読み取れません")?;
    commands
        .into_iter()
        .find(|item| item.kind == CommandType::ChatInput && item.name == COMMAND_NAME)
        .and_then(|command| command.id.map(|id| id.get()))
        .context("Discordから/plugin Command IDが返りませんでした")
}

#[allow(deprecated)]
fn plugin_command() -> Command {
    let guild = InteractionContextType::Guild;
    let bot_dm = InteractionContextType::BotDm;
    Command {
        application_id: None,
        contexts: Some(vec![guild, bot_dm]),
        default_member_permissions: None,
        description: "Pluginの一覧・状態確認と管理を行います".to_owned(),
        description_localizations: None,
        dm_permission: None,
        guild_id: None,
        id: None,
        integration_types: Some(vec![ApplicationIntegrationType::GuildInstall]),
        kind: CommandType::ChatInput,
        name: COMMAND_NAME.to_owned(),
        name_localizations: None,
        nsfw: None,
        options: vec![
            subcommand_option("list", "Guild内のPlugin一覧", Vec::new()),
            subcommand_option(
                "detail",
                "Pluginの説明と必要Scope",
                vec![autocomplete_arg(
                    "plugin_id",
                    "Plugin ID",
                    CommandOptionType::String,
                    true,
                )],
            ),
            subcommand_option(
                "status",
                "Pluginの状態と承認待ちScope",
                vec![autocomplete_arg(
                    "plugin_id",
                    "Plugin ID",
                    CommandOptionType::String,
                    true,
                )],
            ),
            subcommand_option(
                "settings",
                "HTTP(S)接続先とPlugin権限を編集",
                vec![autocomplete_arg(
                    "plugin_id",
                    "Plugin ID",
                    CommandOptionType::String,
                    true,
                )],
            ),
            subcommand_option("help", "使い方を表示", Vec::new()),
            subcommand_option(
                "install",
                "このGuildにPlugin ZIPを導入",
                vec![{
                    let mut option = arg(
                        "package",
                        "導入するPlugin ZIP",
                        CommandOptionType::Attachment,
                        true,
                    );
                    option.file_types = Some(vec![".zip".to_owned()]);
                    option
                }],
            ),
            subcommand_option(
                "uninstall",
                "Guild内またはBot DMからPluginを削除",
                vec![
                    autocomplete_arg("plugin_id", "対象Plugin", CommandOptionType::String, true),
                    autocomplete_arg(
                        "guild_id",
                        "DMでは必須。Guild内では省略すると現在Guild",
                        CommandOptionType::String,
                        false,
                    ),
                ],
            ),
            subcommand_option(
                "approve",
                "Guild内またはBot DMからPlugin Scopeを承認",
                vec![
                    autocomplete_arg("plugin_id", "対象Plugin", CommandOptionType::String, true),
                    autocomplete_arg(
                        "scope",
                        "承認するScopeまたはScope Pattern",
                        CommandOptionType::String,
                        true,
                    ),
                    autocomplete_arg(
                        "guild_id",
                        "DMでは必須。Guild内では省略すると現在Guild",
                        CommandOptionType::String,
                        false,
                    ),
                ],
            ),
            subcommand_option(
                "approve-http",
                "Pluginが要求するHTTP(S)接続先を承認",
                vec![
                    autocomplete_arg("plugin_id", "対象Plugin", CommandOptionType::String, true),
                    autocomplete_arg(
                        "guild_id",
                        "DMでは必須。Guild内では省略すると現在Guild",
                        CommandOptionType::String,
                        false,
                    ),
                ],
            ),
        ],
        version: Id::new(1),
    }
}

fn subcommand_option(name: &str, description: &str, options: Vec<CommandOption>) -> CommandOption {
    CommandOption {
        autocomplete: None,
        channel_types: None,
        choices: None,
        description: description.to_owned(),
        description_localizations: None,
        kind: CommandOptionType::SubCommand,
        max_length: None,
        max_value: None,
        min_length: None,
        min_value: None,
        name: name.to_owned(),
        name_localizations: None,
        options: (!options.is_empty()).then_some(options),
        file_types: None,
        required: None,
    }
}

fn arg(name: &str, description: &str, kind: CommandOptionType, required: bool) -> CommandOption {
    CommandOption {
        autocomplete: None,
        channel_types: None,
        choices: None,
        description: description.to_owned(),
        description_localizations: None,
        kind,
        max_length: None,
        max_value: None,
        min_length: None,
        min_value: None,
        name: name.to_owned(),
        name_localizations: None,
        options: None,
        file_types: None,
        required: Some(required),
    }
}

fn autocomplete_arg(
    name: &str,
    description: &str,
    kind: CommandOptionType,
    required: bool,
) -> CommandOption {
    let mut option = arg(name, description, kind, required);
    option.autocomplete = Some(true);
    option
}

fn bot_admins(application: &Application) -> Result<BTreeSet<u64>> {
    let mut admins = BTreeSet::new();
    if let Some(owner) = &application.owner {
        admins.insert(owner.id.get());
    }
    if let Some(team) = &application.team {
        admins.insert(team.owner_user_id.get());
        admins.extend(
            team.members
                .iter()
                .filter(|member| {
                    member.membership_state == TeamMembershipState::Accepted
                        && member
                            .permissions
                            .iter()
                            .any(|permission| permission == "*")
                })
                .map(|member| member.user.id.get()),
        );
    }
    if let Ok(extra) = std::env::var("NELFIE_BOT_ADMIN_IDS") {
        for value in extra
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            let id = value.parse::<u64>().with_context(|| {
                format!("invalid Discord user ID in NELFIE_BOT_ADMIN_IDS: {value}")
            })?;
            ensure!(id != 0, "Bot administrator ID must be positive");
            admins.insert(id);
        }
    }
    Ok(admins)
}

fn command_data(interaction: &GatewayInteraction) -> Result<&CommandData> {
    ensure!(
        interaction.kind == InteractionType::ApplicationCommand,
        "Slash Commandではありません"
    );
    match interaction.data.as_ref() {
        Some(InteractionData::ApplicationCommand(data)) if data.name == COMMAND_NAME => Ok(data),
        _ => anyhow::bail!("/plugin command data is unavailable"),
    }
}

fn parse_subcommand(data: &CommandData) -> Result<(&str, &[CommandDataOption])> {
    let [first] = data.options.as_slice() else {
        anyhow::bail!("操作を選択してください");
    };
    match &first.value {
        CommandOptionValue::SubCommand(options) => Ok((&first.name, options)),
        _ => anyhow::bail!("Slash Commandの形式が不正です"),
    }
}

fn string_option<'a>(options: &'a [CommandDataOption], name: &str) -> Option<&'a str> {
    options.iter().find_map(|option| {
        (option.name == name)
            .then_some(&option.value)
            .and_then(|value| match value {
                CommandOptionValue::String(value) => Some(value.as_str()),
                _ => None,
            })
    })
}

fn focused_option(options: &[CommandDataOption]) -> Option<(&str, &str)> {
    options.iter().find_map(|option| match &option.value {
        CommandOptionValue::Focused(value, CommandOptionType::String) => {
            Some((option.name.as_str(), value.as_str()))
        }
        CommandOptionValue::SubCommand(options) | CommandOptionValue::SubCommandGroup(options) => {
            focused_option(options)
        }
        _ => None,
    })
}

fn autocomplete_string_option<'a>(options: &'a [CommandDataOption], name: &str) -> Option<&'a str> {
    options.iter().find_map(|option| {
        (option.name == name)
            .then_some(&option.value)
            .and_then(|value| match value {
                CommandOptionValue::String(value) | CommandOptionValue::Focused(value, _) => {
                    Some(value.as_str())
                }
                _ => None,
            })
    })
}

fn autocomplete_target_guilds(
    interaction: &GatewayInteraction,
    options: &[CommandDataOption],
    available: &[u64],
) -> Vec<u64> {
    let current = interaction.guild_id.map(|guild| guild.get());
    let specified = autocomplete_string_option(options, "guild_id");
    match (current, specified) {
        (Some(current), Some(value)) if parse_guild(value).ok() != Some(current) => Vec::new(),
        (Some(current), _) => vec![current],
        (None, Some(value)) => parse_guild(value).ok().into_iter().collect(),
        (None, None) => available.to_vec(),
    }
}

fn matches_query(name: &str, value: &str, query: &str) -> bool {
    let query = query.to_lowercase();
    name.to_lowercase().contains(&query) || value.to_lowercase().contains(&query)
}

fn attachment_option(options: &[CommandDataOption], name: &str) -> Result<u64> {
    options
        .iter()
        .find(|option| option.name == name)
        .and_then(|option| match option.value {
            CommandOptionValue::Attachment(id) => Some(id.get()),
            _ => None,
        })
        .context("Plugin ZIPを添付してください")
}

fn actor_id(interaction: &GatewayInteraction) -> Result<u64> {
    interaction
        .author_id()
        .map(|id| id.get())
        .context("操作者IDを取得できません")
}

fn require_bot_dm(interaction: &GatewayInteraction) -> Result<()> {
    ensure!(
        interaction.guild_id.is_none()
            && interaction.context == Some(InteractionContextType::BotDm),
        "Pluginの管理操作はBotとのDMで実行してください"
    );
    Ok(())
}

fn require_bot_admin(interaction: &GatewayInteraction, admins: &BTreeSet<u64>) -> Result<u64> {
    let actor = actor_id(interaction)?;
    ensure!(admins.contains(&actor), "Bot管理者だけが実行できます");
    Ok(actor)
}

fn require_bot_approval_context(
    interaction: &GatewayInteraction,
    guild: u64,
    admins: &BTreeSet<u64>,
) -> Result<u64> {
    let actor = require_bot_admin(interaction, admins)?;
    if let Some(current) = interaction.guild_id {
        ensure!(
            current.get() == guild,
            "この承認Buttonは導入対象Guildの応答から実行してください"
        );
    }
    Ok(actor)
}

fn target_guild(interaction: &GatewayInteraction, options: &[CommandDataOption]) -> Result<u64> {
    let current = interaction.guild_id.map(|guild| guild.get());
    let specified = string_option(options, "guild_id");
    match (current, specified) {
        (Some(current), Some(value)) => {
            ensure!(
                parse_guild(value)? == current,
                "Guild内では現在のGuild以外を対象にできません"
            );
            Ok(current)
        }
        (Some(current), None) => Ok(current),
        (None, Some(value)) => parse_guild(value),
        (None, None) => anyhow::bail!("Bot DMから実行する場合は対象Guild IDを指定してください"),
    }
}

fn require_bot_guild_admin(
    interaction: &GatewayInteraction,
    admins: &BTreeSet<u64>,
) -> Result<u64> {
    ensure!(
        interaction.guild_id.is_some(),
        "対象Guild内で `/plugin install` を実行してください"
    );
    let actor = actor_id(interaction)?;
    ensure!(admins.contains(&actor), "Bot管理者だけが実行できます");
    Ok(actor)
}

fn require_bot_and_guild_admin(
    interaction: &GatewayInteraction,
    admins: &BTreeSet<u64>,
) -> Result<u64> {
    let actor = require_bot_guild_admin(interaction, admins)?;
    ensure!(
        interaction
            .member
            .as_ref()
            .and_then(|member| member.permissions)
            .is_some_and(|permissions| {
                permissions.contains(twilight_model::guild::Permissions::ADMINISTRATOR)
            }),
        "Bot管理者かつ対象GuildのAdministratorだけがPlugin設定を変更できます"
    );
    Ok(actor)
}

fn authorize_approval(
    actor: u64,
    guild_owner: Option<u64>,
    needs_guild: bool,
    needs_bot: bool,
    bot_admins: &BTreeSet<u64>,
) -> Result<()> {
    if needs_guild {
        ensure!(
            guild_owner == Some(actor),
            "Guild所有者だけがこのScopeを承認できます"
        );
    }
    if needs_bot {
        ensure!(
            bot_admins.contains(&actor),
            "Bot管理者だけがこのScopeを承認できます"
        );
    }
    Ok(())
}

fn parse_guild(value: &str) -> Result<u64> {
    let guild = value
        .parse::<u64>()
        .context("Guild IDは数値で指定してください")?;
    ensure!(guild != 0, "Guild IDは正の数値で指定してください");
    Ok(guild)
}

fn pending_scopes(status: &PluginStatus) -> Vec<&super::PluginScopeStatus> {
    status
        .scopes
        .iter()
        .filter(|scope| !scope.granted)
        .collect()
}

async fn download_package(attachment: &twilight_model::channel::Attachment) -> Result<Vec<u8>> {
    ensure!(attachment.size > 0, "Plugin ZIPが空です");
    ensure!(
        attachment.size as usize <= MAX_PACKAGE_BYTES,
        "Plugin ZIPは64 MiB以下にしてください"
    );
    let url = super::twilight_discord::discord_cdn_url(&attachment.url)
        .context("Discord CDN上の添付だけを導入できます")?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let response = client
        .get(url)
        .send()
        .await
        .context("Plugin ZIPを取得できません")?;
    ensure!(
        response.status().is_success(),
        "Plugin ZIPの取得に失敗しました"
    );
    if let Some(length) = response.content_length() {
        ensure!(
            length as usize <= MAX_PACKAGE_BYTES,
            "Plugin ZIPは64 MiB以下にしてください"
        );
        ensure!(
            length == attachment.size,
            "添付サイズがDiscordの情報と一致しません"
        );
    }
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::with_capacity(attachment.size as usize);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("Plugin ZIPの読取に失敗しました")?;
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= MAX_PACKAGE_BYTES,
            "Plugin ZIPは64 MiB以下にしてください"
        );
        bytes.extend_from_slice(&chunk);
    }
    ensure!(
        bytes.len() as u64 == attachment.size,
        "添付サイズがDiscordの情報と一致しません"
    );
    Ok(bytes)
}

fn list_output(guild: u64, plugins: &[PluginStatus], page: usize) -> ManagementResponse {
    let page_count = plugins.len().div_ceil(LIST_PAGE_SIZE).max(1);
    let page = page.min(page_count - 1);
    let start = page * LIST_PAGE_SIZE;
    let visible = plugins
        .iter()
        .skip(start)
        .take(LIST_PAGE_SIZE)
        .collect::<Vec<_>>();
    let fields = visible
        .iter()
        .map(|plugin| {
            let pending = pending_scopes(plugin);
            let status = state_name(plugin, &pending);
            let pending_note = if pending.is_empty() {
                String::new()
            } else {
                format!(" · 承認待ち {}", pending.len())
            };
            collection_field(
                format!("{} · {}", plugin.name, plugin.identity.id()),
                format!(
                    "{}\n-# v{} · {}{}",
                    plugin_summary(plugin),
                    plugin.identity.version(),
                    status,
                    pending_note
                ),
                visible.len(),
            )
        })
        .collect::<Vec<_>>();
    let description = if plugins.is_empty() {
        "このGuildにPluginはありません。\n-# Bot管理者はこのGuildで`/plugin install`を実行できます。".to_owned()
    } else {
        format!(
            "このGuildにはPluginが{}件あります。\n\n### ページと状態\n{}/{}ページ\n-# 詳細と使い方は`/plugin detail`で確認できます。",
            plugins.len(),
            page + 1,
            page_count
        )
    };
    let mut response = ManagementResponse {
        embeds: vec![embed("Guild内のPlugin", &description, COLOR_INFO, fields)],
        components: Vec::new(),
    };
    if page_count > 1 {
        response.components = vec![Component::ActionRow(ActionRow {
            components: vec![
                list_button(guild, page.saturating_sub(1), "前へ", page == 0),
                list_button(guild, page + 1, "次へ", page + 1 == page_count),
            ],
            id: None,
        })];
    }
    response
}

fn list_button(guild: u64, page: usize, label: &str, disabled: bool) -> Component {
    Component::Button(Button {
        custom_id: Some(format!("{LIST_PAGE_PREFIX}{guild}:{page}")),
        disabled,
        emoji: None,
        id: None,
        label: Some(label.to_owned()),
        sku_id: None,
        style: ButtonStyle::Secondary,
        url: None,
    })
}

fn parse_list_page(custom_id: &str) -> Option<(u64, usize)> {
    let (guild, page) = custom_id.strip_prefix(LIST_PAGE_PREFIX)?.split_once(':')?;
    Some((guild.parse().ok()?, page.parse().ok()?))
}

fn plugin_summary(plugin: &PluginStatus) -> &str {
    plugin
        .summary
        .as_deref()
        .or_else(|| {
            plugin
                .description
                .as_deref()
                .and_then(|text| text.lines().next())
        })
        .unwrap_or("機能概要は登録されていません")
}

fn plugin_field(plugin: &PluginStatus) -> EmbedField {
    field(
        safe_text(&plugin.name),
        format!(
            "-# ID: {} · v{}",
            plugin.identity.id(),
            plugin.identity.version()
        ),
        false,
    )
}

fn format_origins(origins: &[String]) -> String {
    if origins.len() == 1 {
        return origins[0].clone();
    }
    origins
        .iter()
        .map(|origin| format!("• {origin}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn requested_origins(origins: &[String]) -> String {
    if origins.is_empty() {
        "このPluginはHTTP(S)接続先を提示していません。".to_owned()
    } else {
        format!(
            "Pluginが要求するHTTP(S)接続先です。\n{}\n-# 承認後は記載した接続先だけへ接続できます。",
            format_origins(origins)
        )
    }
}

fn status_output(plugin: &PluginStatus) -> ManagementResponse {
    let pending = pending_scopes(plugin);
    let mut fields = vec![
        plugin_field(plugin),
        field(
            "API".to_owned(),
            format!(
                "{}個を要求 · {}個を提供",
                plugin.uses.len(),
                plugin.provides.len()
            ),
            false,
        ),
    ];
    if !pending.is_empty() {
        fields.push(collection_field(
            "承認待ち".to_owned(),
            format_pending(&pending),
            pending.len(),
        ));
    }
    ManagementResponse {
        embeds: vec![embed(
            &format!("Plugin状態 · {}", plugin.name),
            &format!(
                "{}\n\n### 状態\n{}",
                plugin_summary(plugin),
                state_name(plugin, &pending)
            ),
            COLOR_INFO,
            fields,
        )],
        components: Vec::new(),
    }
}

fn detail_output(plugin: &PluginStatus) -> ManagementResponse {
    let pending = pending_scopes(plugin);
    let mut fields = vec![
        plugin_field(plugin),
        field(
            "状態".to_owned(),
            state_name(plugin, &pending).to_owned(),
            false,
        ),
    ];
    if plugin.uses.iter().any(|scope| scope == HTTP_SEND_SCOPE) {
        fields.push(collection_field(
            "HTTP(S)接続先".to_owned(),
            requested_origins(&plugin.http_origins),
            plugin.http_origins.len(),
        ));
    }
    if !plugin.uses.is_empty() {
        fields.push(collection_field(
            "要求するAPI".to_owned(),
            format_scope_names(&plugin.uses),
            plugin.uses.len(),
        ));
    }
    if !plugin.provides.is_empty() {
        fields.push(collection_field(
            "提供するAPI".to_owned(),
            format_scope_names(&plugin.provides),
            plugin.provides.len(),
        ));
    }
    if !pending.is_empty() {
        fields.push(collection_field(
            "承認待ち".to_owned(),
            clip_chars(&format_pending(&pending), 400),
            pending.len(),
        ));
    }
    let detail = plugin
        .description
        .as_deref()
        .unwrap_or("詳細な機能説明は登録されていません。");
    let description = format!("{}\n\n### 詳細説明\n{detail}", plugin_summary(plugin));
    let mut embeds = vec![embed(&plugin.name, &description, COLOR_INFO, fields)];
    if let Some(help) = &plugin.help {
        embeds.push(embed("使い方", help, COLOR_INFO, Vec::new()));
    }
    ManagementResponse {
        embeds,
        components: Vec::new(),
    }
}

fn help_output() -> ManagementResponse {
    let mut response = ManagementResponse::card(
        "/plugin の使い方",
        "Guild内のPluginを確認・管理できます。\n-# Guild内の応答は実行者だけに表示されます。",
        COLOR_INFO,
    );
    response.embeds[0].fields = vec![
        field(
            "Guild内".to_owned(),
            "• `/plugin list` 一覧をページ表示\n• `/plugin detail` 説明と使い方\n• `/plugin status` 稼働・承認状態\n• Bot管理者は`/plugin install`にZIPを添付して導入\n• Bot管理者かつGuild Administratorは`/plugin settings`でManifestに宣言された接続先と承認Scopeを管理".to_owned(),
            false,
        ),
        field(
            "BotとのDM".to_owned(),
            "• 「承認」「拒否」ボタンで操作\n• HTTP(S)接続先はPluginが提示し、Bot管理者は承認か拒否を選択\n• Bot管理者は`/plugin uninstall`で削除".to_owned(),
            false,
        ),
    ];
    response
}

fn state_name(plugin: &PluginStatus, pending: &[&super::PluginScopeStatus]) -> &'static str {
    if plugin.enabled {
        "稼働中"
    } else if !pending.is_empty() {
        "承認待ち"
    } else {
        "停止中"
    }
}

fn format_pending(scopes: &[&super::PluginScopeStatus]) -> String {
    scopes
        .iter()
        .map(|scope| {
            let who = match scope.approval {
                Approval::GuildAdmin => "Guild所有者",
                Approval::BotAdmin => "Bot管理者",
                Approval::Automatic => "自動",
            };
            format!(
                "• {} · {who}\n-# Scope: {}",
                scope_summary(&scope.scope),
                scope.scope
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn guild_approval_message(
    guild: &GuildInfo,
    plugin: &PluginStatus,
    pending: &[&super::PluginScopeStatus],
) -> ManagementResponse {
    let scopes = pending
        .iter()
        .filter(|scope| scope.approval == Approval::GuildAdmin)
        .map(|scope| {
            format!(
                "• {}\n-# Scope: {}",
                scope_summary(&scope.scope),
                scope.scope
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut response = approval_card(
        "Guild所有者の承認が必要です",
        "Guild内で機能を使うため、次の権限を要求しています。",
        guild,
        plugin,
        "要求するGuild権限",
        &scopes,
    );
    response.components = approval_buttons(guild.id, plugin.identity.id(), "guild");
    response
}

fn bot_approval_message(
    guild: &GuildInfo,
    plugin: &PluginStatus,
    pending: &[&super::PluginScopeStatus],
) -> ManagementResponse {
    let scopes = pending
        .iter()
        .filter(|scope| scope.approval == Approval::BotAdmin && scope.scope != HTTP_SEND_SCOPE)
        .map(|scope| {
            format!(
                "• {}\n-# Scope: {}",
                scope_summary(&scope.scope),
                scope.scope
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let http_requested = pending
        .iter()
        .any(|scope| scope.approval == Approval::BotAdmin && scope.scope == HTTP_SEND_SCOPE);
    let summary = match (http_requested, !scopes.is_empty()) {
        (true, true) => "Bot全体のAPI権限と、Pluginが指定したHTTP(S)接続先を要求しています。",
        (true, false) => "Pluginが指定した接続先へのHTTP(S)通信を要求しています。",
        (false, _) => "Bot全体に関わるAPI権限を要求しています。",
    };
    let mut response = approval_card(
        "Bot管理者の承認が必要です",
        summary,
        guild,
        plugin,
        "要求するBot権限",
        &scopes,
    );
    if !scopes.is_empty() {
        response.components = approval_buttons(guild.id, plugin.identity.id(), "bot");
    }
    if http_requested {
        response.embeds[0].fields.push(collection_field(
            "HTTP(S)接続先".to_owned(),
            requested_origins(&plugin.http_origins),
            plugin.http_origins.len(),
        ));
        response
            .components
            .extend(if plugin.http_origins.is_empty() {
                rejection_buttons(guild.id, plugin.identity.id(), "http")
            } else {
                approval_buttons(guild.id, plugin.identity.id(), "http")
            });
    }
    response
}

fn approval_card(
    title: &str,
    summary: &str,
    guild: &GuildInfo,
    plugin: &PluginStatus,
    permission_name: &str,
    scopes: &str,
) -> ManagementResponse {
    let mut response = ManagementResponse::card(title, summary, COLOR_INFO);
    response.embeds[0].fields.push(plugin_field(plugin));
    response.embeds[0].footer = Some(guild_footer(guild));
    if !scopes.is_empty() {
        response.embeds[0].fields.push(collection_field(
            permission_name.to_owned(),
            scopes.to_owned(),
            scopes.lines().filter(|line| line.starts_with("• ")).count(),
        ));
    }
    response
}

fn approval_buttons(guild: u64, plugin: &str, class: &str) -> Vec<Component> {
    approval_button_row(guild, plugin, class, true)
}

fn rejection_buttons(guild: u64, plugin: &str, class: &str) -> Vec<Component> {
    approval_button_row(guild, plugin, class, false)
}

fn approval_button_row(
    guild: u64,
    plugin: &str,
    class: &str,
    include_allow: bool,
) -> Vec<Component> {
    let custom_id = |action: &str| format!("{APPROVAL_PREFIX}{guild}:{plugin}:{class}:{action}");
    let allow = custom_id("allow");
    let deny = custom_id("deny");
    if allow.chars().count() > 100 || deny.chars().count() > 100 {
        return Vec::new();
    }
    let mut components = Vec::new();
    if include_allow {
        components.push(Component::Button(Button {
            custom_id: Some(allow),
            disabled: false,
            emoji: None,
            id: None,
            label: Some("承認".to_owned()),
            sku_id: None,
            style: ButtonStyle::Success,
            url: None,
        }));
    }
    components.push(Component::Button(Button {
        custom_id: Some(deny),
        disabled: false,
        emoji: None,
        id: None,
        label: Some("拒否".to_owned()),
        sku_id: None,
        style: ButtonStyle::Danger,
        url: None,
    }));
    vec![Component::ActionRow(ActionRow {
        components,
        id: None,
    })]
}

#[allow(deprecated)]
fn settings_input(id: &str, label: &str, value: &str, placeholder: &str) -> Component {
    Component::ActionRow(ActionRow {
        components: vec![Component::TextInput(TextInput {
            custom_id: id.to_owned(),
            id: None,
            label: Some(label.to_owned()),
            max_length: Some(4_000),
            min_length: None,
            placeholder: Some(clip_chars(placeholder, 100)),
            required: Some(false),
            style: TextInputStyle::Paragraph,
            value: (!value.is_empty()).then(|| clip_chars(value, 4_000)),
        })],
        id: None,
    })
}

fn modal_text_inputs(components: &[ModalInteractionComponent]) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    collect_modal_text_inputs(components, &mut values);
    values
}

fn collect_modal_text_inputs(
    components: &[ModalInteractionComponent],
    values: &mut BTreeMap<String, String>,
) {
    for component in components {
        match component {
            ModalInteractionComponent::ActionRow(row) => {
                collect_modal_text_inputs(&row.components, values)
            }
            ModalInteractionComponent::Label(label) => {
                collect_modal_text_inputs(std::slice::from_ref(label.component.as_ref()), values)
            }
            ModalInteractionComponent::TextInput(input) => {
                values.insert(input.custom_id.clone(), input.value.clone());
            }
            _ => {}
        }
    }
}

fn format_scope_names(scopes: &[String]) -> String {
    scopes
        .iter()
        .map(|scope| format!("• {}\n-# Scope: {scope}", scope_summary(scope)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn scope_summary(scope: &str) -> String {
    let exact = match scope {
        "core.discord.guild.get" => Some("Guild情報を読み取る"),
        "core.discord.current-user.get" => Some("Bot自身のUser IDを読み取る"),
        "core.discord.guild.channels.list" => Some("Guild内Channelの一覧を読み取る"),
        "core.discord.channel.get" => Some("指定Channelの情報を読み取る"),
        "core.discord.channel.typing" => Some("Guild ChannelでBotの入力中表示を行う"),
        "core.discord.message.get" => Some("指定Messageを1件読み取る"),
        "core.discord.message.list" => Some("Channel内Messageをページ取得する"),
        "core.discord.message.send" => Some("DiscordにMessageを送信する"),
        "core.discord.message.edit" => Some("Discord Messageを編集する"),
        "core.discord.message.delete" => Some("Discord Messageを削除する"),
        "core.discord.attachment.read" => Some("指定Messageの添付ファイルを読む"),
        "core.discord.reaction.add" => Some("Messageへリアクションを追加する"),
        "core.discord.reaction.remove-own" => Some("Bot自身のリアクションを外す"),
        "core.discord.thread.create" => Some("Discord Threadを作成する"),
        "core.discord.user.profile.get" => Some("Discord Userの公開プロフィールを読む"),
        "core.discord.user.profile.image.read" => Some("Discord Userの公開プロフィール画像を読む"),
        "core.discord.member.get" => Some("現在のGuild内のMember情報を読む"),
        "core.discord.member.profile.image.read" => Some("Guild Memberのプロフィール画像を読む"),
        "core.discord.member.kick" => Some("Guild MemberをKickする"),
        "core.discord.guild.member.search" => Some("Guild内のMemberを検索する"),
        "core.discord.ban.create" => Some("GuildへUserのBanを追加する"),
        "core.discord.ban.delete" => Some("GuildからUserのBanを解除する"),
        "core.discord.event.subscribe" => Some("指定条件に一致するDiscord Eventを受け取る"),
        "core.discord.voice.join" => Some("Botを指定Voice Channelへ接続する"),
        "core.discord.voice.leave" => Some("BotのVoice接続を切断する"),
        "core.discord.voice.state.get" => Some("指定MemberのVoice Stateを読む"),
        "core.discord.voice.state.list" => Some("Voice Channelの参加Member一覧を読む"),
        "core.discord.voice.audio.send-i16" => Some("i16 PCM音声をVoice Channelへ送信する"),
        "core.discord.voice.audio.send-f32" => Some("f32 PCM音声をVoice Channelへ送信する（推奨）"),
        "core.discord.voice.audio.receive-i16" => {
            Some("i16 PCM音声をVoice Channelから受信する（推奨）")
        }
        "core.discord.voice.audio.receive-f32" => Some("f32 PCM音声をVoice Channelから受信する"),
        "core.discord.interaction.respond" => Some("Slash Command等へ初回応答を送る"),
        "core.discord.interaction.defer" => Some("Interactionの応答を延期する"),
        "core.discord.interaction.update" => Some("Component Interactionの元Messageを更新する"),
        "core.discord.interaction.modal.open" => Some("Interactionから入力Modalを開く"),
        "core.discord.interaction.original.edit" => Some("Interactionの初回応答を編集する"),
        "core.discord.interaction.followup.send" => Some("Interactionへ追加応答を送る"),
        "core.discord.interaction.attachment.read" => Some("Interactionに添付されたFileを読む"),
        "core.bot-control.guild.plugin.list" => Some("同じGuildのPlugin一覧を読む"),
        "core.runtime.info.get" => Some("Coreの実行環境情報を読む"),
        "core.discord.gateway.metrics.get" => Some("Gateway接続状態と稼働値を読む"),
        "core.plugin.config.get" => Some("管理者が設定したPlugin設定を読む"),
        "core.storage.kv.get" => Some("Guild内に保存したPluginデータを読む"),
        "core.storage.kv.set" => Some("Guild内のPluginデータを保存する"),
        "core.storage.kv.compare-exchange" => Some("Pluginデータを条件付きで更新する"),
        "core.storage.kv.delete" => Some("Guild内のPluginデータを削除する"),
        HTTP_SEND_SCOPE => Some("Manifestに列挙したHTTP(S)接続先へ通信する"),
        _ => None,
    };
    if let Some(description) = exact {
        return description.to_owned();
    }
    if scope.starts_with("core.discord.voice.") {
        "Voice Stateの参照とVoice接続・音声操作を利用する".to_owned()
    } else if scope.starts_with("core.discord.message.") {
        "Discord Messageの参照・送信・変更APIを利用する".to_owned()
    } else if scope.starts_with("core.discord.interaction.") {
        "Slash Command等のInteraction応答APIを利用する".to_owned()
    } else if scope.starts_with("core.discord.") {
        "Discord APIを利用する".to_owned()
    } else if scope.starts_with("core.storage.kv.") {
        "Guild内PluginデータのKey-Value保存領域を利用する".to_owned()
    } else if scope.starts_with("core.wasi.http.types.") {
        "HTTP Request / Responseのデータ型を操作する（通信権限は含まない）".to_owned()
    } else if scope.starts_with("core.wasi.http.") {
        "HTTP(S)通信APIのデータ型や設定を利用する".to_owned()
    } else if scope.starts_with("core.wasi.filesystem.") {
        "Pluginに同梱されたファイルを列挙・読み取る（書き込み不可）".to_owned()
    } else if scope.starts_with("core.wasi.sockets.") {
        "WASI Network Socket APIを利用する".to_owned()
    } else if scope.starts_with("core.wasi.clocks.") {
        "単調時計またはシステム時刻を読み、時間待機する".to_owned()
    } else if scope.starts_with("core.wasi.random.") {
        "WASIの乱数生成APIを利用する".to_owned()
    } else if scope.starts_with("core.wasi.") {
        format!(
            "WASI機能の「{}」APIを利用する",
            scope.trim_start_matches("core.wasi.")
        )
    } else if scope.starts_with("extension.lm.tool.") {
        "他Pluginが提供するLM Toolを検索・実行する".to_owned()
    } else if scope.starts_with("extension.lm.provider.") {
        "他PluginへLM Provider機能を提供する".to_owned()
    } else if scope.starts_with("extension.lm.chat.") {
        "他Pluginが所有するLM Chat Sessionを利用する".to_owned()
    } else if scope.starts_with("extension.discord.format.") {
        "他Pluginが提供するDiscord応答整形を利用する".to_owned()
    } else if scope.starts_with("extension.") {
        "Guild内で許可されたPlugin間APIを利用する".to_owned()
    } else {
        "Core APIを利用する".to_owned()
    }
}

fn split_lines(value: Option<&String>) -> Vec<String> {
    value
        .into_iter()
        .flat_map(|value| value.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

fn plugin_role_permission_text(permissions: Permissions) -> String {
    PLUGIN_ROLE_PERMISSIONS
        .iter()
        .filter(|(_, permission)| permissions.contains(*permission))
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_plugin_role_permissions(names: &[String], current: Permissions) -> Result<Permissions> {
    ensure!(
        !current.contains(Permissions::ADMINISTRATOR),
        "Plugin専用RoleにAdministratorが設定されています。Discordでこの権限を外してから再実行してください。"
    );
    let known = PLUGIN_ROLE_PERMISSIONS
        .iter()
        .fold(Permissions::empty(), |all, (_, permission)| {
            all | *permission
        });
    let mut permissions = current & !known;
    let mut seen = BTreeSet::new();
    for name in names {
        let name = name.to_ascii_uppercase();
        ensure!(
            seen.insert(name.clone()),
            "Discord権限`{name}`が重複しています"
        );
        let permission = PLUGIN_ROLE_PERMISSIONS
            .iter()
            .find_map(|(candidate, permission)| (*candidate == name).then_some(*permission))
            .with_context(|| {
                format!(
                    "Discord権限`{name}`は設定できません。対応権限: {}",
                    PLUGIN_ROLE_PERMISSIONS
                        .iter()
                        .map(|(name, _)| *name)
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
        permissions |= permission;
    }
    Ok(permissions)
}

fn parse_approval_button(custom_id: &str) -> Option<(u64, &str, &str, &str)> {
    let mut parts = custom_id.strip_prefix(APPROVAL_PREFIX)?.split(':');
    let guild = parts.next()?.parse().ok()?;
    let plugin = parts.next()?;
    let class = parts.next()?;
    let action = parts.next()?;
    (parts.next().is_none() && !plugin.is_empty()).then_some((guild, plugin, class, action))
}

fn response_guild_id(interaction: &GatewayInteraction) -> Option<u64> {
    interaction
        .guild_id
        .map(|guild| guild.get())
        .or_else(|| match interaction.data.as_ref()? {
            InteractionData::ApplicationCommand(data) => {
                let (_, options) = parse_subcommand(data).ok()?;
                string_option(options, "guild_id")?.parse().ok()
            }
            InteractionData::MessageComponent(data) => parse_approval_button(&data.custom_id)
                .map(|(guild, _, _, _)| guild)
                .or_else(|| parse_list_page(&data.custom_id).map(|(guild, _)| guild)),
            _ => None,
        })
}

fn command_action(interaction: &GatewayInteraction) -> Option<&str> {
    let Some(InteractionData::ApplicationCommand(data)) = interaction.data.as_ref() else {
        return None;
    };
    parse_subcommand(data).ok().map(|(action, _)| action)
}

fn safe_text(value: &str) -> String {
    value.replace('@', "@\u{200b}").replace('`', "ˋ")
}

fn clip_chars(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let clipped = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        format!(
            "{}…",
            clipped
                .chars()
                .take(limit.saturating_sub(1))
                .collect::<String>()
        )
    } else {
        clipped
    }
}

#[cfg(test)]
mod tests {
    use super::authorize_approval;
    use std::collections::BTreeSet;

    #[test]
    fn approval_requires_each_administrator_class_independently() {
        let bot_admins = BTreeSet::from([10]);

        assert!(authorize_approval(20, Some(20), true, false, &bot_admins).is_ok());
        assert!(authorize_approval(10, Some(20), true, false, &bot_admins).is_err());
        assert!(authorize_approval(10, None, false, true, &bot_admins).is_ok());
        assert!(authorize_approval(20, None, false, true, &bot_admins).is_err());
    }
}
