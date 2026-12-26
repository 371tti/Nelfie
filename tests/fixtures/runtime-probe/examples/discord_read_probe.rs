wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-read-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/discord-guild@0.2.0;
            import nelfie:api/discord-current-user@0.2.0;
            import nelfie:api/discord-guild-channels@0.2.0;
            import nelfie:api/discord-guild-member@0.2.0;
            import nelfie:api/discord-channel@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/discord-attachment@0.2.0;
            import nelfie:api/discord-reaction@0.2.0;
            import nelfie:api/discord-thread@0.2.0;
            import nelfie:api/discord-user-profile@0.2.0;
            import nelfie:api/discord-member@0.2.0;
            import nelfie:api/discord-ban@0.2.0;
            import nelfie:api/discord-event@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::CallError as ApiCallError;
use nelfie::api::common::{Binary, File};
use nelfie::api::discord_types::{
    AttachmentRef, Button, ButtonTarget, ChannelKind, DiscordError, Draft, EditMessage, Embed,
    EmbedField, Emoji, Event as DiscordEvent, EventFilter, EventKind, MemberProfileImageKind,
    MentionPolicy, MessageRef, PageRequest, Poll, ProfileImageKind, SendMessage, ThreadKind,
};
use nelfie::api::plugin_config;
use nelfie::api::{
    discord_attachment, discord_ban, discord_channel, discord_current_user, discord_event,
    discord_guild, discord_guild_channels, discord_guild_member, discord_member, discord_message,
    discord_reaction, discord_thread, discord_types, discord_user_profile,
};

nelfie_plugin_sdk::channel_api!(DiscordChannel, discord_channel, discord_types, DiscordError);
nelfie_plugin_sdk::guild_channels_api!(
    DiscordGuildChannels,
    discord_guild_channels,
    discord_types,
    DiscordError
);
nelfie_plugin_sdk::guild_api!(DiscordGuild, discord_guild, discord_types, DiscordError);
nelfie_plugin_sdk::guild_member_api!(
    DiscordGuildMembers,
    discord_guild_member,
    discord_types,
    DiscordError
);
nelfie_plugin_sdk::current_user_api!(BotIdentity, discord_current_user, DiscordError);
nelfie_plugin_sdk::binary_api!(
    read_binary,
    nelfie::api::common::Binary,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::attachment_api!(
    DiscordAttachments,
    discord_attachment,
    discord_types,
    Binary,
    DiscordError,
    read_binary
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
nelfie_plugin_sdk::reaction_api!(
    DiscordReactions,
    discord_reaction,
    discord_types,
    DiscordError
);
nelfie_plugin_sdk::thread_api!(DiscordThreads, discord_thread, discord_types, DiscordError);

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let config = plugin_config::get().await?;
        match config.as_str() {
            r#"{"case":"full"}"# => read_all(true).await,
            // This case models the Twilight adapter's result when message content is withheld.
            r#"{"case":"body-hidden"}"# => read_all(false).await,
            r#"{"case":"scope-denied"}"# => verify_scope_denied().await,
            r#"{"case":"plugin-history-denied"}"# => verify_history_denied().await,
            r#"{"case":"bot-history-denied"}"# => verify_history_denied().await,
            r#"{"case":"reaction-thread-denied"}"# => verify_reaction_thread_denied().await,
            r#"{"case":"moderation-denied"}"# => verify_moderation_denied().await,
            r#"{"case":"manage-messages"}"# => verify_managed_delete().await,
            r#"{"case":"write-full"}"# => verify_send_and_edit().await,
            r#"{"case":"write-plugin-denied"}"# => verify_send_denied(Vec::new()).await,
            r#"{"case":"write-bot-denied"}"# => verify_send_denied(Vec::new()).await,
            r#"{"case":"write-sticker-denied"}"# => verify_send_denied(vec![2]).await,
            r#"{"case":"write-attachment-denied"}"# => verify_attachment_denied().await,
            r#"{"case":"write-embed-denied"}"# => verify_send_field_denied("embed").await,
            r#"{"case":"write-reply-denied"}"# => verify_send_field_denied("reply").await,
            r#"{"case":"write-tts-denied"}"# => verify_send_field_denied("tts").await,
            r#"{"case":"write-poll-denied"}"# => verify_send_field_denied("poll").await,
            r#"{"case":"write-mention-denied"}"# => verify_send_field_denied("mention").await,
            r#"{"case":"write-edit-other-denied"}"# => verify_edit_other(false).await,
            r#"{"case":"write-edit-other-suppress"}"# => verify_edit_other(true).await,
            r#"{"case":"write-edit-fields-denied"}"# => verify_edit_fields_denied().await,
            r#"{"case":"write-upstream"}"# => verify_upstream_error().await,
            r#"{"case":"event-deliver"}"# => verify_event_delivery().await,
            r#"{"case":"event-revoke"}"# => verify_event_revocation().await,
            r#"{"case":"event-denied"}"# => verify_event_scope_denied().await,
            _ => Err(CallError::InvalidResult),
        }
    }
}

async fn read_all(body_available: bool) -> Result<(), CallError> {
    let guild = DiscordGuild::get()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if guild.id != 7 || guild.name != "guild-7" {
        return Err(CallError::InvalidResult);
    }
    if BotIdentity::get()
        .await
        .map_err(|_| CallError::InvalidResult)?
        .get()
        != 999
    {
        return Err(CallError::InvalidResult);
    }

    let channels = DiscordGuildChannels::in_guild()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if channels.len() != 1 || channels[0].id != 10 || channels[0].guild != 7 {
        return Err(CallError::InvalidResult);
    }

    let channel = DiscordChannel::get(10.into())
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if channel.id != 10 || channel.guild != 7 || channel.name != "general" {
        return Err(CallError::InvalidResult);
    }

    let message = discord_message::get(MessageRef {
        channel: 10,
        message: 21,
    })
    .await
    .map_err(|_| CallError::InvalidResult)?;
    if message.id != 21 || message.channel != 10 || message.body.is_some() != body_available {
        return Err(CallError::InvalidResult);
    }

    let first_page = discord_message::list(
        10,
        PageRequest {
            after: None,
            limit: 2,
        },
    )
    .await
    .map_err(|_| CallError::InvalidResult)?;
    if first_page.items.len() != 2
        || first_page.items[0].id != 21
        || first_page.items[1].id != 20
        || first_page.next.is_none()
        || first_page
            .items
            .iter()
            .any(|message| message.body.is_some() != body_available)
    {
        return Err(CallError::InvalidResult);
    }

    let second_page = discord_message::list(
        10,
        PageRequest {
            after: first_page.next,
            limit: 2,
        },
    )
    .await
    .map_err(|_| CallError::InvalidResult)?;
    if second_page.items.len() != 1
        || second_page.items[0].id != 19
        || second_page.next.is_some()
        || second_page.items[0].body.is_some() != body_available
    {
        return Err(CallError::InvalidResult);
    }

    if body_available {
        verify_attachment_read().await?;
        verify_attachment_not_found().await?;
        verify_reaction_thread().await?;
        verify_user_profile().await?;
        verify_moderation().await?;
    } else {
        verify_attachment_hidden().await?;
    }

    discord_message::delete(MessageRef {
        channel: 10,
        message: 21,
    })
    .await
    .map_err(|_| CallError::InvalidResult)?;
    if !permission_denied(
        discord_message::delete(MessageRef {
            channel: 10,
            message: 20,
        })
        .await,
    ) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_moderation() -> Result<(), CallError> {
    let member = discord_member::get(100)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if member.user.id != 100
        || member.user.name != "member-100"
        || member.nick.as_deref() != Some("probe-member")
        || member.roles != [30]
    {
        return Err(CallError::InvalidResult);
    }

    discord_member::kick(100, Some("probe kick".to_owned()))
        .await
        .map_err(|_| CallError::InvalidResult)?;
    discord_ban::create(100, Some("probe ban".to_owned()), 604_800)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    // Discord permits banning a user who is not currently a guild member.
    discord_ban::create(101, None, 0)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    discord_ban::delete(101, Some("probe unban".to_owned()))
        .await
        .map_err(|_| CallError::InvalidResult)?;

    if !permission_denied(discord_member::kick(200, None).await)
        || !permission_denied(discord_ban::create(201, None, 0).await)
        || !permission_denied(discord_ban::create(888, None, 0).await)
        || !matches!(
            discord_ban::create(101, None, 604_801).await,
            Err(DiscordError::Call(ApiCallError::InvalidArgument))
        )
    {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_moderation_denied() -> Result<(), CallError> {
    if !permission_denied(discord_member::kick(100, None).await)
        || !permission_denied(discord_ban::create(100, None, 0).await)
        || !permission_denied(discord_ban::delete(100, None).await)
    {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_reaction_thread() -> Result<(), CallError> {
    let reactions = DiscordReactions::new(10.into(), 21.into());
    let emoji = Emoji::Unicode("✅".to_owned());
    reactions
        .add(emoji.clone())
        .await
        .map_err(|_| CallError::InvalidResult)?;
    reactions
        .remove_own(emoji)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let threads = DiscordThreads::new(10.into());
    let thread = threads
        .from_message(21.into(), "probe thread", ThreadKind::PublicThread)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if thread.id != 21
        || thread.guild != 7
        || thread.parent != Some(10)
        || !matches!(thread.kind, ChannelKind::PublicThread)
    {
        return Err(CallError::InvalidResult);
    }
    let public = threads
        .create("standalone public", ThreadKind::PublicThread)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let private = threads
        .create("standalone private", ThreadKind::PrivateThread)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if public.id != 22
        || public.parent != Some(10)
        || !matches!(public.kind, ChannelKind::PublicThread)
        || private.id != 23
        || private.parent != Some(10)
        || !matches!(private.kind, ChannelKind::PrivateThread)
    {
        return Err(CallError::InvalidResult);
    }
    if !matches!(
        threads
            .from_message(21.into(), "private from message", ThreadKind::PrivateThread)
            .await,
        Err(DiscordError::Call(ApiCallError::InvalidArgument))
    ) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_user_profile() -> Result<(), CallError> {
    let members = DiscordGuildMembers::search("probe", 10)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if members.len() != 1
        || members[0].guild != 7
        || members[0].user.id != 100
        || members[0].user.global_name.as_deref() != Some("Profile 100")
        || members[0].nick.as_deref() != Some("probe-member")
        || members[0].joined_at_ms != Some(1_600_000_000_000)
        || members[0].avatar_hash.as_deref() != Some("guild-avatar-hash")
    {
        return Err(CallError::InvalidResult);
    }

    let profile_api = DiscordProfiles::new(100.into());
    let profile = profile_api
        .get()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if profile.user.id != 100
        || profile.user.name != "member-100"
        || profile.user.global_name.as_deref() != Some("Profile 100")
        || profile.discriminator != 0
        || profile.system != Some(false)
        || profile.avatar_hash.as_deref() != Some("avatar-hash")
        || profile.banner_hash.as_deref() != Some("banner-hash")
        || profile.avatar_decoration_hash.as_deref() != Some("decoration-hash")
        || profile.accent_color != Some(0x123456)
    {
        return Err(CallError::InvalidResult);
    }
    let image = profile_api
        .read_image_bytes(ProfileImageKind::Avatar, 1_024)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if image.mime != "image/png" || image.bytes.as_slice() != [0x89, b'P', b'N', b'G'] {
        return Err(CallError::InvalidResult);
    }
    let decoration = profile_api
        .read_image_bytes(ProfileImageKind::AvatarDecoration, 1_024)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if decoration.mime != "image/png" || decoration.bytes.as_slice() != [0x89, b'P', b'N', b'G'] {
        return Err(CallError::InvalidResult);
    }
    let member_api = DiscordGuildMemberProfile::new(100.into());
    let guild_avatar = member_api
        .read_image_bytes(MemberProfileImageKind::Avatar, 1_024)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if guild_avatar.mime != "image/png" || guild_avatar.bytes.as_slice() != [0x89, b'P', b'N', b'G']
    {
        return Err(CallError::InvalidResult);
    }
    if !matches!(
        profile_api.read_image(ProfileImageKind::Banner).await,
        Err(DiscordError::Call(ApiCallError::InvalidResult))
    ) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_attachment_read() -> Result<(), CallError> {
    let data = DiscordAttachments::new(10.into(), 21.into())
        .read_bytes(501.into(), 1_024)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if data.mime != "text/plain" || data.bytes.as_slice() != b"abc" {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_attachment_not_found() -> Result<(), CallError> {
    match DiscordAttachments::new(10.into(), 21.into())
        .read(999.into())
        .await
    {
        Err(DiscordError::Call(ApiCallError::NotFound)) => Ok(()),
        _ => Err(CallError::InvalidResult),
    }
}

async fn verify_attachment_hidden() -> Result<(), CallError> {
    match DiscordAttachments::new(10.into(), 21.into())
        .read(501.into())
        .await
    {
        Err(DiscordError::ContentUnavailable) => Ok(()),
        _ => Err(CallError::InvalidResult),
    }
}

async fn verify_scope_denied() -> Result<(), CallError> {
    DiscordGuild::get()
        .await
        .map_err(|_| CallError::InvalidResult)?;

    if !permission_denied(discord_guild_channels::list().await)
        || !permission_denied(discord_channel::get(10).await)
        || !permission_denied(
            discord_message::get(MessageRef {
                channel: 10,
                message: 21,
            })
            .await,
        )
        || !permission_denied(
            discord_message::list(
                10,
                PageRequest {
                    after: None,
                    limit: 2,
                },
            )
            .await,
        )
        || !permission_denied(
            discord_message::delete(MessageRef {
                channel: 10,
                message: 21,
            })
            .await,
        )
        || !permission_denied(discord_message::send(10, empty_send()).await)
        || !permission_denied(
            discord_message::edit(
                MessageRef {
                    channel: 10,
                    message: 21,
                },
                empty_edit(),
            )
            .await,
        )
        || !permission_denied(
            discord_attachment::read(AttachmentRef {
                message: MessageRef {
                    channel: 10,
                    message: 21,
                },
                attachment: 501,
            })
            .await,
        )
        || !permission_denied(
            discord_reaction::add(
                MessageRef {
                    channel: 10,
                    message: 21,
                },
                Emoji::Unicode("✅".to_owned()),
            )
            .await,
        )
        || !permission_denied(
            discord_reaction::remove_own(
                MessageRef {
                    channel: 10,
                    message: 21,
                },
                Emoji::Unicode("✅".to_owned()),
            )
            .await,
        )
        || !permission_denied(
            discord_thread::create(
                10,
                Some(21),
                "probe thread".to_owned(),
                ThreadKind::PublicThread,
            )
            .await,
        )
        || !permission_denied(discord_user_profile::get(100).await)
        || !permission_denied(discord_user_profile::image_read(100, ProfileImageKind::Avatar).await)
        || !permission_denied(discord_member::get(100).await)
        || !permission_denied(
            discord_member::profile_image_read(100, MemberProfileImageKind::Avatar).await,
        )
        || !permission_denied(discord_member::kick(100, None).await)
        || !permission_denied(discord_ban::create(100, None, 0).await)
        || !permission_denied(discord_ban::delete(100, None).await)
    {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_history_denied() -> Result<(), CallError> {
    DiscordGuild::get()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    discord_guild_channels::list()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    discord_channel::get(10)
        .await
        .map_err(|_| CallError::InvalidResult)?;

    let message = discord_message::get(MessageRef {
        channel: 10,
        message: 21,
    })
    .await;
    let page = discord_message::list(
        10,
        PageRequest {
            after: None,
            limit: 2,
        },
    )
    .await;
    let deletion = discord_message::delete(MessageRef {
        channel: 10,
        message: 21,
    })
    .await;
    let attachment = discord_attachment::read(AttachmentRef {
        message: MessageRef {
            channel: 10,
            message: 21,
        },
        attachment: 501,
    })
    .await;
    let reaction = discord_reaction::add(
        MessageRef {
            channel: 10,
            message: 21,
        },
        Emoji::Unicode("✅".to_owned()),
    )
    .await;
    let thread = discord_thread::create(
        10,
        Some(21),
        "probe thread".to_owned(),
        ThreadKind::PublicThread,
    )
    .await;
    if !matches!(
        message,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        page,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        deletion,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        attachment,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        reaction,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        thread,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_reaction_thread_denied() -> Result<(), CallError> {
    let target = MessageRef {
        channel: 10,
        message: 21,
    };
    let add_reaction = discord_reaction::add(target.clone(), Emoji::Unicode("🔥".to_owned())).await;
    let external_emoji = discord_reaction::add(target.clone(), Emoji::Custom(900)).await;
    let create_thread = discord_thread::create(
        target.channel,
        Some(target.message),
        "probe thread".to_owned(),
        ThreadKind::PublicThread,
    )
    .await;
    let create_private_thread = discord_thread::create(
        10,
        None,
        "probe private thread".to_owned(),
        ThreadKind::PrivateThread,
    )
    .await;
    if !matches!(
        add_reaction,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        external_emoji,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        create_thread,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) || !matches!(
        create_private_thread,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_managed_delete() -> Result<(), CallError> {
    discord_message::delete(MessageRef {
        channel: 10,
        message: 20,
    })
    .await
    .map_err(|_| CallError::InvalidResult)
}

async fn verify_send_denied(stickers: Vec<u64>) -> Result<(), CallError> {
    let mut request = empty_send();
    request.stickers = stickers;
    if !permission_denied(discord_message::send(10, request).await) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_send_field_denied(field: &str) -> Result<(), CallError> {
    let mut request = empty_send();
    match field {
        "embed" => request.body.embeds.push(probe_embed()),
        "reply" => request.reply = Some(20),
        "tts" => request.tts = true,
        "poll" => {
            request.poll = Some(Poll {
                question: "poll?".to_owned(),
                answers: vec!["yes".to_owned(), "no".to_owned()],
                duration_hours: 24,
                allow_multiple: false,
            })
        }
        "mention" => {
            request.body.mentions = Some(MentionPolicy {
                users: Vec::new(),
                roles: Vec::new(),
                everyone: true,
                replied_user: false,
            })
        }
        _ => return Err(CallError::InvalidResult),
    }
    if !permission_denied(discord_message::send(10, request).await) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_attachment_denied() -> Result<(), CallError> {
    let (writer, bytes) = wit_stream::new::<u8>();
    drop(writer);
    let (done_writer, done) = wit_future::new(|| Ok(()));
    drop(done_writer);
    let mut request = empty_send();
    request.body.attachments.push(File {
        name: "denied.txt".to_owned(),
        data: Binary {
            mime: "text/plain".to_owned(),
            length: Some(0),
            bytes,
            done,
        },
    });
    if !permission_denied(discord_message::send(10, request).await) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_edit_other(suppress: bool) -> Result<(), CallError> {
    let result = discord_message::edit(
        MessageRef {
            channel: 10,
            message: 20,
        },
        EditMessage {
            text: (!suppress).then(|| "not allowed".to_owned()),
            embeds: None,
            keep_attachments: None,
            add_attachments: Vec::new(),
            buttons: None,
            mentions: None,
            suppress_embeds: suppress.then_some(true),
        },
    )
    .await;
    if suppress {
        result.map_err(|_| CallError::InvalidResult)?;
    } else if !permission_denied(result) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_edit_fields_denied() -> Result<(), CallError> {
    let mut embed = empty_edit();
    embed.embeds = Some(vec![probe_embed()]);
    if !permission_denied(
        discord_message::edit(
            MessageRef {
                channel: 10,
                message: 21,
            },
            embed,
        )
        .await,
    ) {
        return Err(CallError::InvalidResult);
    }

    let (writer, bytes) = wit_stream::new::<u8>();
    drop(writer);
    let (done_writer, done) = wit_future::new(|| Ok(()));
    drop(done_writer);
    let mut attachment = empty_edit();
    attachment.add_attachments.push(File {
        name: "denied.txt".to_owned(),
        data: Binary {
            mime: "text/plain".to_owned(),
            length: Some(0),
            bytes,
            done,
        },
    });
    if !permission_denied(
        discord_message::edit(
            MessageRef {
                channel: 10,
                message: 21,
            },
            attachment,
        )
        .await,
    ) {
        return Err(CallError::InvalidResult);
    }

    let mut mention = empty_edit();
    mention.mentions = Some(MentionPolicy {
        users: Vec::new(),
        roles: Vec::new(),
        everyone: true,
        replied_user: false,
    });
    if !permission_denied(
        discord_message::edit(
            MessageRef {
                channel: 10,
                message: 21,
            },
            mention,
        )
        .await,
    ) {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_upstream_error() -> Result<(), CallError> {
    match discord_message::send(10, empty_send()).await {
        Err(DiscordError::Upstream(error))
            if error.status == 503 && error.code.is_none() && error.retry_after_ms.is_none() =>
        {
            Ok(())
        }
        _ => Err(CallError::InvalidResult),
    }
}

fn event_filter() -> EventFilter {
    EventFilter {
        kinds: vec![EventKind::MessageDeleted, EventKind::VoiceStateChanged],
        channels: vec![10],
    }
}

async fn verify_event_delivery() -> Result<(), CallError> {
    let mut subscription = discord_event::subscribe(event_filter())
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let guild = DiscordGuild::get()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if guild.id != 7 {
        return Err(CallError::InvalidResult);
    }
    let mut message_deleted = false;
    let mut voice_state_seeded = false;
    let mut moved_channel_redacted = false;
    while !message_deleted || !voice_state_seeded || !moved_channel_redacted {
        match subscription
            .events
            .next()
            .await
            .ok_or(CallError::InvalidResult)?
        {
            DiscordEvent::MessageDeleted(message)
                if message.channel == 10 && message.message == 42 =>
            {
                message_deleted = true;
            }
            DiscordEvent::VoiceStateChanged(state)
                if state.user == 100
                    && state.current.channel == Some(10)
                    && state.current.muted
                    && !state.current.deafened
                    && state.previous.as_ref().is_some_and(|previous| {
                        previous.channel == Some(10) && previous.muted && !previous.deafened
                    }) =>
            {
                voice_state_seeded = true;
            }
            DiscordEvent::VoiceStateChanged(state)
                if state.user == 100
                    && state.current.channel.is_none()
                    && state.previous.as_ref().is_some_and(|previous| {
                        previous.channel == Some(10) && previous.muted && !previous.deafened
                    }) =>
            {
                moved_channel_redacted = true;
            }
            _ => return Err(CallError::InvalidResult),
        }
    }
    drop(subscription);
    Ok(())
}

async fn verify_event_revocation() -> Result<(), CallError> {
    let subscription = discord_event::subscribe(event_filter())
        .await
        .map_err(|_| CallError::InvalidResult)?;
    match subscription.done.await {
        Err(DiscordError::Call(ApiCallError::Cancelled)) => {}
        _ => return Err(CallError::InvalidResult),
    }
    let guild = DiscordGuild::get()
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if guild.id != 7 {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn verify_event_scope_denied() -> Result<(), CallError> {
    if permission_denied(discord_event::subscribe(event_filter()).await) {
        Ok(())
    } else {
        Err(CallError::InvalidResult)
    }
}

async fn verify_send_and_edit() -> Result<(), CallError> {
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (_, done) = wit_future::new(|| Ok(()));
    let request = SendMessage {
        body: Draft {
            text: "sent by probe".to_owned(),
            embeds: vec![probe_embed()],
            attachments: vec![File {
                name: "probe.txt".to_owned(),
                data: Binary {
                    mime: "text/plain".to_owned(),
                    length: Some(3),
                    bytes,
                    done,
                },
            }],
            buttons: vec![vec![Button {
                label: "open".to_owned(),
                target: ButtonTarget::CustomId("probe:open".to_owned()),
                disabled: false,
            }]],
            mentions: Some(MentionPolicy {
                users: vec![100],
                roles: vec![2],
                everyone: false,
                replied_user: false,
            }),
        },
        reply: Some(20),
        tts: true,
        poll: Some(Poll {
            question: "poll?".to_owned(),
            answers: vec!["yes".to_owned(), "no".to_owned()],
            duration_hours: 24,
            allow_multiple: false,
        }),
        stickers: vec![1],
    };
    let sending = discord_message::send(10, request);
    let writing = async move {
        let remaining = writer.write_all(vec![1, 2, 3]).await;
        drop(writer);
        remaining
    };
    let (sent, remaining) = futures_util::future::join(sending, writing).await;
    let sent = sent.map_err(|_| CallError::InvalidResult)?;
    if !remaining.is_empty()
        || sent.id != 21
        || sent.body.as_ref().map(|body| body.text.as_str()) != Some("sent by probe")
    {
        return Err(CallError::InvalidResult);
    }

    let edited = discord_message::edit(
        MessageRef {
            channel: 10,
            message: 21,
        },
        EditMessage {
            text: Some("edited by probe".to_owned()),
            embeds: None,
            keep_attachments: None,
            add_attachments: Vec::new(),
            buttons: None,
            mentions: None,
            suppress_embeds: None,
        },
    )
    .await
    .map_err(|_| CallError::InvalidResult)?;
    if edited.id != 21 {
        return Err(CallError::InvalidResult);
    }

    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (_, done) = wit_future::new(|| Ok(()));
    let adding_attachment = discord_message::edit(
        MessageRef {
            channel: 10,
            message: 21,
        },
        EditMessage {
            text: Some("edited with an attachment".to_owned()),
            embeds: None,
            keep_attachments: None,
            add_attachments: vec![File {
                name: "added.txt".to_owned(),
                data: Binary {
                    mime: "text/plain".to_owned(),
                    length: Some(3),
                    bytes,
                    done,
                },
            }],
            buttons: None,
            mentions: None,
            suppress_embeds: None,
        },
    );
    let writing = async move { writer.write_all(vec![4, 5, 6]).await };
    let (added, remaining) = futures_util::future::join(adding_attachment, writing).await;
    if !remaining.is_empty() || added.map_err(|_| CallError::InvalidResult)?.id != 21 {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

fn empty_send() -> SendMessage {
    SendMessage {
        body: Draft {
            text: "hello".to_owned(),
            embeds: Vec::new(),
            attachments: Vec::new(),
            buttons: Vec::new(),
            mentions: None,
        },
        reply: None,
        tts: false,
        poll: None,
        stickers: Vec::new(),
    }
}

fn probe_embed() -> Embed {
    Embed {
        title: Some("title".to_owned()),
        description: Some("description".to_owned()),
        url: None,
        rgb: Some(0x123456),
        fields: vec![EmbedField {
            name: "field".to_owned(),
            value: "value".to_owned(),
            inline: true,
        }],
    }
}

fn empty_edit() -> EditMessage {
    EditMessage {
        text: Some("edit".to_owned()),
        embeds: None,
        keep_attachments: None,
        add_attachments: Vec::new(),
        buttons: None,
        mentions: None,
        suppress_embeds: None,
    }
}

fn permission_denied<T>(result: Result<T, DiscordError>) -> bool {
    matches!(
        result,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    )
}

export!(Probe);
