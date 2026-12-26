wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:lm-tool-path-consumer;
        world probe {
            import nelfie:api/lm-chat-session@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    common::{Binary, File},
    lm_chat_session,
    lm_chat_types::{
        ChatError, Content, Session, SessionOptions, Tools, Turn, TurnEvent, TurnInput,
    },
    lm_types::{ToolContext, ToolId},
};

struct Probe;

fn map_error(error: ChatError) -> CallError {
    match error {
        ChatError::Call(error) => error,
        ChatError::ProviderUnavailable => CallError::NotFound,
        ChatError::ProviderFailed => CallError::Unavailable,
        ChatError::ToolFailed(_) => CallError::Conflict,
    }
}

fn context() -> Option<ToolContext> {
    Some(ToolContext {
        channel: Some(10),
        message: Some(21),
        user: Some(12),
    })
}

fn input_file() -> File {
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let written = writer
            .write_all(b"tool-input-data".to_vec())
            .await
            .is_empty();
        drop(writer);
        let _ = completion
            .write(if written {
                Ok(())
            } else {
                Err(CallError::Internal)
            })
            .await;
    });
    File {
        name: "input.txt".to_owned(),
        data: Binary {
            mime: "text/plain".to_owned(),
            length: Some(15),
            bytes,
            done,
        },
    }
}

fn options() -> SessionOptions {
    SessionOptions {
        instruction: Some("guild prompt fixture".to_owned()),
        model: None,
        tools: Tools::Configured,
    }
}

async fn run(session: &Session, text: &str, with_file: bool) -> Result<Turn, CallError> {
    lm_chat_session::run_turn(
        session.id.clone(),
        TurnInput {
            parts: if with_file {
                vec![Content::Text(text.to_owned()), Content::File(input_file())]
            } else {
                vec![Content::Text(text.to_owned())]
            },
            context: context(),
        },
    )
    .await
    .map_err(map_error)
}

async fn expect_tool_failure(session: &Session, text: &str) -> Result<(), CallError> {
    let turn = run(session, text, false).await?;
    let events = turn.events.collect().await;
    match turn.done.await {
        Err(ChatError::ToolFailed(ToolId { plugin, name }))
            if plugin == "fixture"
                && name == "lookup"
                && events.iter().any(|event| {
                    matches!(event,
                    TurnEvent::ToolStarted(id) if id.plugin == "fixture" && id.name == "lookup")
                })
                && !events.iter().any(|event| {
                    matches!(event,
                    TurnEvent::ToolFinished(id) if id.plugin == "fixture" && id.name == "lookup")
                }) =>
        {
            Ok(())
        }
        _ => Err(CallError::InvalidResult),
    }
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let failures = lm_chat_session::create(options())
            .await
            .map_err(map_error)?;
        for prompt in [
            "tool-path-denied-scope",
            "tool-path-cross-guild",
            "tool-path-oversized",
        ] {
            expect_tool_failure(&failures, prompt).await?;
        }
        lm_chat_session::close(failures.id)
            .await
            .map_err(map_error)?;

        let session = lm_chat_session::create(options())
            .await
            .map_err(map_error)?;
        let turn = run(&session, "tool-loop", true).await?;
        let events = turn.events.collect().await;
        let result = turn.done.await.map_err(map_error)?;
        let text = result
            .output
            .into_iter()
            .filter_map(|content| match content {
                Content::Text(text) => Some(text),
                _ => None,
            })
            .collect::<String>();
        if text != "tool loop completed"
            || !events.iter().any(|event| {
                matches!(event,
                TurnEvent::ToolStarted(id) if id.plugin == "fixture" && id.name == "lookup")
            })
            || !events.iter().any(|event| {
                matches!(event,
                TurnEvent::ToolFinished(id) if id.plugin == "fixture" && id.name == "lookup")
            })
        {
            return Err(CallError::InvalidResult);
        }

        lm_chat_session::close(session.id).await.map_err(map_error)
    }
}

export!(Probe);
