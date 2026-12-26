wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:chat-session-consumer;
        world probe {
            import nelfie:api/lm-chat-session@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    lm_chat_session,
    lm_chat_types::{
        ChatError, Content, FinishReason, ForkSource, SessionOptions, Tools, TurnEvent, TurnInput,
    },
};

struct Probe;

fn map_chat_error(error: ChatError) -> CallError {
    match error {
        ChatError::Call(error) => error,
        _ => CallError::InvalidResult,
    }
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let options = SessionOptions {
            instruction: Some("fixture instruction".to_owned()),
            model: None,
            tools: Tools::Disabled,
        };
        let created = lm_chat_session::create(options.clone())
            .await
            .map_err(map_chat_error)?;
        if created.id.len() != 32
            || created.id == "provider-session-created"
            || created.idle_ttl_ms != 60_000
        {
            return Err(CallError::InvalidResult);
        }

        let forked = lm_chat_session::fork(ForkSource::Session(created.id.clone()), options)
            .await
            .map_err(map_chat_error)?;
        if forked.id.len() != 32 || forked.id == created.id || forked.idle_ttl_ms != 60_000 {
            return Err(CallError::InvalidResult);
        }

        let turn = lm_chat_session::run_turn(
            forked.id.clone(),
            TurnInput {
                parts: vec![Content::Text("fixture input".to_owned())],
                context: None,
            },
        )
        .await
        .map_err(map_chat_error)?;
        if turn.id != "provider-turn" {
            return Err(CallError::InvalidResult);
        }
        let events = turn.events.collect().await;
        if !matches!(
            events.as_slice(),
            [TurnEvent::TextDelta(first), TurnEvent::TextDelta(second)]
                if first == "fixture " && second == "stream"
        ) {
            return Err(CallError::InvalidResult);
        }
        let result = turn.done.await.map_err(map_chat_error)?;
        if result.reason != FinishReason::Stop
            || !matches!(result.output.as_slice(), [Content::Text(text)] if text == "fixture response")
        {
            return Err(CallError::InvalidResult);
        }

        if lm_chat_session::cancel_turn(forked.id.clone(), turn.id)
            .await
            .map_err(map_chat_error)?
        {
            return Err(CallError::InvalidResult);
        }
        lm_chat_session::close(forked.id.clone())
            .await
            .map_err(map_chat_error)?;
        if !matches!(
            lm_chat_session::close(forked.id).await,
            Err(ChatError::Call(CallError::NotFound))
        ) {
            return Err(CallError::InvalidResult);
        }
        lm_chat_session::close(created.id)
            .await
            .map_err(map_chat_error)?;
        Ok(())
    }
}

export!(Probe);
