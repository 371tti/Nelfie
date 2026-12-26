wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-event-lm-chat-probe;
        world probe {
            import nelfie:api/discord-event@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/lm-chat-session@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::File;
use nelfie::api::discord_types::{
    Button, DiscordError, Draft, Embed, Event, EventFilter, EventKind, MentionPolicy,
};
use nelfie::api::lm_chat_session;
use nelfie::api::lm_chat_types::{ChatError, Content, SessionOptions, Tools, TurnInput};
use nelfie::api::{discord_event, discord_message, discord_types};

nelfie_plugin_sdk::draft_api!(MessageDraft, Draft, Embed, File, Button, MentionPolicy);
nelfie_plugin_sdk::message_api!(
    DiscordMessages,
    SendMessageBuilder,
    discord_message,
    discord_types,
    DiscordError
);

struct Probe;

fn map_chat_error(error: ChatError) -> CallError {
    match error {
        ChatError::Call(error) => error,
        _ => CallError::InvalidResult,
    }
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let mut subscription = discord_event::subscribe(EventFilter {
            kinds: vec![EventKind::MessageCreated],
            channels: vec![10],
        })
        .await
        .map_err(|_| CallError::InvalidResult)?;
        let reference = match subscription.events.next().await {
            Some(Event::MessageCreated(reference)) => reference,
            _ => return Err(CallError::InvalidResult),
        };
        let messages = DiscordMessages::new(reference.channel.into());
        let message = messages
            .get(reference.message.into())
            .await
            .map_err(|_| CallError::InvalidResult)?;
        let prompt = message.body.ok_or(CallError::InvalidResult)?.text;
        let session = lm_chat_session::create(SessionOptions {
            instruction: None,
            model: None,
            tools: Tools::Disabled,
        })
        .await
        .map_err(map_chat_error)?;
        let turn = lm_chat_session::run_turn(
            session.id.clone(),
            TurnInput {
                parts: vec![Content::Text(prompt)],
                context: None,
            },
        )
        .await
        .map_err(map_chat_error)?;
        let _ = turn.events.collect().await;
        let result = turn.done.await.map_err(map_chat_error)?;
        let response = result
            .output
            .into_iter()
            .filter_map(|part| match part {
                Content::Text(text) => Some(text),
                _ => None,
            })
            .collect::<String>();
        if response != "reply:message-20" {
            return Err(CallError::InvalidResult);
        }
        let sent = DiscordMessages::new(message.channel.into())
            .request(MessageDraft::new(response).build())
            .reply_to(message.id.into())
            .send()
            .await
            .map_err(|_| CallError::InvalidResult)?;
        if sent.body.is_none_or(|body| body.text != "reply:message-20") {
            return Err(CallError::InvalidResult);
        }
        lm_chat_session::close(session.id)
            .await
            .map_err(map_chat_error)?;
        drop(subscription);
        Ok(())
    }
}

export!(Probe);
