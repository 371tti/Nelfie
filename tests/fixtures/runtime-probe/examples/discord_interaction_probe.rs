wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-interaction-probe;
        world probe {
            import nelfie:api/discord-event@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            import nelfie:api/discord-interaction-attachment@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::{Binary, CallError as ApiCallError};
use nelfie::api::discord_event;
use nelfie::api::discord_interaction;
use nelfie::api::discord_interaction_attachment;
use nelfie::api::discord_types;
use nelfie::api::discord_types::{
    DiscordError, Draft, EditMessage, Event as DiscordEvent, EventFilter, EventKind, Modal,
    TextField,
};
nelfie_plugin_sdk::discord_ui_api!(discord_ui, discord_types, discord_interaction);
nelfie_plugin_sdk::binary_api!(read_binary, Binary, ApiCallError);
nelfie_plugin_sdk::interaction_attachment_api!(
    InteractionAttachments,
    discord_interaction_attachment,
    Binary,
    DiscordError,
    read_binary
);

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        verify_interaction_lifecycle().await
    }
}

async fn verify_interaction_lifecycle() -> Result<(), CallError> {
    let mut subscription = discord_event::subscribe(EventFilter {
        kinds: vec![EventKind::ButtonInvoked, EventKind::ModalSubmitted],
        channels: vec![10],
    })
    .await
    .map_err(|_| CallError::InvalidResult)?;

    let mut seen = 0;
    while seen < 6 {
        match subscription
            .events
            .next()
            .await
            .ok_or(CallError::InvalidResult)?
        {
            DiscordEvent::ButtonInvoked(event) => {
                match event.id.as_str() {
                    "9001" => {
                        discord_interaction::respond(event.id.clone(), draft("responded"), true)
                            .await
                            .map_err(|_| CallError::InvalidResult)?;
                        if !matches!(
                            discord_interaction::respond(
                                event.id.clone(),
                                draft("duplicate"),
                                false,
                            )
                            .await,
                            Err(DiscordError::AlreadyResponded)
                        ) {
                            return Err(CallError::InvalidResult);
                        }
                        let edited = discord_interaction::original_edit(
                            event.id.clone(),
                            edit("edited", None),
                        )
                        .await
                        .map_err(|_| CallError::InvalidResult)?;
                        if edited.id != 21 || edited.channel != 10 {
                            return Err(CallError::InvalidResult);
                        }
                        let followup =
                            discord_interaction::followup_send(event.id, draft("followup"), true)
                                .await
                                .map_err(|_| CallError::InvalidResult)?;
                        if followup.id != 21 || followup.channel != 10 {
                            return Err(CallError::InvalidResult);
                        }
                    }
                    "9002" => {
                        discord_interaction::defer(event.id.clone(), false)
                            .await
                            .map_err(|_| CallError::InvalidResult)?;
                        discord_interaction::original_edit(
                            event.id.clone(),
                            edit("deferred edit", None),
                        )
                        .await
                        .map_err(|_| CallError::InvalidResult)?;
                        discord_interaction::followup_send(
                            event.id,
                            draft("deferred followup"),
                            false,
                        )
                        .await
                        .map_err(|_| CallError::InvalidResult)?;
                    }
                    "9003" => {
                        discord_interaction::modal_open(event.id, modal())
                            .await
                            .map_err(|_| CallError::InvalidResult)?;
                    }
                    "9004" => {
                        if !matches!(
                            discord_interaction::respond(event.id, draft("expired"), false).await,
                            Err(DiscordError::InteractionExpired)
                        ) {
                            return Err(CallError::InvalidResult);
                        }
                    }
                    _ => return Err(CallError::InvalidResult),
                }
                seen += 1;
            }
            DiscordEvent::ModalSubmitted(event) if event.id == "9005" => {
                if !matches!(
                    discord_interaction::modal_open(event.id.clone(), modal()).await,
                    Err(DiscordError::Call(ApiCallError::InvalidArgument))
                ) {
                    return Err(CallError::InvalidResult);
                }
                discord_interaction::update(
                    event.id.clone(),
                    edit("updated component", Some(Vec::new())),
                )
                .await
                .map_err(|_| CallError::InvalidResult)?;

                let binary = InteractionAttachments::new(event.id.clone())
                    .read_bytes(777.into(), 1_024)
                    .await
                    .map_err(|_| CallError::InvalidResult)?;
                if binary.mime != "text/plain" || binary.bytes.as_slice() != b"attached" {
                    return Err(CallError::InvalidResult);
                }
                if !matches!(
                    InteractionAttachments::new(event.id).read(778.into()).await,
                    Err(DiscordError::Call(ApiCallError::NotFound))
                ) {
                    return Err(CallError::InvalidResult);
                }
                seen += 1;
            }
            DiscordEvent::ModalSubmitted(event) if event.id == "9006" => {
                if event.guild != 7 || event.channel != 10 || event.user != 100 {
                    return Err(CallError::InvalidResult);
                }
                seen += 1;
            }
            _ => return Err(CallError::InvalidResult),
        }
    }
    drop(subscription);
    Ok(())
}

fn draft(text: &str) -> Draft {
    discord_ui::Card::new("Interaction Probe")
        .description(text)
        .button("Continue", "probe:continue")
        .build()
}

fn edit(text: &str, keep_attachments: Option<Vec<u64>>) -> EditMessage {
    EditMessage {
        text: Some(text.to_owned()),
        embeds: None,
        keep_attachments,
        add_attachments: Vec::new(),
        buttons: None,
        mentions: None,
        suppress_embeds: None,
    }
}

fn modal() -> Modal {
    Modal {
        id: "probe-modal".to_owned(),
        title: "Probe".to_owned(),
        fields: vec![TextField {
            id: "answer".to_owned(),
            label: "Answer".to_owned(),
            required: true,
            paragraph: false,
            max_length: Some(100),
        }],
    }
}

export!(Probe);
