wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:chat-builtin-consumer;
        world probe {
            import nelfie:api/lm-chat-session@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::{Binary, File};
use nelfie::api::{
    lm_chat_session,
    lm_chat_types::{
        ChatError, Content, ForkSource, Session, SessionOptions, Tools, Turn, TurnEvent, TurnInput,
    },
};

struct Probe;

fn map_chat_error(error: ChatError) -> CallError {
    match error {
        ChatError::Call(error) => error,
        _ => CallError::InvalidResult,
    }
}

fn options() -> SessionOptions {
    SessionOptions {
        instruction: Some("guild prompt fixture".to_owned()),
        model: None,
        tools: Tools::Configured,
    }
}

async fn run_text(session: &Session, text: &str) -> Result<(String, Vec<TurnEvent>), CallError> {
    let turn = lm_chat_session::run_turn(
        session.id.clone(),
        TurnInput {
            parts: vec![Content::Text(text.to_owned())],
            context: None,
        },
    )
    .await
    .map_err(map_chat_error)?;
    finish_turn(turn).await
}

fn tool_input_file() -> File {
    let contents = b"tool-input-data".to_vec();
    let (mut writer, bytes) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let written = writer.write_all(contents).await.is_empty();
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

async fn finish_turn(turn: Turn) -> Result<(String, Vec<TurnEvent>), CallError> {
    let events = turn.events.collect().await;
    let result = turn.done.await.map_err(map_chat_error)?;
    let mut text = String::new();
    for content in result.output {
        if let Content::Text(part) = content {
            text.push_str(&part);
        }
    }
    Ok((text, events))
}

fn check_text(actual: &str, expected: &str) -> Result<(), CallError> {
    if actual == expected {
        Ok(())
    } else {
        Err(CallError::InvalidResult)
    }
}

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let base = lm_chat_session::create(options())
            .await
            .map_err(map_chat_error)?;
        check_text(&run_text(&base, "seed").await?.0, "reply:seed")?;

        let branch = lm_chat_session::fork(ForkSource::Session(base.id.clone()), options())
            .await
            .map_err(map_chat_error)?;
        check_text(
            &run_text(&base, "parent-private").await?.0,
            "reply:parent-private",
        )?;
        check_text(
            &run_text(&branch, "child-private").await?.0,
            "reply:child-private",
        )?;
        check_text(
            &run_text(&base, "parent-check").await?.0,
            "parent branch retained only its own turn",
        )?;
        check_text(
            &run_text(&branch, "child-check").await?.0,
            "child branch retained only its own turn",
        )?;

        let tool_turn = lm_chat_session::run_turn(
            branch.id.clone(),
            TurnInput {
                parts: vec![
                    Content::Text("tool-loop".to_owned()),
                    Content::File(tool_input_file()),
                ],
                context: Some(nelfie::api::lm_types::ToolContext {
                    channel: Some(10),
                    message: Some(11),
                    user: Some(12),
                }),
            },
        )
        .await
        .map_err(map_chat_error)?;
        let (tool_reply, tool_events) = finish_turn(tool_turn).await?;
        check_text(&tool_reply, "tool loop completed")?;
        let started = tool_events.iter().any(
            |event| matches!(event, TurnEvent::ToolStarted(id) if id.plugin == "fixture" && id.name == "lookup"),
        );
        let finished = tool_events.iter().any(
            |event| matches!(event, TurnEvent::ToolFinished(id) if id.plugin == "fixture" && id.name == "lookup"),
        );
        if !started || !finished {
            return Err(CallError::InvalidResult);
        }
        let failed = lm_chat_session::run_turn(
            branch.id.clone(),
            TurnInput {
                parts: vec![Content::Text("fail-turn".to_owned())],
                context: None,
            },
        )
        .await
        .map_err(map_chat_error)?;
        let _ = failed.events.collect().await;
        if !matches!(failed.done.await, Err(ChatError::ProviderFailed)) {
            return Err(CallError::InvalidResult);
        }
        check_text(
            &run_text(&branch, "after-failure").await?.0,
            "failed turn was not committed",
        )?;

        let pending = lm_chat_session::run_turn(
            branch.id.clone(),
            TurnInput {
                parts: vec![Content::Text("cancel-me".to_owned())],
                context: None,
            },
        )
        .await
        .map_err(map_chat_error)?;
        if !lm_chat_session::cancel_turn(branch.id.clone(), pending.id.clone())
            .await
            .map_err(map_chat_error)?
        {
            return Err(CallError::InvalidResult);
        }
        let _ = pending.events.collect().await;
        if !matches!(
            pending.done.await,
            Err(ChatError::Call(CallError::Cancelled))
        ) {
            return Err(CallError::InvalidResult);
        }
        check_text(
            &run_text(&branch, "after-cancel").await?.0,
            "cancelled turn was not committed",
        )?;

        lm_chat_session::close(branch.id)
            .await
            .map_err(map_chat_error)?;
        lm_chat_session::close(base.id)
            .await
            .map_err(map_chat_error)?;
        Ok(())
    }
}

export!(Probe);
