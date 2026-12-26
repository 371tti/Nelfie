wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-bot-health;
        world guest {
            import nelfie:api/guild-plugins@0.2.0;
            import nelfie:api/discord-guild@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            export nelfie:api/command-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::command_service::{CallError, Guest};
use nelfie::api::{
    discord_guild, discord_interaction, discord_types,
    discord_types::{DiscordError, EditMessage, Invocation},
    guild_plugins, platform_types,
};

nelfie_plugin_sdk::guild_plugins_api!(GuildPlugins, guild_plugins, platform_types, CallError);
nelfie_plugin_sdk::guild_api!(DiscordGuild, discord_guild, discord_types, DiscordError);

struct Plugin;

async fn status() -> Result<String, CallError> {
    let guild = DiscordGuild::get().await.map_err(discord_error)?;
    let (installed, enabled) = GuildPlugins::fold(4096, (0, 0), |(installed, enabled), plugin| {
        (installed + 1, enabled + plugin.enabled as usize)
    })
    .await
    .map_err(page_error)?;
    Ok(format!(
        "Discord REST: OK ({})\nPlugins: {enabled} enabled / {installed} installed",
        guild.name
    ))
}

fn page_error(error: nelfie_plugin_sdk::PageError<CallError>) -> CallError {
    match error {
        nelfie_plugin_sdk::PageError::Fetch(error) => error,
        nelfie_plugin_sdk::PageError::CursorCycle => CallError::InvalidResult,
        nelfie_plugin_sdk::PageError::LimitExceeded => CallError::LimitExceeded,
    }
}

fn discord_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
        DiscordError::InteractionExpired | DiscordError::AlreadyResponded => {
            CallError::InvalidResult
        }
    }
}

impl Guest for Plugin {
    async fn execute(event: Invocation) -> Result<(), CallError> {
        if event.root != "bot-health" || !event.path.is_empty() || !event.arguments.is_empty() {
            return Err(CallError::InvalidArgument);
        }
        discord_interaction::defer(event.id.clone(), true)
            .await
            .map_err(discord_error)?;
        let text = status()
            .await
            .unwrap_or_else(|_| "Health status unavailable; check the granted scopes.".to_owned());
        let original = discord_interaction::original_edit(
            event.id,
            EditMessage {
                text: Some(text),
                embeds: None,
                keep_attachments: None,
                add_attachments: Vec::new(),
                buttons: None,
                mentions: None,
                suppress_embeds: None,
            },
        )
        .await
        .map_err(discord_error)?;
        if original.channel != event.channel {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Plugin);
