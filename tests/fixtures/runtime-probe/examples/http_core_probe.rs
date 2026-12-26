wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:http-core-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use futures_util::future::join_all;
use nelfie::api::plugin_config;
use wasip3::http::{
    client,
    types::{ErrorCode, Fields, Method, Request, RequestOptions, Response, Scheme},
};

type RequestSent = wasip3::wit_bindgen::FutureReader<Result<(), ErrorCode>>;

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let config = plugin_config::get().await?;
        if config == r#"{"mode":"types"}"# {
            return check_types().await;
        }
        let (authority, mode) = config
            .strip_prefix(r#"{"authority":""#)
            .and_then(|value| value.strip_suffix(r#""}"#))
            .and_then(|value| value.split_once(r#"","mode":""#))
            .ok_or(CallError::InvalidArgument)?;
        if mode == "capacity" {
            return check_capacity(authority).await;
        }
        let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
        let options = RequestOptions::new();
        options
            .set_first_byte_timeout(Some(if mode == "timeout" {
                30_000_000
            } else {
                2_000_000_000
            }))
            .map_err(|_| CallError::InvalidArgument)?;
        options
            .set_between_bytes_timeout(Some(if mode == "slow" {
                50_000_000
            } else {
                2_000_000_000
            }))
            .map_err(|_| CallError::InvalidArgument)?;
        let (request, sent) = Request::new(Fields::new(), None, trailers, Some(options));
        request
            .set_scheme(Some(&Scheme::Http))
            .map_err(|()| CallError::InvalidArgument)?;
        request
            .set_authority(Some(authority))
            .map_err(|()| CallError::InvalidArgument)?;
        request
            .set_path_with_query(Some("/probe"))
            .map_err(|()| CallError::InvalidArgument)?;
        let received = client::send(request).await;
        if matches!(mode, "denied" | "wrong-origin") {
            return expect(matches!(received, Err(ErrorCode::HttpRequestDenied)));
        }
        if mode == "timeout" {
            return expect(matches!(received, Err(ErrorCode::ConnectionReadTimeout)));
        }
        if mode == "oversize" {
            return expect(matches!(received, Err(ErrorCode::HttpResponseBodySize(_))));
        }
        if mode == "revoked" && matches!(received, Err(ErrorCode::HttpRequestDenied)) {
            return Ok(());
        }
        let received = received.map_err(|_| CallError::Unavailable)?;
        expect(received.get_status_code() == if mode == "redirect" { 302 } else { 200 })?;
        expect(received.get_headers().get("x-probe") == [b"ok".to_vec()])?;
        let (body, trailers) = Response::consume_body(received, sent);
        if mode == "drop" {
            drop(body);
            drop(trailers);
            return Ok(());
        }
        if mode == "consumer-revoked" {
            body.collect().await;
            return expect(matches!(trailers.await, Err(ErrorCode::HttpRequestDenied)));
        }
        if mode == "slow" {
            let _ = body.collect().await;
            return expect(matches!(
                trailers.await,
                Err(ErrorCode::ConnectionReadTimeout)
            ));
        }
        let body = body.collect().await;
        if mode == "revoked" {
            return expect(matches!(trailers.await, Err(ErrorCode::HttpRequestDenied)));
        }
        expect(body == b"nelfie")?;
        trailers.await.map_err(|_| CallError::InvalidResult)?;
        Ok(())
    }
}

async fn send_probe(
    authority: &str,
) -> Result<Result<(Response, RequestSent), ErrorCode>, CallError> {
    let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
    let (request, sent) = Request::new(Fields::new(), None, trailers, None);
    request
        .set_scheme(Some(&Scheme::Http))
        .map_err(|()| CallError::InvalidArgument)?;
    request
        .set_authority(Some(authority))
        .map_err(|()| CallError::InvalidArgument)?;
    request
        .set_path_with_query(Some("/probe"))
        .map_err(|()| CallError::InvalidArgument)?;
    Ok(client::send(request).await.map(|response| (response, sent)))
}

async fn check_capacity(authority: &str) -> Result<(), CallError> {
    let attempts = join_all((0..5).map(|_| send_probe(authority))).await;
    let mut responses = Vec::new();
    let mut limited = 0;
    for attempt in attempts {
        match attempt? {
            Ok(response) => responses.push(response),
            Err(ErrorCode::ConnectionLimitReached) => limited += 1,
            Err(_) => return Err(CallError::Unavailable),
        }
    }
    expect(responses.len() == 4 && limited == 1)?;

    let bodies = join_all(
        responses
            .into_iter()
            .map(|(response, sent)| consume_probe(response, sent)),
    )
    .await;
    for body in bodies {
        let body = body?;
        expect(body.len() == 16_000 && body.first() == Some(&b'x'))?;
    }

    let (response, sent) = send_probe(authority)
        .await?
        .map_err(|_| CallError::Unavailable)?;
    expect(response.get_status_code() == 200)?;
    let (body, trailers) = Response::consume_body(response, sent);
    expect(body.collect().await == b"nelfie")?;
    trailers.await.map_err(|_| CallError::InvalidResult)?;
    Ok(())
}

async fn consume_probe(response: Response, sent: RequestSent) -> Result<Vec<u8>, CallError> {
    expect(response.get_status_code() == 200)?;
    let (body, trailers) = Response::consume_body(response, sent);
    let body = body.collect().await;
    trailers.await.map_err(|_| CallError::InvalidResult)?;
    Ok(body)
}

async fn check_types() -> Result<(), CallError> {
    let headers = Fields::new();
    headers
        .append("x-first", b"one")
        .map_err(|_| CallError::InvalidResult)?;
    expect(headers.has("x-first"))?;
    headers
        .set("x-first", &[b"two".to_vec()])
        .map_err(|_| CallError::InvalidResult)?;
    let cloned = headers.clone();
    expect(cloned.get_and_delete("x-first").ok() == Some(vec![b"two".to_vec()]))?;
    expect(!cloned.has("x-first"))?;
    headers
        .delete("x-first")
        .map_err(|_| CallError::InvalidResult)?;
    let headers = Fields::from_list(&[("x-second".to_owned(), b"three".to_vec())])
        .map_err(|_| CallError::InvalidResult)?;
    expect(headers.copy_all() == [("x-second".to_owned(), b"three".to_vec())])?;

    let options = RequestOptions::new();
    options
        .set_connect_timeout(Some(111))
        .map_err(|_| CallError::InvalidResult)?;
    options
        .set_first_byte_timeout(Some(222))
        .map_err(|_| CallError::InvalidResult)?;
    options
        .set_between_bytes_timeout(Some(333))
        .map_err(|_| CallError::InvalidResult)?;
    let options = options.clone();
    expect(
        options.get_connect_timeout() == Some(111)
            && options.get_first_byte_timeout() == Some(222)
            && options.get_between_bytes_timeout() == Some(333),
    )?;

    let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
    let (request, sent) = Request::new(headers, None, trailers, Some(options));
    request
        .set_method(&Method::Post)
        .map_err(|()| CallError::InvalidResult)?;
    request
        .set_path_with_query(Some("/test?q=1"))
        .map_err(|()| CallError::InvalidResult)?;
    request
        .set_scheme(Some(&Scheme::Https))
        .map_err(|()| CallError::InvalidResult)?;
    request
        .set_authority(Some("example.org"))
        .map_err(|()| CallError::InvalidResult)?;
    expect(
        matches!(request.get_method(), Method::Post)
            && request
                .get_scheme()
                .is_some_and(|scheme| matches!(scheme, Scheme::Https))
            && request.get_authority().as_deref() == Some("example.org")
            && request.get_path_with_query().as_deref() == Some("/test?q=1")
            && request.get_options().is_some()
            && request.get_headers().get("x-second") == [b"three".to_vec()],
    )?;
    let (bytes, trailers) = Request::consume_body(request, sent);
    expect(bytes.collect().await.is_empty())?;
    let _ = trailers.await;

    let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
    let (response, sent) = Response::new(Fields::new(), None, trailers);
    response
        .set_status_code(201)
        .map_err(|()| CallError::InvalidResult)?;
    expect(response.get_status_code() == 201 && response.get_headers().copy_all().is_empty())?;
    let (bytes, trailers) = Response::consume_body(response, sent);
    expect(bytes.collect().await.is_empty())?;
    let _ = trailers.await;
    Ok(())
}

fn expect(condition: bool) -> Result<(), CallError> {
    if condition {
        Ok(())
    } else {
        Err(CallError::InvalidResult)
    }
}

export!(Probe);
