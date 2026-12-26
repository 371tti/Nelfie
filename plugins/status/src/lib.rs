wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-status;
        world guest {
            import nelfie:api/discord-current-user@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            import nelfie:api/runtime-info@0.2.0;
            export nelfie:api/command-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::command_service::{CallError, Guest};
use nelfie::api::{
    discord_current_user, discord_interaction, discord_types as types,
    discord_types::{DiscordError, Invocation},
    platform_types, runtime_info,
};

nelfie_plugin_sdk::runtime_info_api!(Runtime, runtime_info, platform_types, CallError);
nelfie_plugin_sdk::current_user_api!(BotIdentity, discord_current_user, DiscordError);
nelfie_plugin_sdk::discord_ui_api!(ui, types, discord_interaction);

struct Plugin;

impl Guest for Plugin {
    async fn execute(event: Invocation) -> Result<(), CallError> {
        if event.root != "status" || !event.path.is_empty() || !event.arguments.is_empty() {
            return Err(CallError::InvalidArgument);
        }

        let info = Runtime::get().await?;
        let bot_id = BotIdentity::get().await.map_err(discord_error)?;
        ui::Interaction::new(event.id)
            .respond(
                ui::Card::new("Nelfie Status")
                    .field("Version", format!("v{}", info.version), true)
                    .field("Runtime", format!("{} / {}", info.os, info.arch), true)
                    .field("Bot User ID", bot_id.to_string(), true),
                false,
            )
            .await
            .map_err(discord_error)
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
