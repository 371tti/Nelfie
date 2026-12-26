wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-discord-tools;
        world guest {
            import nelfie:api/discord-channel@0.2.0;
            import nelfie:api/discord-guild-channels@0.2.0;
            import nelfie:api/discord-guild-member@0.2.0;
            import nelfie:api/discord-member@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/discord-reaction@0.2.0;
            import nelfie:api/discord-thread@0.2.0;
            import nelfie:api/discord-user-profile@0.2.0;
            import nelfie:api/discord-voice@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use std::collections::{HashMap, HashSet};

use exports::nelfie::api::lm_tool_service::Guest;
use nelfie::api::{
    common::{Binary, CallError, Caller, File},
    discord_channel, discord_guild_channels, discord_guild_member, discord_member, discord_message,
    discord_reaction, discord_thread, discord_types,
    discord_types::{
        Channel, ChannelKind, DiscordError, EditMessage, Emoji, MemberProfileImageKind, Message,
        MessageRef, PageRequest, ProfileImageKind, ThreadKind, VoiceState,
    },
    discord_user_profile, discord_voice,
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
nelfie_plugin_sdk::voice_state_api!(VoiceStateApi, discord_voice, VoiceState, DiscordError);
nelfie_plugin_sdk::binary_api!(
    read_binary,
    nelfie::api::common::Binary,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::user_profile_api!(
    DiscordProfiles,
    discord_user_profile,
    discord_types,
    Binary,
    DiscordError,
    read_binary
);
nelfie_plugin_sdk::guild_member_profile_api!(
    DiscordGuildMemberProfile,
    discord_member,
    discord_types,
    Binary,
    DiscordError,
    read_binary
);
nelfie_plugin_sdk::channel_api!(DiscordChannel, discord_channel, discord_types, DiscordError);
nelfie_plugin_sdk::guild_channels_api!(
    DiscordGuildChannels,
    discord_guild_channels,
    discord_types,
    DiscordError
);
nelfie_plugin_sdk::reaction_api!(
    DiscordReactions,
    discord_reaction,
    discord_types,
    DiscordError
);
nelfie_plugin_sdk::thread_api!(DiscordThreads, discord_thread, discord_types, DiscordError);
nelfie_plugin_sdk::guild_member_api!(
    DiscordGuildMembers,
    discord_guild_member,
    discord_types,
    DiscordError
);
use serde::Deserialize;
use serde_json::{Value, json};

const DISCORD_TOOL: &str = "discord";
const RECENT_MESSAGES_TOOL: &str = "recent-messages";
const MAX_PAGE: u16 = 100;
const MAX_VOICE_MEMBER_CHANNELS: usize = 64;

struct Plugin;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RecentMessagesInput {
    channel_id: String,
    #[serde(default)]
    limit: Option<u16>,
    #[serde(default)]
    after_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DiscordInput {
    operation: String,
    #[serde(default)]
    channel_id: Option<String>,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    reaction: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    thread_type: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    limit: Option<u16>,
    #[serde(default)]
    after_cursor: Option<String>,
    #[serde(default)]
    role_id: Option<String>,
    #[serde(default)]
    include_bots: Option<bool>,
    #[serde(default)]
    activity_limit: Option<u16>,
    #[serde(default)]
    channel_type: Option<String>,
    #[serde(default)]
    include_members: Option<bool>,
    #[serde(default)]
    include_profile_images: Option<bool>,
}

#[derive(Clone, Copy)]
enum ProfileImageSource {
    User(ProfileImageKind),
    GuildMember(MemberProfileImageKind),
}

fn tool_id(name: &str) -> ToolId {
    ToolId {
        plugin: "discord-tools".to_owned(),
        name: name.to_owned(),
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

fn bounded_limit(value: Option<u16>, default: u16) -> Result<u16, CallError> {
    let limit = value.unwrap_or(default);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(CallError::InvalidArgument);
    }
    Ok(limit)
}

fn map_discord_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
        DiscordError::InteractionExpired | DiscordError::AlreadyResponded => {
            CallError::InvalidResult
        }
    }
}

fn message_json(message: Message) -> Value {
    let body = message.body.map(|body| {
        json!({
            "text": body.text,
            "embeds": body.embeds.into_iter().map(|embed| json!({
                "title": embed.title,
                "description": embed.description,
                "url": embed.url,
                "color": embed.rgb,
                "fields": embed.fields.into_iter().map(|field| json!({
                    "name": field.name,
                    "value": field.value,
                    "inline": field.inline
                })).collect::<Vec<_>>()
            })).collect::<Vec<_>>(),
            "attachments": body.attachments.into_iter().map(|attachment| json!({
                "id": attachment.id.to_string(),
                "name": attachment.name,
                "length": attachment.length,
                "mime": attachment.mime
            })).collect::<Vec<_>>(),
            "poll": body.poll.map(|poll| json!({
                "question": poll.question,
                "answers": poll.answers,
                "duration_hours": poll.duration_hours,
                "allow_multiple": poll.allow_multiple
            }))
        })
    });
    json!({
        "id": message.id.to_string(),
        "channel_id": message.channel.to_string(),
        "author": {
            "id": message.author.id.to_string(),
            "name": message.author.name,
            "bot": message.author.bot
        },
        "created_at_ms": message.created_at_ms,
        "body": body
    })
}

fn channel_kind_name(kind: &ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Text => "text",
        ChannelKind::Announcement => "announcement",
        ChannelKind::Voice => "voice",
        ChannelKind::Stage => "stage",
        ChannelKind::Category => "category",
        ChannelKind::Forum => "forum",
        ChannelKind::Media => "media",
        ChannelKind::PublicThread => "public_thread",
        ChannelKind::AnnouncementThread => "announcement_thread",
        ChannelKind::PrivateThread => "private_thread",
        ChannelKind::Other(_) => "other",
    }
}

fn channel_json(channel: Channel) -> Value {
    json!({
        "id": channel.id.to_string(),
        "guild_id": channel.guild.to_string(),
        "name": channel.name,
        "kind": channel_kind_name(&channel.kind),
        "position": channel.position,
        "parent_id": channel.parent.map(|id| id.to_string()),
        "topic": channel.topic
    })
}

fn channel_matches(kind: &ChannelKind, filter: &str) -> bool {
    match filter {
        "all" => true,
        "text" => matches!(
            kind,
            ChannelKind::Text
                | ChannelKind::Announcement
                | ChannelKind::Forum
                | ChannelKind::Media
                | ChannelKind::PublicThread
                | ChannelKind::AnnouncementThread
                | ChannelKind::PrivateThread
        ),
        "voice" => matches!(kind, ChannelKind::Voice),
        "stage" => matches!(kind, ChannelKind::Stage),
        "category" => matches!(kind, ChannelKind::Category),
        _ => false,
    }
}

fn is_voice(kind: &ChannelKind) -> bool {
    matches!(kind, ChannelKind::Voice | ChannelKind::Stage)
}

fn member_json(member: nelfie::api::discord_types::Member) -> Value {
    let display_name = member
        .nick
        .as_deref()
        .or(member.user.global_name.as_deref())
        .unwrap_or(&member.user.name)
        .to_owned();
    json!({
        "guild_id": member.guild.to_string(),
        "user_id": member.user.id.to_string(),
        "username": member.user.name,
        "global_name": member.user.global_name,
        "display_name": display_name,
        "nickname": member.nick,
        "joined_at_ms": member.joined_at_ms,
        "avatar_hash": member.avatar_hash,
        "banner_hash": member.banner_hash,
        "avatar_decoration_hash": member.avatar_decoration_hash,
        "bot": member.user.bot,
        "role_ids": member.roles.into_iter().map(|role| role.to_string()).collect::<Vec<_>>()
    })
}

fn member_name_matches(member: &nelfie::api::discord_types::Member, query: &str) -> bool {
    member.user.name.to_lowercase().starts_with(query)
        || member
            .user
            .global_name
            .as_deref()
            .is_some_and(|name| name.to_lowercase().starts_with(query))
        || member
            .nick
            .as_deref()
            .is_some_and(|name| name.to_lowercase().starts_with(query))
}

fn member_name_matches_exact(member: &nelfie::api::discord_types::Member, query: &str) -> bool {
    member.user.name.eq_ignore_ascii_case(query)
        || member
            .user
            .global_name
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(query))
        || member
            .nick
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case(query))
}

fn channel_from_input(
    input: &DiscordInput,
    context: Option<&ToolContext>,
) -> Result<u64, CallError> {
    input
        .channel_id
        .as_deref()
        .map(parse_snowflake)
        .transpose()?
        .or_else(|| context.and_then(|context| context.channel))
        .ok_or(CallError::InvalidArgument)
}

fn message_ref(
    input: &DiscordInput,
    context: Option<&ToolContext>,
) -> Result<MessageRef, CallError> {
    Ok(MessageRef {
        channel: channel_from_input(input, context)?,
        message: parse_snowflake(
            input
                .message_id
                .as_deref()
                .ok_or(CallError::InvalidArgument)?,
        )?,
    })
}

fn parse_emoji(value: &str) -> Result<Emoji, CallError> {
    if value.is_empty() || value.len() > 100 {
        return Err(CallError::InvalidArgument);
    }
    if (value.starts_with("<:") || value.starts_with("<a:")) && value.ends_with('>') {
        let id = value
            .trim_end_matches('>')
            .rsplit_once(':')
            .map(|(_, id)| id)
            .ok_or(CallError::InvalidArgument)?;
        return Ok(Emoji::Custom(parse_snowflake(id)?));
    }
    Ok(Emoji::Unicode(value.to_owned()))
}

fn ok_result(value: Value) -> ToolValue {
    ToolValue {
        body: value.to_string(),
        attachments: Vec::new(),
    }
}

async fn recent_messages(input: RecentMessagesInput) -> Result<ToolValue, CallError> {
    let channel = parse_snowflake(&input.channel_id)?;
    let limit = input.limit.unwrap_or(10);
    if !(1..=10).contains(&limit)
        || input
            .after_cursor
            .as_ref()
            .is_some_and(|cursor| cursor.len() > 4096)
    {
        return Err(CallError::InvalidArgument);
    }
    let page = discord_message::list(
        channel,
        PageRequest {
            after: input.after_cursor,
            limit,
        },
    )
    .await
    .map_err(map_discord_error)?;
    Ok(ok_result(json!({
        "channel_id": channel.to_string(),
        "items": page.items.into_iter().map(message_json).collect::<Vec<_>>(),
        "next_cursor": page.next
    })))
}

async fn search_messages(
    input: &DiscordInput,
    context: Option<&ToolContext>,
) -> Result<ToolValue, CallError> {
    let query = input
        .query
        .as_deref()
        .map(str::trim)
        .ok_or(CallError::InvalidArgument)?;
    if query.is_empty() || query.chars().count() > 200 {
        return Err(CallError::InvalidArgument);
    }
    let channel = channel_from_input(input, context)?;
    let limit = bounded_limit(input.limit, 50)?;
    let query_lowercase = query.to_lowercase();
    if input
        .after_cursor
        .as_ref()
        .is_some_and(|cursor| cursor.len() > 4096)
    {
        return Err(CallError::InvalidArgument);
    }
    let page = discord_message::list(
        channel,
        PageRequest {
            after: input.after_cursor.clone(),
            limit,
        },
    )
    .await
    .map_err(map_discord_error)?;
    let scanned = page.items.len();
    let mut matched = Vec::new();
    for message in page.items {
        let Some(body) = message.body.as_ref() else {
            return Err(CallError::Unavailable);
        };
        if body.text.to_lowercase().contains(&query_lowercase) {
            matched.push(message_json(message));
        }
    }
    Ok(ok_result(json!({
        "operation": "search_messages",
        "channel_id": channel.to_string(),
        "query": query,
        "scanned_message_count": scanned,
        "items": matched,
        "next_cursor": page.next,
        "truncated": page.next.is_some()
    })))
}

async fn list_recent_users(
    input: &DiscordInput,
    context: Option<&ToolContext>,
) -> Result<ToolValue, CallError> {
    let channel = channel_from_input(input, context)?;
    let limit = bounded_limit(input.limit, 50)?;
    let include_bots = input.include_bots.unwrap_or(false);
    let page = discord_message::list(channel, PageRequest { after: None, limit })
        .await
        .map_err(map_discord_error)?;
    let scanned = page.items.len();
    let mut indices = HashMap::<u64, usize>::new();
    let mut users = Vec::<Value>::new();
    for message in page.items {
        if !include_bots && message.author.bot {
            continue;
        }
        if let Some(index) = indices.get(&message.author.id).copied() {
            let count = users[index]["message_count"].as_u64().unwrap_or(1);
            users[index]["message_count"] = json!(count + 1);
            continue;
        }
        indices.insert(message.author.id, users.len());
        users.push(json!({
            "user_id": message.author.id.to_string(),
            "username": message.author.name,
            "display_name": message.author.name,
            "bot": message.author.bot,
            "online_status": "unknown",
            "last_message_id": message.id.to_string(),
            "last_message_at_ms": message.created_at_ms,
            "message_count": 1
        }));
    }
    Ok(ok_result(json!({
        "operation": "list_recent_users",
        "channel_id": channel.to_string(),
        "scanned_message_count": scanned,
        "include_bots": include_bots,
        "user_count": users.len(),
        "users": users
    })))
}

async fn search_users(input: &DiscordInput) -> Result<ToolValue, CallError> {
    let query = input
        .query
        .as_deref()
        .map(str::trim)
        .ok_or(CallError::InvalidArgument)?;
    if query.is_empty() || query.chars().count() > 100 {
        return Err(CallError::InvalidArgument);
    }
    let limit = bounded_limit(input.limit, 25)?;
    let include_bots = input.include_bots.unwrap_or(false);
    let role = input.role_id.as_deref().map(parse_snowflake).transpose()?;
    let activity_users = if let Some(channel_id) = input.channel_id.as_deref() {
        let channel_id = parse_snowflake(channel_id)?;
        let channel = DiscordChannel::get(channel_id.into())
            .await
            .map_err(map_discord_error)?;
        if is_voice(&channel.kind) {
            Some(
                VoiceStateApi::list(channel_id.into())
                    .await
                    .map_err(map_discord_error)?
                    .into_iter()
                    .map(|state| state.user)
                    .collect::<HashSet<_>>(),
            )
        } else {
            let activity_limit = bounded_limit(input.activity_limit, 100)?;
            Some(
                discord_message::list(
                    channel_id,
                    PageRequest {
                        after: None,
                        limit: activity_limit,
                    },
                )
                .await
                .map_err(map_discord_error)?
                .items
                .into_iter()
                .map(|message| message.author.id)
                .collect::<HashSet<_>>(),
            )
        }
    } else {
        None
    };
    let scan_limit = if role.is_some() || activity_users.is_some() {
        1_000
    } else {
        limit
    };
    let members = DiscordGuildMembers::search(query, scan_limit)
        .await
        .map_err(map_discord_error)?;
    let query = query.to_lowercase();
    let users = members
        .into_iter()
        .filter(|member| {
            let matches_query = member.user.name.to_lowercase().starts_with(&query)
                || member
                    .nick
                    .as_deref()
                    .is_some_and(|nick| nick.to_lowercase().starts_with(&query));
            matches_query
                && (include_bots || !member.user.bot)
                && role.is_none_or(|role| member.roles.contains(&role))
                && activity_users
                    .as_ref()
                    .is_none_or(|users| users.contains(&member.user.id))
        })
        .take(usize::from(limit))
        .map(member_json)
        .collect::<Vec<_>>();
    let channel_id = input.channel_id.as_deref();
    let activity_limit = channel_id.map(|_| input.activity_limit.unwrap_or(100));
    Ok(ok_result(json!({
        "operation": "search_users",
        "query": query,
        "match_type": "username_or_nickname_prefix",
        "filters": {
            "role_id": role.map(|role| role.to_string()),
            "channel_id": channel_id,
            "activity_limit": activity_limit,
            "include_bots": include_bots
        },
        "user_count": users.len(),
        "users": users
    })))
}

async fn get_user_profile(input: &DiscordInput) -> Result<ToolValue, CallError> {
    if input.user_id.is_some() == input.username.is_some() {
        return Err(CallError::InvalidArgument);
    }
    let (user_id, mut guild_member) = if let Some(user_id) = input.user_id.as_deref() {
        (parse_snowflake(user_id)?, None)
    } else {
        let username = input.username.as_deref().unwrap().trim();
        if username.is_empty() || username.chars().count() > 100 {
            return Err(CallError::InvalidArgument);
        }
        let mut candidates = DiscordGuildMembers::search(username, 100)
            .await
            .map_err(map_discord_error)?;
        let username_lowercase = username.to_lowercase();
        let exact_count = candidates
            .iter()
            .filter(|member| member_name_matches_exact(member, username))
            .count();
        candidates.retain(|member| {
            if exact_count > 0 {
                member_name_matches_exact(member, username)
            } else {
                member_name_matches(member, &username_lowercase)
            }
        });
        if candidates.is_empty() {
            return Err(CallError::NotFound);
        }
        if candidates.len() > 1 {
            return Ok(ok_result(json!({
                "operation": "get_user_profile",
                "status": "ambiguous",
                "candidates": candidates.into_iter().map(member_json).collect::<Vec<_>>()
            })));
        }
        let member = candidates.into_iter().next().ok_or(CallError::NotFound)?;
        (member.user.id, Some(member))
    };

    if guild_member.is_none() {
        guild_member = match DiscordGuildMemberProfile::new(user_id.into()).get().await {
            Ok(member) => Some(member),
            Err(DiscordError::Call(CallError::NotFound)) => None,
            Err(DiscordError::Call(CallError::NotDeclared | CallError::PermissionDenied)) => None,
            Err(error) => return Err(map_discord_error(error)),
        };
    }

    let profile_api = DiscordProfiles::new(user_id.into());
    let profile = profile_api.get().await.map_err(map_discord_error)?;
    let mut files = Vec::new();
    let mut image_info = Vec::new();
    let mut requested_images = Vec::new();
    if input.include_profile_images.unwrap_or(true) {
        for (kind, label, available) in [
            (
                ProfileImageSource::User(ProfileImageKind::Avatar),
                "avatar",
                profile.avatar_hash.is_some(),
            ),
            (
                ProfileImageSource::User(ProfileImageKind::Banner),
                "banner",
                profile.banner_hash.is_some(),
            ),
            (
                ProfileImageSource::User(ProfileImageKind::AvatarDecoration),
                "avatar-decoration",
                profile.avatar_decoration_hash.is_some(),
            ),
        ] {
            if available {
                requested_images.push((label, kind));
            }
        }
        if let Some(member) = &guild_member {
            for (kind, label, available) in [
                (
                    MemberProfileImageKind::Avatar,
                    "guild-avatar",
                    member.avatar_hash.is_some(),
                ),
                (
                    MemberProfileImageKind::Banner,
                    "guild-banner",
                    member.banner_hash.is_some(),
                ),
                (
                    MemberProfileImageKind::AvatarDecoration,
                    "guild-avatar-decoration",
                    member.avatar_decoration_hash.is_some(),
                ),
            ] {
                if available {
                    requested_images.push((label, ProfileImageSource::GuildMember(kind)));
                }
            }
        }
    }
    let mut guild_images_authorized = true;
    for (label, source) in requested_images {
        let result = match source {
            ProfileImageSource::User(kind) => profile_api.read_image(kind).await,
            ProfileImageSource::GuildMember(kind) => {
                DiscordGuildMemberProfile::new(user_id.into())
                    .read_image(kind)
                    .await
            }
        };
        let binary = match result {
            Ok(binary) => binary,
            Err(DiscordError::Call(CallError::NotDeclared | CallError::PermissionDenied))
                if matches!(source, ProfileImageSource::GuildMember(_)) =>
            {
                guild_images_authorized = false;
                continue;
            }
            Err(error) => return Err(map_discord_error(error)),
        };
        if binary
            .length
            .is_some_and(|length| length > 16 * 1024 * 1024)
        {
            return Err(CallError::LimitExceeded);
        }
        let name = format!("user-{user_id}-{label}");
        image_info.push(json!({"name": name, "mime": binary.mime, "length": binary.length}));
        files.push(File { name, data: binary });
    }

    let guild_profile = guild_member.map(|member| {
        let display_name = member
            .nick
            .as_deref()
            .or(member.user.global_name.as_deref())
            .unwrap_or(&member.user.name)
            .to_owned();
        json!({
            "guild_id": member.guild.to_string(),
            "user_id": member.user.id.to_string(),
            "username": member.user.name,
            "global_name": member.user.global_name,
            "nickname": member.nick,
            "display_name": display_name,
            "joined_at_ms": member.joined_at_ms,
            "role_ids": member.roles.into_iter().map(|role| role.to_string()).collect::<Vec<_>>(),
            "avatar_hash": member.avatar_hash,
            "banner_hash": member.banner_hash,
            "avatar_decoration_hash": member.avatar_decoration_hash
        })
    });
    Ok(ToolValue {
        body: json!({
            "operation": "get_user_profile",
            "status": "ok",
            "user_id": profile.user.id.to_string(),
            "username": profile.user.name,
            "global_name": profile.user.global_name,
            "bot": profile.user.bot,
            "system": profile.system,
            "discriminator": profile.discriminator,
            "created_at_ms": profile.created_at_ms,
            "avatar_hash": profile.avatar_hash,
            "banner_hash": profile.banner_hash,
            "avatar_decoration_hash": profile.avatar_decoration_hash,
            "accent_color": profile.accent_color,
            "profile_url": format!("https://discord.com/users/{user_id}"),
            "guild_profile": guild_profile,
            "profile_images": image_info,
            "note": if !input.include_profile_images.unwrap_or(true) {
                "profile images were not requested"
            } else if guild_images_authorized {
                "available profile images are attached to this tool result"
            } else {
                "guild profile image permission is missing; global images are attached when available"
            }
        })
        .to_string(),
        attachments: files,
    })
}

async fn list_channels(
    filter: &str,
    include_members: bool,
    voice_only: bool,
) -> Result<ToolValue, CallError> {
    if !matches!(filter, "all" | "text" | "voice" | "stage" | "category") {
        return Err(CallError::InvalidArgument);
    }
    let mut channels = DiscordGuildChannels::in_guild()
        .await
        .map_err(map_discord_error)?;
    channels.retain(|channel| {
        if voice_only {
            is_voice(&channel.kind)
        } else {
            channel_matches(&channel.kind, filter)
        }
    });
    channels.sort_by_key(|channel| (channel.position.unwrap_or(i32::MAX), channel.id));
    let truncated = include_members && channels.len() > MAX_VOICE_MEMBER_CHANNELS;
    let mut results = Vec::with_capacity(channels.len());
    for (index, channel) in channels.into_iter().enumerate() {
        let with_members =
            include_members && index < MAX_VOICE_MEMBER_CHANNELS && is_voice(&channel.kind);
        let members = if with_members {
            Some(
                VoiceStateApi::list(channel.id.into())
                    .await
                    .map_err(map_discord_error)?
                    .into_iter()
                    .map(|state| {
                        json!({
                            "user_id": state.user.to_string(),
                            "muted": state.muted,
                            "deafened": state.deafened
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let mut result = channel_json(channel);
        if let Some(object) = result.as_object_mut() {
            object.insert("members".to_owned(), json!(members));
            object.insert("members_loaded".to_owned(), json!(with_members));
        }
        results.push(result);
    }
    Ok(ok_result(json!({
        "operation": if voice_only { "list_voice_channels" } else { "list_channels" },
        "channel_count": results.len(),
        "members_included": include_members,
        "member_lists_truncated": truncated,
        "channels": results
    })))
}

async fn list_voice_members(channel: u64) -> Result<ToolValue, CallError> {
    let channel_info = DiscordChannel::get(channel.into())
        .await
        .map_err(map_discord_error)?;
    if !is_voice(&channel_info.kind) {
        return Err(CallError::InvalidArgument);
    }
    let members = VoiceStateApi::list(channel.into())
        .await
        .map_err(map_discord_error)?
        .into_iter()
        .map(|state| {
            json!({
                "user_id": state.user.to_string(),
                "channel_id": state.channel.map(|id| id.to_string()),
                "muted": state.muted,
                "deafened": state.deafened
            })
        })
        .collect::<Vec<_>>();
    Ok(ok_result(json!({
        "operation": "list_voice_members",
        "channel": channel_json(channel_info),
        "member_count": members.len(),
        "members": members
    })))
}

async fn invoke_discord(
    input: DiscordInput,
    context: Option<ToolContext>,
) -> Result<ToolValue, CallError> {
    let context = context.as_ref();
    match input.operation.as_str() {
        "fetch_message" => {
            let target = message_ref(&input, context)?;
            let message = discord_message::get(target.clone())
                .await
                .map_err(map_discord_error)?;
            if message.id != target.message || message.channel != target.channel {
                return Err(CallError::InvalidResult);
            }
            Ok(ok_result(json!({
                "operation": "fetch_message",
                "message": message_json(message)
            })))
        }
        "search_messages" => search_messages(&input, context).await,
        "edit_message" => {
            let target = message_ref(&input, context)?;
            let content = input.content.as_deref().ok_or(CallError::InvalidArgument)?;
            if content.trim().is_empty() {
                return Err(CallError::InvalidArgument);
            }
            if content.chars().count() > 2_000 {
                return Err(CallError::LimitExceeded);
            }
            let message = discord_message::edit(
                target.clone(),
                EditMessage {
                    text: Some(content.to_owned()),
                    embeds: None,
                    keep_attachments: None,
                    add_attachments: Vec::new(),
                    buttons: None,
                    mentions: None,
                    suppress_embeds: None,
                },
            )
            .await
            .map_err(map_discord_error)?;
            Ok(ok_result(json!({
                "operation": "edit_message",
                "status": "edited",
                "message": message_json(message)
            })))
        }
        "add_reaction" | "remove_reaction" => {
            let target = message_ref(&input, context)?;
            let emoji = parse_emoji(
                input
                    .reaction
                    .as_deref()
                    .ok_or(CallError::InvalidArgument)?,
            )?;
            let reactions = DiscordReactions::new(target.channel.into(), target.message.into());
            if input.operation == "add_reaction" {
                reactions.add(emoji).await.map_err(map_discord_error)?;
            } else {
                reactions
                    .remove_own(emoji)
                    .await
                    .map_err(map_discord_error)?;
            }
            Ok(ok_result(json!({
                "operation": input.operation,
                "status": "completed",
                "channel_id": target.channel.to_string(),
                "message_id": target.message.to_string()
            })))
        }
        "create_thread" => {
            let channel = channel_from_input(&input, context)?;
            let name = input
                .name
                .as_deref()
                .map(str::trim)
                .ok_or(CallError::InvalidArgument)?;
            if name.is_empty() || name.chars().count() > 100 {
                return Err(CallError::InvalidArgument);
            }
            let kind = match input.thread_type.as_deref().unwrap_or("public") {
                "public" => ThreadKind::PublicThread,
                "private" => ThreadKind::PrivateThread,
                _ => return Err(CallError::InvalidArgument),
            };
            let message = input
                .message_id
                .as_deref()
                .map(parse_snowflake)
                .transpose()?;
            let threads = DiscordThreads::new(channel.into());
            let thread = match message {
                Some(message) => threads
                    .from_message(message.into(), name, kind)
                    .await
                    .map_err(map_discord_error)?,
                None => threads
                    .create(name, kind)
                    .await
                    .map_err(map_discord_error)?,
            };
            Ok(ok_result(json!({
                "operation": "create_thread",
                "status": "created",
                "channel": channel_json(thread)
            })))
        }
        "list_channels" => {
            let filter = input.channel_type.as_deref().unwrap_or("all");
            list_channels(filter, input.include_members.unwrap_or(false), false).await
        }
        "list_voice_channels" => {
            list_channels("all", input.include_members.unwrap_or(true), true).await
        }
        "list_voice_members" => {
            let channel = channel_from_input(&input, context)?;
            list_voice_members(channel).await
        }
        "get_user_profile" => get_user_profile(&input).await,
        "search_users" => search_users(&input).await,
        "list_recent_users" => list_recent_users(&input, context).await,
        _ => Err(CallError::InvalidArgument),
    }
}

impl Guest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![
            ToolDefinition {
                id: tool_id(DISCORD_TOOL),
                description: "Guild内のDiscord参照・検索・編集・Reaction・Thread・Channel・Member操作を提供します。送信はdiscord-reply、添付の一覧と読取はfile Toolを使います。Guild IDは導入Guildに固定され、別Guildは指定できません。"
                    .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "operation": {"type": "string", "enum": [
                            "fetch_message", "search_messages", "edit_message",
                            "add_reaction", "remove_reaction", "create_thread",
                            "list_channels", "list_voice_channels", "list_voice_members",
                            "get_user_profile", "search_users", "list_recent_users"
                        ]},
                        "channel_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "省略時は会話Channelを使う操作があります。"
                        },
                        "message_id": {"type": "string", "pattern": "^[0-9]{1,20}$"},
                        "user_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "get_user_profileでusernameとどちらか一方を指定。"},
                        "username": {"type": "string", "description": "get_user_profileでGuild内のusername / nickname prefixを検索。結果中のglobal nameも完全一致に使う。曖昧な場合は候補を返す。"},
                        "reaction": {"type": "string", "description": "Unicode絵文字またはDiscord Custom Emoji表記。"},
                        "name": {"type": "string", "maxLength": 100, "description": "create_threadで使う名前。"},
                        "thread_type": {"type": "string", "enum": ["public", "private"]},
                        "content": {"type": "string", "maxLength": 2000, "description": "edit_messageの本文。送信はdiscord-replyを使用。"},
                        "query": {"type": "string", "maxLength": 200, "description": "search_messagesの本文部分一致、またはsearch_usersのusername / nickname prefix検索。"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 100},
                        "after_cursor": {"type": "string", "maxLength": 4096, "description": "search_messagesの次ページに前回のnext_cursorを渡す。"},
                        "role_id": {"type": "string", "pattern": "^[0-9]{1,20}$", "description": "search_usersのGuild Role filter。"},
                        "include_bots": {"type": "boolean", "description": "search_users / list_recent_usersでBotを含める。既定false。"},
                        "activity_limit": {"type": "integer", "minimum": 1, "maximum": 100, "description": "search_usersがテキストChannel参加者を絞る際に走査する直近Message数。"},
                        "channel_type": {"type": "string", "enum": ["all", "text", "voice", "stage", "category"], "description": "list_channelsの種別filter。"},
                        "include_members": {"type": "boolean", "description": "Voice / Stage Channelの参加者を含める。最大64 Channelまで。"},
                        "include_profile_images": {"type": "boolean", "description": "get_user_profileでGlobalとGuildのAvatar / Banner / DecorationをTool添付として渡す。既定true。"}
                    },
                    "required": ["operation"],
                    "additionalProperties": false
                }).to_string(),
                accepts_attachments: false,
            },
            ToolDefinition {
                id: tool_id(RECENT_MESSAGES_TOOL),
                description: "指定Channelの最近のMessageを1回最大10件で取得します。Snowflake IDは10進文字列、after_cursorは前回の応答をそのまま渡します。"
                    .to_owned(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "channel_id": {"type": "string", "pattern": "^[0-9]{1,20}$"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 10},
                        "after_cursor": {"type": "string", "maxLength": 4096}
                    },
                    "required": ["channel_id"],
                    "additionalProperties": false
                }).to_string(),
                accepts_attachments: false,
            },
        ])
    }

    async fn invoke(
        _requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        if id.plugin != "discord-tools" || !arguments.attachments.is_empty() {
            return Err(CallError::InvalidArgument);
        }
        match id.name.as_str() {
            RECENT_MESSAGES_TOOL => {
                let input: RecentMessagesInput = serde_json::from_str(&arguments.body)
                    .map_err(|_| CallError::InvalidArgument)?;
                recent_messages(input).await
            }
            DISCORD_TOOL => {
                let input: DiscordInput = serde_json::from_str(&arguments.body)
                    .map_err(|_| CallError::InvalidArgument)?;
                invoke_discord(input, context).await
            }
            _ => Err(CallError::InvalidArgument),
        }
    }
}

export!(Plugin);
