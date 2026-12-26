wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:chat-session-provider;
        world probe {
            export nelfie:api/lm-chat-session-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lm_chat_session_service::Guest;
use nelfie::api::{
    common::{CallError, Caller},
    lm_chat_types::{
        ChatError, Content, FinishReason, ForkSource, Session, SessionOptions, Tools, Turn,
        TurnEvent, TurnInput, TurnResult,
    },
};

struct Probe;

impl Guest for Probe {
    async fn create(requester: Caller, options: SessionOptions) -> Result<Session, ChatError> {
        if requester.guild != 1
            || requester.plugin.id != "consumer"
            || options.instruction.as_deref() != Some("fixture instruction")
            || !matches!(options.tools, Tools::Disabled)
        {
            return Err(ChatError::Call(CallError::InvalidArgument));
        }
        Ok(Session {
            id: "provider-session-created".to_owned(),
            idle_ttl_ms: 60_000,
        })
    }

    async fn fork(
        requester: Caller,
        source: ForkSource,
        options: SessionOptions,
    ) -> Result<Session, ChatError> {
        if requester.guild != 1
            || requester.plugin.id != "consumer"
            || !matches!(source, ForkSource::Session(id) if id == "provider-session-created")
            || options.instruction.as_deref() != Some("fixture instruction")
        {
            return Err(ChatError::Call(CallError::InvalidArgument));
        }
        Ok(Session {
            id: "provider-session-forked".to_owned(),
            idle_ttl_ms: 60_000,
        })
    }

    async fn run_turn(
        requester: Caller,
        session: String,
        input: TurnInput,
    ) -> Result<Turn, ChatError> {
        if requester.guild != 1
            || requester.plugin.id != "consumer"
            || session != "provider-session-forked"
            || !matches!(input.parts.as_slice(), [Content::Text(text)] if text == "fixture input")
        {
            return Err(ChatError::Call(CallError::InvalidArgument));
        }
        let (mut events_writer, events) = wit_stream::new::<TurnEvent>();
        let (completion, done) = wit_future::new(|| Err(ChatError::ProviderFailed));
        wit_bindgen::spawn_local(async move {
            let written = events_writer
                .write_all(vec![
                    TurnEvent::TextDelta("fixture ".to_owned()),
                    TurnEvent::TextDelta("stream".to_owned()),
                ])
                .await
                .is_empty();
            drop(events_writer);
            let result = if written {
                Ok(TurnResult {
                    output: vec![Content::Text("fixture response".to_owned())],
                    reason: FinishReason::Stop,
                    usage: None,
                })
            } else {
                Err(ChatError::Call(CallError::Cancelled))
            };
            let _ = completion.write(result).await;
        });
        Ok(Turn {
            id: "provider-turn".to_owned(),
            events,
            done,
        })
    }

    async fn cancel_turn(
        requester: Caller,
        session: String,
        turn: String,
    ) -> Result<bool, ChatError> {
        if requester.guild != 1
            || requester.plugin.id != "consumer"
            || session != "provider-session-forked"
            || turn != "provider-turn"
        {
            return Err(ChatError::Call(CallError::InvalidArgument));
        }
        Ok(false)
    }

    async fn close(requester: Caller, session: String) -> Result<(), ChatError> {
        if requester.guild != 1 || requester.plugin.id != "consumer" {
            return Err(ChatError::Call(CallError::InvalidArgument));
        }
        if session != "provider-session-created" && session != "provider-session-forked" {
            return Err(ChatError::Call(CallError::NotFound));
        }
        Ok(())
    }
}

export!(Probe);
