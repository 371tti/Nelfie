wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-interaction-owner-probe;
        world probe {
            import nelfie:api/discord-interaction@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::discord_interaction;
use nelfie::api::discord_types::{DiscordError, Draft};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let response = Draft {
            text: "must remain private to the owning plugin".to_owned(),
            embeds: Vec::new(),
            attachments: Vec::new(),
            buttons: Vec::new(),
            mentions: None,
        };
        if matches!(
            discord_interaction::respond("9001".to_owned(), response, false).await,
            Err(DiscordError::InteractionExpired)
        ) {
            Ok(())
        } else {
            Err(CallError::InvalidResult)
        }
    }
}

export!(Probe);
