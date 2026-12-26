wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-voice-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/discord-voice@0.2.0;
            import nelfie:api/discord-voice-audio@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::CallError as ApiCallError;
use nelfie::api::discord_types::DiscordError;
use nelfie::api::{discord_voice, discord_voice_audio, plugin_config};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        match plugin_config::get().await?.as_str() {
            r#"{"case":"success"}"# => verify_voice_apis().await,
            r#"{"case":"scope-denied"}"# => verify_scope_denied().await,
            r#"{"case":"join-denied"}"# => verify_join_denied().await,
            r#"{"case":"send-denied"}"# => verify_send_denied().await,
            r#"{"case":"send-revoke"}"# => verify_send_revocation().await,
            r#"{"case":"owner-create"}"# => verify_owner_create().await,
            r#"{"case":"owner-denied"}"# => verify_owner_denied().await,
            r#"{"case":"receive-block"}"# => verify_receive_revocation().await,
            _ => Err(CallError::InvalidResult),
        }
    }
}

async fn verify_voice_apis() -> Result<(), CallError> {
    let state = discord_voice::state_get(100)
        .await
        .map_err(|_| CallError::NotFound)?;
    expect(state.user == 100 && state.channel == Some(10) && state.muted && !state.deafened)?;

    let states = discord_voice::state_list(10)
        .await
        .map_err(|_| CallError::NotFound)?;
    expect(states.len() == 1 && states[0].user == 100 && states[0].channel == Some(10))?;

    let connection = discord_voice::join(10)
        .await
        .map_err(|_| CallError::Conflict)?;
    expect(connection.channel == 10 && connection.id == "1")?;
    expect(matches!(
        discord_voice::leave("999".to_owned()).await,
        Err(DiscordError::Call(ApiCallError::NotFound))
    ))?;

    let (mut malformed_writer, malformed_stream) = wit_stream::new::<Vec<i16>>();
    let malformed = discord_voice_audio::send_i16(connection.id.clone(), malformed_stream)
        .await
        .map_err(|_| CallError::Timeout)?;
    let _ = malformed_writer.write_one(vec![0; 1_919]).await;
    drop(malformed_writer);
    expect(matches!(
        malformed.await,
        Err(DiscordError::Call(ApiCallError::InvalidArgument))
    ))?;

    let (mut writer, stream) = wit_stream::new::<Vec<f32>>();
    let sent = discord_voice_audio::send_f32(connection.id.clone(), stream)
        .await
        .map_err(|_| CallError::Unavailable)?;
    expect(writer.write_one(vec![0.25; 1_920]).await.is_none())?;
    drop(writer);
    sent.await.map_err(|_| CallError::InvalidResult)?;

    let (mut received, done) = discord_voice_audio::receive_i16(connection.id.clone())
        .await
        .map_err(|_| CallError::Busy)?;
    let frame = received.next().await.ok_or(CallError::LimitExceeded)?;
    expect(frame.speaker == 100 && frame.samples == [11, -11])?;
    expect(received.next().await.is_none())?;
    done.await.map_err(|_| CallError::Unsupported)?;

    let (mut received, done) = discord_voice_audio::receive_f32(connection.id.clone())
        .await
        .map_err(|_| CallError::Busy)?;
    let frame = received.next().await.ok_or(CallError::LimitExceeded)?;
    expect(frame.speaker == 100 && frame.samples == [11.0_f32 / 32_768.0, -11.0_f32 / 32_768.0])?;
    expect(received.next().await.is_none())?;
    done.await.map_err(|_| CallError::Unsupported)?;

    discord_voice::leave(connection.id.clone())
        .await
        .map_err(|_| CallError::Cancelled)?;
    expect(matches!(
        discord_voice::leave(connection.id).await,
        Err(DiscordError::Call(ApiCallError::NotFound))
    ))
}

async fn verify_scope_denied() -> Result<(), CallError> {
    expect(matches!(
        discord_voice::state_get(100).await,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ))?;
    expect(matches!(
        discord_voice::state_list(10).await,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ))?;
    let connection = discord_voice::join(10)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    discord_voice::leave(connection.id)
        .await
        .map_err(|_| CallError::InvalidResult)
}

async fn verify_join_denied() -> Result<(), CallError> {
    expect(matches!(
        discord_voice::join(10).await,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ))
}

async fn verify_send_denied() -> Result<(), CallError> {
    let connection = discord_voice::join(10)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let (writer, stream) = wit_stream::new::<Vec<i16>>();
    let result = discord_voice_audio::send_i16(connection.id, stream).await;
    drop(writer);
    expect(matches!(
        result,
        Err(DiscordError::Call(ApiCallError::PermissionDenied))
    ))
}

async fn verify_send_revocation() -> Result<(), CallError> {
    let connection = discord_voice::join(10)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let (mut writer, stream) = wit_stream::new::<Vec<i16>>();
    let sent = discord_voice_audio::send_i16(connection.id, stream)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    expect(writer.write_one(vec![7; 1_920]).await.is_none())?;
    expect(matches!(
        sent.await,
        Err(DiscordError::Call(ApiCallError::Cancelled))
    ))?;
    drop(writer);
    Ok(())
}

async fn verify_owner_create() -> Result<(), CallError> {
    let connection = discord_voice::join(10)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    expect(connection.id == "1")
}

async fn verify_owner_denied() -> Result<(), CallError> {
    expect(matches!(
        discord_voice::leave("1".to_owned()).await,
        Err(DiscordError::Call(ApiCallError::NotFound))
    ))
}

async fn verify_receive_revocation() -> Result<(), CallError> {
    let connection = discord_voice::join(10)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    let (mut received, done) = discord_voice_audio::receive_i16(connection.id)
        .await
        .map_err(|_| CallError::InvalidResult)?;
    expect(received.next().await.is_none())?;
    expect(matches!(
        done.await,
        Err(DiscordError::Call(ApiCallError::Cancelled))
    ))
}

fn expect(condition: bool) -> Result<(), CallError> {
    if condition {
        Ok(())
    } else {
        Err(CallError::InvalidResult)
    }
}

export!(Probe);
