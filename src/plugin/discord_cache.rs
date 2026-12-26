use std::collections::HashSet;
use std::sync::Mutex;

use twilight_cache_inmemory::{
    CacheableMessage, CacheableModels, ResourceType,
    model::{
        CachedEmoji, CachedGuild, CachedMember, CachedPresence, CachedSticker, CachedVoiceState,
    },
};
use twilight_model::{
    channel::{Channel, Message, StageInstance, message::Reaction},
    gateway::{Intents, event::Event},
    guild::{GuildIntegration, Role, scheduled_event::GuildScheduledEvent},
    id::{
        Id,
        marker::{ChannelMarker, GuildMarker, MessageMarker, UserMarker},
    },
    user::{CurrentUser, User},
};

const MESSAGE_CACHE_SIZE: usize = 50;

#[derive(Clone, Debug, PartialEq)]
struct FullMessage(Message);

impl From<Message> for FullMessage {
    fn from(message: Message) -> Self {
        Self(message)
    }
}

impl PartialEq<Message> for FullMessage {
    fn eq(&self, other: &Message) -> bool {
        self.0 == *other
    }
}

impl CacheableMessage for FullMessage {
    fn reactions(&self) -> &[Reaction] {
        &self.0.reactions
    }

    fn reactions_mut(&mut self) -> &mut [Reaction] {
        &mut self.0.reactions
    }

    fn retain_reactions(&mut self, filter: impl FnMut(&Reaction) -> bool) {
        self.0.reactions.retain(filter);
    }

    fn clear_reactions(&mut self) {
        self.0.reactions.clear();
    }

    fn add_reaction(&mut self, reaction: Reaction) {
        self.0.reactions.push(reaction);
    }

    fn remove_reaction(&mut self, index: usize) {
        self.0.reactions.remove(index);
    }
}

#[derive(Clone, Debug)]
struct CoreCacheModels;

impl CacheableModels for CoreCacheModels {
    type Channel = Channel;
    type CurrentUser = CurrentUser;
    type Emoji = CachedEmoji;
    type Guild = CachedGuild;
    type GuildIntegration = GuildIntegration;
    type GuildScheduledEvent = GuildScheduledEvent;
    type Member = CachedMember;
    type Message = FullMessage;
    type Presence = CachedPresence;
    type Role = Role;
    type StageInstance = StageInstance;
    type Sticker = CachedSticker;
    type User = User;
    type VoiceState = CachedVoiceState;
}

/// Core-owned shared Discord state. Authorization decisions themselves are never cached.
pub(crate) struct DiscordCache {
    cache: twilight_cache_inmemory::InMemoryCache<CoreCacheModels>,
    complete_guilds: Mutex<HashSet<u64>>,
    complete_members: Mutex<HashSet<(u64, u64)>>,
}

impl DiscordCache {
    pub fn new(intents: Intents) -> Self {
        let mut resources = ResourceType::GUILD
            | ResourceType::CHANNEL
            | ResourceType::ROLE
            | ResourceType::MESSAGE
            | ResourceType::USER
            | ResourceType::USER_CURRENT;
        if intents.contains(Intents::GUILD_MEMBERS) {
            resources |= ResourceType::MEMBER;
        }
        Self {
            cache: twilight_cache_inmemory::InMemoryCache::<CoreCacheModels>::builder()
                .resource_types(resources)
                .message_cache_size(MESSAGE_CACHE_SIZE)
                .build(),
            complete_guilds: Mutex::new(HashSet::new()),
            complete_members: Mutex::new(HashSet::new()),
        }
    }

    /// Apply a Gateway event before publishing it to Core or Plugin subscribers.
    pub fn update(&self, event: &Event) {
        if matches!(
            event,
            Event::GatewayReconnect
                | Event::GatewayClose(_)
                | Event::GatewayInvalidateSession(_)
                | Event::Resumed
        ) {
            self.clear();
            return;
        }

        self.cache.update(event);
        match event {
            Event::GuildCreate(guild) => match guild.as_ref() {
                twilight_model::gateway::payload::incoming::GuildCreate::Available(guild) => {
                    if let Ok(mut complete) = self.complete_guilds.lock() {
                        complete.insert(guild.id.get());
                    }
                }
                twilight_model::gateway::payload::incoming::GuildCreate::Unavailable(guild) => {
                    self.remove_guild(guild.id.get());
                }
            },
            Event::GuildDelete(guild) => self.remove_guild(guild.id.get()),
            Event::MemberAdd(member) => {
                self.mark_member(member.guild_id.get(), member.user.id.get())
            }
            Event::MemberUpdate(member) => {
                self.mark_member(member.guild_id.get(), member.user.id.get())
            }
            Event::MemberChunk(chunk) => {
                for member in &chunk.members {
                    self.mark_member(chunk.guild_id.get(), member.user.id.get());
                }
            }
            Event::MemberRemove(member) => {
                if let Ok(mut complete) = self.complete_members.lock() {
                    complete.remove(&(member.guild_id.get(), member.user.id.get()));
                }
            }
            _ => {}
        }
    }

    pub fn invalidate(&self) {
        self.clear();
    }

    fn clear(&self) {
        self.cache.clear();
        if let Ok(mut complete) = self.complete_guilds.lock() {
            complete.clear();
        }
        if let Ok(mut complete) = self.complete_members.lock() {
            complete.clear();
        }
    }

    fn remove_guild(&self, guild: u64) {
        if let Ok(mut complete) = self.complete_guilds.lock() {
            complete.remove(&guild);
        }
        if let Ok(mut complete) = self.complete_members.lock() {
            complete.retain(|(member_guild, _)| *member_guild != guild);
        }
    }

    fn mark_member(&self, guild: u64, user: u64) {
        if let Ok(mut complete) = self.complete_members.lock() {
            complete.insert((guild, user));
        }
    }

    pub fn guild(&self, guild: u64) -> Option<(u64, String)> {
        if !self.complete_guilds.lock().ok()?.contains(&guild) {
            return None;
        }
        let guild = self.cache.guild(Id::<GuildMarker>::new(guild))?;
        Some((guild.id().get(), guild.name().to_owned()))
    }

    pub fn channel(&self, channel: u64) -> Option<Channel> {
        let channel = self
            .cache
            .channel(Id::<ChannelMarker>::new(channel))?
            .value()
            .clone();
        Some(channel)
    }

    pub fn guild_channels(&self, guild: u64) -> Option<Vec<Channel>> {
        if !self.complete_guilds.lock().ok()?.contains(&guild) {
            return None;
        }
        let ids = self.cache.guild_channels(Id::<GuildMarker>::new(guild))?;
        let mut channels = ids
            .iter()
            .map(|id| self.channel(id.get()))
            .collect::<Option<Vec<_>>>()?;
        if channels
            .iter()
            .any(|channel| channel.guild_id.map(Id::get) != Some(guild))
        {
            return None;
        }
        channels.sort_unstable_by_key(|channel| channel.id.get());
        Some(channels)
    }

    pub fn roles(&self, guild: u64) -> Option<Vec<Role>> {
        if !self.complete_guilds.lock().ok()?.contains(&guild) {
            return None;
        }
        let ids = self.cache.guild_roles(Id::<GuildMarker>::new(guild))?;
        let mut roles = ids
            .iter()
            .map(|id| {
                let role = self.cache.role(*id)?;
                (role.guild_id().get() == guild).then(|| role.resource().clone())
            })
            .collect::<Option<Vec<_>>>()?;
        roles.sort_unstable_by_key(|role| role.id.get());
        Some(roles)
    }

    pub fn member_roles(&self, guild: u64, user: u64) -> Option<Vec<u64>> {
        if !self.complete_guilds.lock().ok()?.contains(&guild)
            || !self.complete_members.lock().ok()?.contains(&(guild, user))
        {
            return None;
        }
        Some(
            self.cache
                .member(Id::<GuildMarker>::new(guild), Id::<UserMarker>::new(user))?
                .roles()
                .iter()
                .map(|role| role.get())
                .collect(),
        )
    }

    pub fn message(&self, message: u64) -> Option<Message> {
        Some(
            self.cache
                .message(Id::<MessageMarker>::new(message))?
                .value()
                .0
                .clone(),
        )
    }

    pub fn user(&self, user: u64) -> Option<User> {
        Some(
            self.cache
                .user(Id::<UserMarker>::new(user))?
                .value()
                .clone(),
        )
    }

    pub fn current_user_id(&self) -> Option<u64> {
        self.cache.current_user().map(|user| user.id.get())
    }

    pub fn bot_permissions(
        &self,
        channel: u64,
        user: u64,
    ) -> Option<twilight_model::guild::Permissions> {
        if !self
            .member_roles(self.channel(channel)?.guild_id?.get(), user)
            .is_some()
        {
            return None;
        }
        self.cache
            .permissions()
            .in_channel(
                Id::<UserMarker>::new(user),
                Id::<ChannelMarker>::new(channel),
            )
            .ok()
    }
}

#[cfg(test)]
mod tests {
    use twilight_model::gateway::{Intents, event::Event};
    use twilight_model::id::Id;

    use super::{DiscordCache, MESSAGE_CACHE_SIZE};

    #[test]
    fn member_cache_is_opt_in_and_message_retention_is_explicit() {
        let default = DiscordCache::new(Intents::GUILDS | Intents::GUILD_MESSAGES);
        let enabled =
            DiscordCache::new(Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::GUILD_MEMBERS);
        assert!(default.member_roles(1, 2).is_none());
        assert!(enabled.member_roles(1, 2).is_none());
        assert_eq!(MESSAGE_CACHE_SIZE, 50);
        assert_eq!(default.cache.config().message_cache_size(), 50);

        let member = serde_json::from_value(serde_json::json!({
            "guild_id": "1",
            "user": {"id": "2", "username": "cached", "discriminator": "0"},
            "roles": ["3"],
            "joined_at": "2026-12-06T00:00:00+00:00",
            "deaf": false,
            "mute": false,
            "flags": 0,
            "pending": false
        }))
        .unwrap();
        let event = Event::MemberAdd(Box::new(member));
        default.update(&event);
        enabled.update(&event);
        assert!(default.cache.member(Id::new(1), Id::new(2)).is_none());
        assert!(enabled.cache.member(Id::new(1), Id::new(2)).is_some());
    }

    #[test]
    fn reconnect_invalidation_removes_cached_objects_and_completeness() {
        let cache = DiscordCache::new(Intents::GUILDS | Intents::GUILD_MESSAGES);
        cache.invalidate();
        assert!(cache.guild(1).is_none());
        assert!(cache.guild_channels(1).is_none());
        assert!(cache.message(1).is_none());
    }

    #[test]
    fn resumed_session_discards_old_state_but_accepts_new_individual_snapshots() {
        let cache = DiscordCache::new(Intents::GUILDS | Intents::GUILD_MESSAGES);
        let message = serde_json::from_value(serde_json::json!({
            "id": "9",
            "channel_id": "10",
            "guild_id": "7",
            "author": {"id": "20", "username": "author", "discriminator": "0"},
            "content": "old epoch",
            "timestamp": "2026-12-06T00:00:00+00:00",
            "type": 0,
            "tts": false,
            "pinned": false,
            "mention_everyone": false,
            "attachments": [],
            "embeds": [],
            "mention_roles": [],
            "mentions": []
        }))
        .unwrap();
        cache.update(&Event::MessageCreate(Box::new(message)));
        assert!(cache.message(9).is_some());
        cache.update(&Event::Resumed);
        assert!(cache.message(9).is_none());

        let channel = serde_json::from_value(serde_json::json!({
            "id": "10",
            "guild_id": "7",
            "type": 0,
            "name": "after-resume",
            "position": 0,
            "permission_overwrites": []
        }))
        .unwrap();
        cache.update(&Event::ChannelCreate(Box::new(channel)));
        let channel = cache.channel(10).unwrap();
        assert_eq!(channel.guild_id.map(Id::get), Some(7));
        assert!(cache.guild_channels(7).is_none());
        assert!(cache.roles(7).is_none());
    }

    #[test]
    fn complete_guild_snapshot_serves_channel_and_role_reads() {
        let role = |id: &str, name: &str| {
            serde_json::json!({
                "id": id,
                "color": 0,
                "colors": {"primary_color": 0, "secondary_color": null, "tertiary_color": null},
                "hoist": false,
                "icon": null,
                "managed": false,
                "mentionable": false,
                "name": name,
                "permissions": "0",
                "position": 0,
                "flags": 0,
                "tags": null,
                "unicode_emoji": null
            })
        };
        let guild = serde_json::from_value(serde_json::json!({
            "afk_timeout": 0,
            "channels": [{
                "id": "10",
                "type": 0,
                "name": "general",
                "position": 0,
                "permission_overwrites": []
            }],
            "default_message_notifications": 0,
            "explicit_content_filter": 0,
            "features": [],
            "id": "7",
            "mfa_level": 0,
            "name": "guild",
            "nsfw_level": 0,
            "owner_id": "2",
            "preferred_locale": "en-US",
            "premium_progress_bar_enabled": false,
            "roles": [role("7", "@everyone"), role("3", "plugin")],
            "system_channel_flags": 0,
            "verification_level": 0
        }))
        .unwrap();
        let cache = DiscordCache::new(Intents::GUILDS);
        cache.update(&Event::GuildCreate(Box::new(
            twilight_model::gateway::payload::incoming::GuildCreate::Available(guild),
        )));

        assert_eq!(cache.guild(7).unwrap().1, "guild");
        assert_eq!(cache.channel(10).unwrap().guild_id.map(Id::get), Some(7));
        assert_eq!(cache.guild_channels(7).unwrap().len(), 1);
        let roles = cache.roles(7).unwrap();
        assert_eq!(roles.len(), 2);
        assert!(roles.iter().any(|role| role.id.get() == 3));
    }

    #[test]
    fn message_create_is_cached_before_dispatch_and_retention_is_bounded() {
        let cache = DiscordCache::new(Intents::GUILDS | Intents::GUILD_MESSAGES);
        for id in 1..=MESSAGE_CACHE_SIZE as u64 + 1 {
            let event = serde_json::from_value(serde_json::json!({
                "id": id.to_string(),
                "channel_id": "10",
                "guild_id": "7",
                "author": {"id": "20", "username": "author", "discriminator": "0"},
                "content": format!("message-{id}"),
                "timestamp": "2026-12-06T00:00:00+00:00",
                "type": 0,
                "tts": false,
                "pinned": false,
                "mention_everyone": false,
                "attachments": [],
                "embeds": [],
                "mention_roles": [],
                "mentions": []
            }))
            .unwrap();
            cache.update(&Event::MessageCreate(Box::new(event)));
        }

        assert!(cache.message(1).is_none());
        assert_eq!(
            cache
                .message(MESSAGE_CACHE_SIZE as u64 + 1)
                .unwrap()
                .content,
            format!("message-{}", MESSAGE_CACHE_SIZE + 1)
        );
        cache.update(&Event::GatewayReconnect);
        assert!(cache.message(MESSAGE_CACHE_SIZE as u64 + 1).is_none());
    }
}
