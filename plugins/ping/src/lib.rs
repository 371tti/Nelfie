wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-ping;
        world guest {
            import nelfie:api/discord-interaction@0.2.0;
            export nelfie:api/command-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::command_service::{CallError, Guest};
use nelfie::api::{
    discord_interaction,
    discord_types::{Button, DiscordError, Draft, EditMessage, Embed, Invocation, MentionPolicy},
};
nelfie_plugin_sdk::draft_api!(
    MessageDraft,
    Draft,
    Embed,
    nelfie::api::common::File,
    Button,
    MentionPolicy
);
nelfie_plugin_sdk::clock_api!(
    PluginClock,
    wasip3::clocks::system_clock::now,
    wasip3::clocks::monotonic_clock::now,
    wasip3::clocks::monotonic_clock::wait_for
);

struct Plugin;

impl Guest for Plugin {
    async fn execute(event: Invocation) -> Result<(), CallError> {
        if event.root != "ping" || !event.path.is_empty() || !event.arguments.is_empty() {
            return Err(CallError::InvalidArgument);
        }

        let started = PluginClock::monotonic_ns();
        discord_interaction::respond(
            event.id.clone(),
            MessageDraft::new("応答時間を計測中...").build(),
            false,
        )
        .await
        .map_err(discord_error)?;
        let elapsed_ms = PluginClock::elapsed_ms(started);
        let message = discord_interaction::original_edit(
            event.id,
            EditMessage {
                text: Some(format!("Pong! {elapsed_ms}ms")),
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
        if message.channel != event.channel {
            return Err(CallError::InvalidResult);
        }
        Ok(())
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

export!(Plugin);
