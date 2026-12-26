wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-command-probe;
        world probe {
            import nelfie:api/discord-interaction@0.2.0;
            export nelfie:api/command-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::command_service::{CallError, Guest};
use nelfie::api::discord_interaction;
use nelfie::api::discord_types::{self, DiscordError, EditMessage, Invocation};

nelfie_plugin_sdk::command_api!(discord_types);

struct Probe;

impl Guest for Probe {
    async fn execute(event: Invocation) -> Result<(), CallError> {
        let command = nelfie_plugin_sdk::Command::new(&event);
        let args = command.args();
        if command.root() != "test-command"
            || !command.is_path(&["inspect"])
            || args.check_only(&["text"]).is_err()
            || args.required_text("text") != Ok("hello")
        {
            return Err(CallError::InvalidResult);
        }
        discord_interaction::defer(event.id.clone(), true)
            .await
            .map_err(to_call_error)?;
        let original = discord_interaction::original_edit(
            event.id.clone(),
            EditMessage {
                text: Some("command handled".to_owned()),
                embeds: None,
                keep_attachments: None,
                add_attachments: Vec::new(),
                buttons: None,
                mentions: None,
                suppress_embeds: None,
            },
        )
        .await
        .map_err(to_call_error)?;
        if original.id != 21 || original.channel != event.channel {
            return Err(CallError::InvalidResult);
        }
        let followup = discord_interaction::followup_send(
            event.id,
            nelfie::api::discord_types::Draft {
                text: "command followup".to_owned(),
                embeds: Vec::new(),
                attachments: Vec::new(),
                buttons: Vec::new(),
                mentions: None,
            },
            false,
        )
        .await
        .map_err(to_call_error)?;
        if followup.id != 21 || followup.channel != event.channel {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

fn to_call_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        _ => CallError::Unavailable,
    }
}

export!(Probe);
