use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Instant};

use hyper::{
    Request,
    body::Incoming,
    http::{Method, StatusCode, header::HOST},
};
use voicevox_engine_lite::Engine;

use crate::api::{self, ApiError, ApiResponse};

pub async fn handle(
    engine: Arc<Engine>,
    request: Request<Incoming>,
    peer_addr: SocketAddr,
) -> Result<ApiResponse, Infallible> {
    let method = request.method().clone();
    let method_for_log = method.clone();
    let uri = request.uri().clone();
    let path = uri.path().to_owned();
    let host = request
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let started = Instant::now();
    let result = match (method, path.as_str()) {
        (Method::GET, "/") => Ok(api::playground()),
        (Method::POST, "/audio_query") => api::audio_query(&engine, &uri).await,
        (Method::POST, "/accent_phrases") => api::accent_phrases(&engine, &uri).await,
        (Method::POST, "/synthesis") => {
            api::synthesis(Arc::clone(&engine), &uri, request.into_body()).await
        }
        (Method::POST, "/streaming_synthesis") => {
            api::streaming_synthesis(Arc::clone(&engine), &uri, request.into_body()).await
        }
        (Method::POST, "/synthesis_pcm") => {
            api::synthesis_pcm(Arc::clone(&engine), &uri, request.into_body()).await
        }
        (Method::GET, "/speakers") => api::speakers(&engine, &uri),
        (Method::GET, "/speaker_info") => api::speaker_info(&engine, &uri, host.as_deref()),
        (Method::GET, "/_resources/placeholder.png" | "/_resources/test-tone.wav") => {
            api::dummy_resource(&uri)
        }
        (Method::GET, "/version") => Ok(api::version()),
        (
            Method::GET | Method::POST,
            "/audio_query"
            | "/accent_phrases"
            | "/synthesis"
            | "/streaming_synthesis"
            | "/synthesis_pcm"
            | "/speakers"
            | "/speaker_info"
            | "/version",
        ) => Err(ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method Not Allowed",
        )),
        _ => Err(ApiError::new(StatusCode::NOT_FOUND, "Not Found")),
    };
    let response_ready_ms = started.elapsed().as_millis() as u64;
    let response = match result {
        Ok(response) => {
            tracing::info!(
                client = %peer_addr.ip(),
                method = %method_for_log,
                path,
                status = response.status().as_u16(),
                response_ready_ms,
                "HTTP request"
            );
            response
        }
        Err(error) => {
            let status = error.status().as_u16();
            if error.status().is_server_error() {
                tracing::error!(
                    client = %peer_addr.ip(),
                    method = %method_for_log,
                    path,
                    status,
                    response_ready_ms,
                    detail = %error.detail(),
                    "HTTP request failed"
                );
            } else {
                tracing::warn!(
                    client = %peer_addr.ip(),
                    method = %method_for_log,
                    path,
                    status,
                    response_ready_ms,
                    detail = %error.detail(),
                    "HTTP request rejected"
                );
            }
            error.into_response()
        }
    };
    Ok(response)
}
