wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-stage9-live-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/discord-event@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/lm-chat-session@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::discord_event;
use nelfie::api::discord_message;
use nelfie::api::discord_types::{
    DiscordError, Draft, Event, EventFilter, EventKind, MessageRef, SendMessage,
};
use nelfie::api::lm_chat_session;
use nelfie::api::lm_chat_types::{ChatError, Content, SessionOptions, Tools, TurnInput};
use nelfie::api::plugin_config;
use serde::Deserialize;

#[derive(Deserialize)]
struct Config {
    text_channel: u64,
    marker: String,
    ready: String,
    pass: String,
    fail_prefix: String,
}

struct Probe;

fn map_chat_error(error: ChatError) -> CallError {
    match error {
        ChatError::Call(error) => error,
        _ => CallError::InvalidResult,
    }
}

fn map_discord_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        _ => CallError::Unavailable,
    }
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let raw = plugin_config::get().await?;
        let config: Config = serde_json::from_str(&raw).map_err(|_| CallError::InvalidArgument)?;
        match run_probe(&config).await {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = send_text(&config, format!("{}{error:?}", config.fail_prefix), None).await;
                Err(error)
            }
        }
    }
}

async fn run_probe(config: &Config) -> Result<(), CallError> {
    let mut subscription = discord_event::subscribe(EventFilter {
        kinds: vec![EventKind::MessageCreated],
        channels: vec![config.text_channel],
    })
    .await
    .map_err(map_discord_error)?;
    send_text(config, config.ready.clone(), None).await?;

    let prompt_message = loop {
        let reference = match subscription.events.next().await {
            Some(Event::MessageCreated(reference)) => reference,
            Some(_) => continue,
            None => return Err(CallError::Cancelled),
        };
        if reference.channel != config.text_channel {
            continue;
        }
        let message = discord_message::get(MessageRef {
            channel: reference.channel,
            message: reference.message,
        })
        .await
        .map_err(map_discord_error)?;
        if message
            .body
            .as_ref()
            .is_some_and(|body| body.text.trim() == config.marker)
        {
            break message;
        }
    };

    let session = lm_chat_session::create(SessionOptions {
        instruction: Some("Reply briefly in Japanese.".to_owned()),
        model: None,
        tools: Tools::Disabled,
    })
    .await
    .map_err(map_chat_error)?;
    let result = run_turn(&session.id, &config.marker).await;
    let close = lm_chat_session::close(session.id)
        .await
        .map_err(map_chat_error);
    let response = result?;
    close?;
    if response.trim().is_empty() {
        return Err(CallError::InvalidResult);
    }

    discord_message::send(
        prompt_message.channel,
        SendMessage {
            body: Draft {
                text: response,
                embeds: Vec::new(),
                attachments: Vec::new(),
                buttons: Vec::new(),
                mentions: None,
            },
            reply: Some(prompt_message.id),
            tts: false,
            poll: None,
            stickers: Vec::new(),
        },
    )
    .await
    .map_err(map_discord_error)?;
    send_text(config, config.pass.clone(), None).await?;
    drop(subscription);
    Ok(())
}

async fn run_turn(session: &str, prompt: &str) -> Result<String, CallError> {
    let turn = lm_chat_session::run_turn(
        session.to_owned(),
        TurnInput {
            parts: vec![Content::Text(prompt.to_owned())],
            context: None,
        },
    )
    .await
    .map_err(map_chat_error)?;
    let _ = turn.events.collect().await;
    let result = turn.done.await.map_err(map_chat_error)?;
    Ok(result
        .output
        .into_iter()
        .filter_map(|content| match content {
            Content::Text(text) => Some(text),
            _ => None,
        })
        .collect())
}

async fn send_text(config: &Config, text: String, reply: Option<u64>) -> Result<(), CallError> {
    discord_message::send(
        config.text_channel,
        SendMessage {
            body: Draft {
                text,
                embeds: Vec::new(),
                attachments: Vec::new(),
                buttons: Vec::new(),
                mentions: None,
            },
            reply,
            tts: false,
            poll: None,
            stickers: Vec::new(),
        },
    )
    .await
    .map_err(map_discord_error)?;
    Ok(())
}

export!(Probe);
