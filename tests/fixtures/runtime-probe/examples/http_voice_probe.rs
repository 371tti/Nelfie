wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:http-voice-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/discord-voice@0.2.0;
            import nelfie:api/discord-voice-audio@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{discord_voice, discord_voice_audio, plugin_config};
use wasip3::http::{
    client,
    types::{ErrorCode, Fields, Request, Response, Scheme},
};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let config: serde_json::Value = serde_json::from_str(&plugin_config::get().await?)
            .map_err(|_| CallError::InvalidArgument)?;
        let authority = config["authority"]
            .as_str()
            .ok_or(CallError::InvalidArgument)?;
        let expect_denied = config["expect_denied"].as_bool() == Some(true);
        let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
        let (request, sent) = Request::new(Fields::new(), None, trailers, None);
        request
            .set_scheme(Some(&Scheme::Http))
            .map_err(|()| CallError::InvalidArgument)?;
        request
            .set_authority(Some(authority))
            .map_err(|()| CallError::InvalidArgument)?;
        request
            .set_path_with_query(Some("/voice"))
            .map_err(|()| CallError::InvalidArgument)?;
        let received = client::send(request).await;
        if expect_denied {
            return if matches!(received, Err(ErrorCode::HttpRequestDenied)) {
                Ok(())
            } else {
                Err(CallError::InvalidResult)
            };
        }

        let response = received.map_err(|_| CallError::Unavailable)?;
        if response.get_status_code() != 200 {
            return Err(CallError::InvalidResult);
        }
        let (body, trailers) = Response::consume_body(response, sent);
        let bytes = body.collect().await;
        trailers.await.map_err(|_| CallError::InvalidResult)?;
        if bytes.len() != 3_840 {
            return Err(CallError::InvalidResult);
        }
        let samples = bytes
            .chunks_exact(2)
            .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>();
        if samples.len() != 1_920 {
            return Err(CallError::InvalidResult);
        }

        let connection = discord_voice::join(10)
            .await
            .map_err(|_| CallError::PermissionDenied)?;
        let (mut writer, stream) = wit_stream::new::<Vec<i16>>();
        let sent = discord_voice_audio::send_i16(connection.id.clone(), stream)
            .await
            .map_err(|_| CallError::Unavailable)?;
        if writer.write_one(samples).await.is_some() {
            return Err(CallError::Cancelled);
        }
        drop(writer);
        sent.await.map_err(|_| CallError::InvalidResult)?;
        discord_voice::leave(connection.id)
            .await
            .map_err(|_| CallError::Unavailable)
    }
}

export!(Probe);
