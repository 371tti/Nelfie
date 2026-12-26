wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-stage7-live-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/discord-attachment@0.2.0;
            import nelfie:api/discord-event@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            import nelfie:api/discord-voice@0.2.0;
            import nelfie:api/discord-voice-audio@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use futures_util::future;
use nelfie::api::common::{Binary, File};
use nelfie::api::discord_types::{
    AttachmentRef, Button, ButtonTarget, DiscordError, Draft, EditMessage, Event as DiscordEvent,
    EventFilter, EventKind, MessageRef, SendMessage,
};
use nelfie::api::{
    discord_attachment, discord_event, discord_interaction, discord_message, discord_voice,
    discord_voice_audio, plugin_config,
};
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    text_channel: u64,
    voice_channel: u64,
    run_id: String,
    marker: String,
}

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let raw = plugin_config::get().await?;
        let config: Config = serde_json::from_str(&raw).map_err(|_| CallError::InvalidArgument)?;
        let mut failed_step = "starting Discord event subscription";
        let mut failure_detail = String::new();
        match run_probe(&config, &mut failed_step, &mut failure_detail).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = send_text(
                    config.text_channel,
                    format!(
                        "Nelfie Stage7:{}:FAIL:{failed_step}:{error:?}:{failure_detail}",
                        config.run_id,
                    ),
                )
                .await;
                Err(error)
            }
        }
    }
}

async fn run_probe(
    config: &Config,
    failed_step: &mut &'static str,
    failure_detail: &mut String,
) -> Result<(), CallError> {
    *failed_step = "subscribing to Discord events";
    let mut subscription = discord_event::subscribe(EventFilter {
        kinds: vec![
            EventKind::MessageCreated,
            EventKind::ButtonInvoked,
            EventKind::VoiceStateChanged,
        ],
        channels: vec![config.text_channel, config.voice_channel],
    })
    .await
    .map_err(call_error)?;

    *failed_step = "sending READY message";
    send_text(
        config.text_channel,
        format!("Nelfie Stage7:{}:READY — test is listening", config.run_id),
    )
    .await?;

    *failed_step = "waiting for marker message";
    let marker = loop {
        let event = subscription
            .events
            .next()
            .await
            .ok_or(CallError::Cancelled)?;
        let DiscordEvent::MessageCreated(reference) = event else {
            continue;
        };
        if reference.channel != config.text_channel {
            continue;
        }
        let message = discord_message::get(reference)
            .await
            .map_err(|_| CallError::InvalidResult)?;
        if message.author.bot {
            continue;
        }
        let body = message.body.as_ref().ok_or(CallError::InvalidResult)?;
        if body.text.trim() == config.marker {
            break message;
        }
    };

    let attachment_bytes = format!("Nelfie Stage7 attachment {}", config.run_id).into_bytes();
    let button_id = format!("nelfie-stage7:{}:continue", config.run_id);
    *failed_step = "sending attachment and button message";
    let sent_message = send_probe(config, &attachment_bytes, &button_id, failed_step).await?;
    *failed_step = "checking returned attachment message body";
    let body = sent_message.body.as_ref().ok_or(CallError::InvalidResult)?;
    if body.text != format!("Nelfie Stage7:{}:attachment-button", config.run_id) {
        *failed_step = "checking returned attachment message text";
        return Err(CallError::InvalidResult);
    }
    *failed_step = "loading sent message attachment metadata";
    let message_ref = MessageRef {
        channel: config.text_channel,
        message: sent_message.id,
    };
    let fetched_message = discord_message::get(message_ref)
        .await
        .map_err(call_error)?;
    if fetched_message.id != sent_message.id || fetched_message.channel != config.text_channel {
        return Err(CallError::InvalidResult);
    }
    *failed_step = "checking fetched attachment metadata";
    let attachment_id = fetched_message
        .body
        .as_ref()
        .and_then(|body| body.attachments.first())
        .map(|attachment| attachment.id)
        .ok_or(CallError::InvalidResult)?;

    *failed_step = "requesting initial attachment CDN read";
    let binary = discord_attachment::read(AttachmentRef {
        message: message_ref,
        attachment: attachment_id,
    })
    .await
    .map_err(|_| CallError::InvalidResult)?;
    verify_attachment(binary, &attachment_bytes, failed_step, failure_detail).await?;

    let edited_attachment_bytes =
        format!("Nelfie Stage7 added attachment {}", config.run_id).into_bytes();
    *failed_step = "editing the attachment message while preserving its existing attachment";
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (_, done) = wit_future::new(|| Ok(()));
    let editing = discord_message::edit(
        message_ref,
        EditMessage {
            text: Some(format!("Nelfie Stage7:{}:click-button", config.run_id)),
            embeds: None,
            keep_attachments: None,
            add_attachments: vec![File {
                name: "stage7-edit.txt".to_owned(),
                data: Binary {
                    mime: "text/plain".to_owned(),
                    length: Some(edited_attachment_bytes.len() as u64),
                    bytes,
                    done,
                },
            }],
            buttons: None,
            mentions: None,
            suppress_embeds: None,
        },
    );
    let write_bytes = edited_attachment_bytes.clone();
    let writing = async move {
        let remaining = writer.write_all(write_bytes).await;
        drop(writer);
        remaining
    };
    let (edited, remaining) = future::join(editing, writing).await;
    if !remaining.is_empty() {
        return Err(CallError::InvalidResult);
    }
    let edited = edited.map_err(|_| CallError::InvalidResult)?;
    let edited_body = edited.body.as_ref().ok_or(CallError::InvalidResult)?;
    if edited.id != sent_message.id
        || edited_body.text != format!("Nelfie Stage7:{}:click-button", config.run_id)
    {
        return Err(CallError::InvalidResult);
    }
    *failed_step = "checking that the original and added attachments were both retained";
    let retained_attachment = edited_body
        .attachments
        .iter()
        .find(|attachment| attachment.name == "stage7.txt")
        .ok_or(CallError::InvalidResult)?;
    if retained_attachment.id != attachment_id {
        return Err(CallError::InvalidResult);
    }
    let added_attachment_id = edited_body
        .attachments
        .iter()
        .find(|attachment| attachment.name == "stage7-edit.txt")
        .map(|attachment| attachment.id)
        .ok_or(CallError::InvalidResult)?;
    *failed_step = "requesting added attachment CDN read";
    let binary = discord_attachment::read(AttachmentRef {
        message: message_ref,
        attachment: added_attachment_id,
    })
    .await
    .map_err(|_| CallError::InvalidResult)?;
    verify_attachment(
        binary,
        &edited_attachment_bytes,
        failed_step,
        failure_detail,
    )
    .await?;

    *failed_step = "waiting for button interaction";
    let user =
        loop {
            let event = subscription
                .events
                .next()
                .await
                .ok_or(CallError::Cancelled)?;
            if let DiscordEvent::ButtonInvoked(invocation) = event
                && invocation.message.channel == config.text_channel
                && invocation.message.message == sent_message.id
                && invocation.custom_id == button_id
                && invocation.user == marker.author.id
            {
                let updated_text = format!("Nelfie Stage7:{}:join-voice-and-speak", config.run_id);
                *failed_step = "updating button interaction";
                if let Err(error) = discord_interaction::update(
                    invocation.id.clone(),
                    EditMessage {
                        text: Some(updated_text.clone()),
                        embeds: None,
                        keep_attachments: None,
                        add_attachments: Vec::new(),
                        buttons: Some(Vec::new()),
                        mentions: None,
                        suppress_embeds: None,
                    },
                )
                .await
                {
                    *failure_detail = format!("{error:?}");
                    return Err(call_error(error));
                }
                *failed_step = "fetching updated button message";
                let original = discord_message::get(MessageRef {
                    channel: config.text_channel,
                    message: sent_message.id,
                })
                .await
                .map_err(|error| {
                    *failure_detail = format!("{error:?}");
                    call_error(error)
                })?;
                *failed_step = "verifying updated button message";
                if original
                    .body
                    .as_ref()
                    .is_none_or(|body| body.text != updated_text || !body.buttons.is_empty())
                {
                    *failure_detail = format!("message={original:?}");
                    return Err(CallError::InvalidResult);
                }
                *failed_step = "sending interaction follow-up";
                let followup = discord_interaction::followup_send(
                    invocation.id,
                    draft(format!("Nelfie Stage7:{}:followup", config.run_id)),
                    true,
                )
                .await
                .map_err(|error| {
                    *failure_detail = format!("{error:?}");
                    call_error(error)
                })?;
                *failed_step = "verifying interaction follow-up";
                if followup.body.as_ref().is_none_or(|body| {
                    body.text != format!("Nelfie Stage7:{}:followup", config.run_id)
                }) {
                    *failure_detail = format!("message={followup:?}");
                    return Err(CallError::InvalidResult);
                }
                break marker.author.id;
            }
        };

    *failed_step = "waiting for voice join";
    loop {
        let event = subscription
            .events
            .next()
            .await
            .ok_or(CallError::Cancelled)?;
        if let DiscordEvent::VoiceStateChanged(state) = event
            && state.user == user
            && state.current.channel == Some(config.voice_channel)
        {
            break;
        }
    }

    *failed_step = "checking voice state and joining";
    let state = discord_voice::state_get(user)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    if state.channel != Some(config.voice_channel) {
        return Err(CallError::InvalidResult);
    }
    let connection = discord_voice::join(config.voice_channel)
        .await
        .map_err(|_| CallError::InvalidResult)?;

    *failed_step = "sending and receiving voice audio";
    let (mut writer, samples) = wit_stream::new::<Vec<i16>>();
    let sent = discord_voice_audio::send_i16(connection.id.clone(), samples)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let frame = (0..1_920)
        .map(|index| {
            let phase = (index as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin();
            (phase * 1_000.0) as i16
        })
        .collect::<Vec<_>>();
    if writer.write_one(frame).await.is_some() {
        return Err(CallError::InvalidResult);
    }
    drop(writer);
    sent.await.map_err(|_| CallError::InvalidResult)?;

    let (mut received, done) = discord_voice_audio::receive_i16(connection.id.clone())
        .await
        .map_err(|_| CallError::InvalidResult)?;
    send_text(
        config.text_channel,
        format!(
            "Nelfie Stage7:{}:VOICE-READY — speak in voice now",
            config.run_id
        ),
    )
    .await?;
    loop {
        let frame = received.next().await.ok_or(CallError::Cancelled)?;
        if frame.speaker == user && frame.samples.iter().any(|sample| *sample != 0) {
            break;
        }
    }
    drop(received);
    drop(done);
    discord_voice::leave(connection.id)
        .await
        .map_err(|_| CallError::InvalidResult)?;

    *failed_step = "cleaning up test messages and leaving voice";
    discord_message::delete(MessageRef {
        channel: config.text_channel,
        message: marker.id,
    })
    .await
    .map_err(|_| CallError::InvalidResult)?;
    discord_message::delete(message_ref)
        .await
        .map_err(|_| CallError::InvalidResult)?;

    send_text(
        config.text_channel,
        format!("Nelfie Stage7:{}:PASS", config.run_id),
    )
    .await?;
    Ok(())
}

async fn send_probe(
    config: &Config,
    contents: &[u8],
    button_id: &str,
    failed_step: &mut &'static str,
) -> Result<nelfie::api::discord_types::Message, CallError> {
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (_, done) = wit_future::new(|| Ok(()));
    let request = SendMessage {
        body: Draft {
            text: format!("Nelfie Stage7:{}:attachment-button", config.run_id),
            embeds: Vec::new(),
            attachments: vec![File {
                name: "stage7.txt".to_owned(),
                data: Binary {
                    mime: "text/plain".to_owned(),
                    length: Some(contents.len() as u64),
                    bytes,
                    done,
                },
            }],
            buttons: vec![vec![Button {
                label: "Continue Stage7".to_owned(),
                target: ButtonTarget::CustomId(button_id.to_owned()),
                disabled: false,
            }]],
            mentions: None,
        },
        reply: None,
        tts: false,
        poll: None,
        stickers: Vec::new(),
    };
    let sending = discord_message::send(config.text_channel, request);
    let writing = async move {
        let remaining = writer.write_all(contents.to_vec()).await;
        drop(writer);
        remaining
    };
    *failed_step = "streaming attachment bytes to the send API";
    let (message, remaining) = future::join(sending, writing).await;
    if !remaining.is_empty() {
        *failed_step = "finishing attachment stream left bytes unread";
        return Err(CallError::InvalidResult);
    }
    *failed_step = "receiving the Discord attachment send result";
    message.map_err(call_error)
}

async fn verify_attachment(
    binary: Binary,
    expected: &[u8],
    failed_step: &mut &'static str,
    failure_detail: &mut String,
) -> Result<(), CallError> {
    *failed_step = "checking attachment length metadata";
    if binary.length != Some(expected.len() as u64) {
        *failure_detail = format!("reported={:?}, expected={}", binary.length, expected.len());
        return Err(CallError::InvalidResult);
    }
    *failed_step = "checking attachment MIME metadata";
    let media_type = binary.mime.split(';').next().unwrap_or(&binary.mime).trim();
    if !media_type.eq_ignore_ascii_case("text/plain") {
        *failure_detail = format!("reported={:?}, expected media type text/plain", binary.mime);
        return Err(CallError::InvalidResult);
    }
    *failed_step = "collecting attachment byte stream";
    let contents = binary.bytes.collect().await;
    *failed_step = "awaiting attachment stream completion";
    binary.done.await.map_err(|_| CallError::InvalidResult)?;
    *failed_step = "comparing attachment contents";
    if contents != expected {
        return Err(CallError::InvalidResult);
    }
    Ok(())
}

async fn send_text(channel: u64, text: String) -> Result<(), CallError> {
    discord_message::send(
        channel,
        SendMessage {
            body: draft(text),
            reply: None,
            tts: false,
            poll: None,
            stickers: Vec::new(),
        },
    )
    .await
    .map(|_| ())
    .map_err(call_error)
}

fn call_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::Upstream(error) => match error.status {
            401 | 403 => CallError::PermissionDenied,
            404 => CallError::NotFound,
            _ => CallError::Unavailable,
        },
        DiscordError::ContentUnavailable => CallError::Unavailable,
        DiscordError::InteractionExpired => CallError::Timeout,
        DiscordError::AlreadyResponded => CallError::Conflict,
    }
}

fn draft(text: String) -> Draft {
    Draft {
        text,
        embeds: Vec::new(),
        attachments: Vec::new(),
        buttons: Vec::new(),
        mentions: None,
    }
}

export!(Probe);
