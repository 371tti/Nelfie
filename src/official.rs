//! Only the official Bot Server holds this credential. It verifies per-operation
//! grants and supplies the authenticated guild and plugin identity.
mod speech;
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use reqwest::{Client, RequestBuilder, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    env,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    time::{Instant as Deadline, timeout_at},
};

const JSON_LIMIT: usize = 1024 * 1024;
const BAD_ENGINE: Failure = (StatusCode::BAD_GATEWAY, "Invalid backend response");
type Failure = (StatusCode, &'static str);
type Caller = (u64, String);

const SPEAKERS: &str = "official.voice.speakers";
const SYNTHESIZE: &str = "official.voice.synthesize";
const TYPST: &str = "official.typst.render";
const TYPST_PDF: &str = "official.typst.pdf";
const TEX: &str = "official.tex.render";
const OUTPUT_LIMIT: usize = 16 * 1024 * 1024;
const INVALID: Failure = (StatusCode::UNPROCESSABLE_ENTITY, "Invalid operation input");
const TOO_LARGE: Failure = (StatusCode::PAYLOAD_TOO_LARGE, "Input too large");

struct Gateway {
    token: String,
    operations: HashMap<&'static str, Operation>,
}

#[derive(Serialize)]
struct Operation {
    #[serde(default)]
    autocomplete: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    conflict: Option<&'static str>,
    description: &'static str,
    media: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    filename: Option<&'static str>,
    #[serde(skip)]
    backend: Arc<Backend>,
}

struct Backend {
    engine: Url,
    client: Client,
    slots: Arc<Semaphore>,
    max_chars: usize,
    quota: usize,
    window: u64,
    started: Instant,
    usage: Mutex<Usage>,
}

#[derive(Default)]
struct Usage {
    period: u64,
    chars: HashMap<Caller, usize>,
}

impl Backend {
    fn charge(&self, caller: Caller, count: usize) -> Option<u64> {
        let mut usage = self.usage.lock().unwrap();
        let now = self.started.elapsed().as_secs();
        let period = now / self.window;
        if usage.period != period {
            usage.chars.clear();
            usage.period = period;
        }
        let used = usage.chars.entry(caller).or_default();
        if count > self.quota - *used {
            return Some(self.window - now % self.window);
        }
        *used += count;
        None
    }

    fn check(&self, caller: Caller, text: &str) -> Result<Option<Response>, Failure> {
        let count = text.chars().count();
        if text.trim().is_empty() {
            return Err(INVALID);
        }
        if count > self.max_chars {
            return Err(TOO_LARGE);
        }
        Ok(self.charge(caller, count).map(|wait| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, wait.to_string())],
                "Character quota",
            )
                .into_response()
        }))
    }

    fn endpoint(&self, path: &str) -> Url {
        let mut url = self.engine.clone();
        url.set_path(path);
        url
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    pub addr: SocketAddr,
    bot_ip: Option<IpAddr>,
    voicevox_url: Option<String>,
    typst_url: Option<String>,
    tex_url: Option<String>,
    voice: Limits,
    typst: Limits,
    tex: Limits,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    concurrency: usize,
    max_chars: usize,
    quota_chars: usize,
    window_secs: usize,
}

fn positive(key: &str, default: usize) -> Result<usize> {
    let n = match env::var(key) {
        Ok(s) => s.parse()?,
        Err(env::VarError::NotPresent) => default,
        Err(e) => return Err(e.into()),
    };
    ensure!(n > 0, "{key} must be positive");
    Ok(n)
}

pub async fn serve(settings: Settings) -> Result<()> {
    let token = env::var("NELFIE_OFFICIAL_TOKEN")?;
    ensure!(
        token.len() >= 32 && token.bytes().all(|b| b.is_ascii_graphic()),
        "NELFIE_OFFICIAL_TOKEN must contain at least 32 visible ASCII characters"
    );
    let mut gateway = Gateway {
        token,
        operations: HashMap::new(),
    };
    for (key, name, url, limits) in [
        (
            "VOICEVOX_URL",
            "VOICE",
            settings.voicevox_url,
            settings.voice,
        ),
        ("TYPST_URL", "TYPST", settings.typst_url, settings.typst),
        ("TEX_URL", "TEX", settings.tex_url, settings.tex),
    ] {
        let origin = match env::var(key) {
            Ok(value) => value,
            Err(env::VarError::NotPresent) => match url {
                Some(url) => url,
                None => continue,
            },
            Err(e) => return Err(e.into()),
        };
        let engine = crate::services::official_origin(&origin).context(key)?;
        let setting = |suffix: &str, default| positive(&format!("NELFIE_{name}_{suffix}"), default);
        let voice = name == "VOICE";
        let parallel = setting("CONCURRENCY", limits.concurrency)?;
        ensure!(
            parallel <= Semaphore::MAX_PERMITS,
            "{name} concurrency too large"
        );
        let max_chars = setting("MAX_CHARS", limits.max_chars)?;
        let quota = setting("QUOTA_CHARS", limits.quota_chars)?;
        ensure!(
            max_chars <= quota && (!voice || max_chars <= 4096),
            "Invalid {name} character limit"
        );
        let backend = Arc::new(Backend {
            engine,
            client: engine_client()?,
            slots: Arc::new(Semaphore::new(parallel)),
            max_chars,
            quota,
            window: setting("WINDOW_SECS", limits.window_secs)? as u64,
            started: Instant::now(),
            usage: Mutex::default(),
        });
        gateway.register(name, backend);
    }
    ensure!(
        !gateway.operations.is_empty(),
        "No official backends configured"
    );
    let mut app = router(gateway);
    if let Some(ip) = settings.bot_ip {
        app = only_bot(app, ip);
    } else {
        ensure!(
            settings.addr.ip().is_loopback(),
            "Set bot_ip when listening outside loopback"
        );
    }
    axum::serve(
        TcpListener::bind(settings.addr).await?,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

impl Gateway {
    fn register(&mut self, name: &str, backend: Arc<Backend>) {
        let mut add = |id, description, media, filename| {
            self.operations.insert(
                id,
                Operation {
                    autocomplete: id == SPEAKERS,
                    conflict: (id == TYPST).then_some("PNG は 1 ページのみ対応しています。複数ページには PDF を選択してください。"),
                    description,
                    media,
                    filename,
                    backend: backend.clone(),
                },
            );
        };
        match name {
            "VOICE" => {
                add(
                    SPEAKERS,
                    "VOICEVOX の話者とスタイルの一覧を取得します。",
                    "application/json",
                    None,
                );
                add(
                    SYNTHESIZE,
                    "公式 API にテキストと話者 ID を送信し、音声を合成して WAV を順次返します。",
                    "audio/wav",
                    Some("voice.wav"),
                );
            }
            "TYPST" => {
                add(
                    TYPST,
                    "公式 API に Typst 原稿を送信し、1 ページの PNG 画像に変換します。",
                    "image/png",
                    Some("document.png"),
                );
                add(
                    TYPST_PDF,
                    "公式 API に Typst 原稿を送信し、PDF に変換します。",
                    "application/pdf",
                    Some("document.pdf"),
                );
            }
            "TEX" => add(
                TEX,
                "公式 API に TeX 数式を送信し、PNG 画像に変換します。",
                "image/png",
                Some("formula.png"),
            ),
            _ => unreachable!(),
        }
    }
}

fn engine_client() -> Result<Client> {
    Ok(Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(5))
        .build()?)
}

fn only_bot(app: Router, bot_ip: IpAddr) -> Router {
    app.layer(axum::middleware::from_fn(
        move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
              request: Request,
              next: axum::middleware::Next| async move {
            if peer.ip() != bot_ip {
                return StatusCode::FORBIDDEN.into_response();
            }
            next.run(request).await
        },
    ))
}

fn router(gateway: Gateway) -> Router {
    Router::new()
        .route("/v1/operations", get(operations))
        .route("/v1/call/{operation}", post(call_operation))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(Arc::new(gateway))
}

fn single<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn authenticate(gateway: &Gateway, headers: &HeaderMap) -> Result<(), Failure> {
    let token = single(headers, "authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default();
    if !bool::from(gateway.token.as_bytes().ct_eq(token.as_bytes())) {
        return Err((StatusCode::UNAUTHORIZED, "Invalid bot credential"));
    }
    Ok(())
}

async fn operations(
    State(gateway): State<Arc<Gateway>>,
    headers: HeaderMap,
) -> Result<Response, Failure> {
    authenticate(&gateway, &headers)?;
    Ok(Json(&gateway.operations).into_response())
}

fn caller(headers: &HeaderMap) -> Result<Caller, Failure> {
    let guild = single(headers, "x-nelfie-guild")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
        .ok_or((StatusCode::BAD_REQUEST, "Invalid guild"))?;
    let plugin = single(headers, "x-nelfie-plugin")
        .filter(|s| {
            (1..=64).contains(&s.len())
                && s.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
        })
        .ok_or((StatusCode::BAD_REQUEST, "Invalid plugin"))?
        .to_owned();
    Ok((guild, plugin))
}

async fn call_operation(
    State(gateway): State<Arc<Gateway>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Response, Failure> {
    authenticate(&gateway, request.headers())?;
    let caller = caller(request.headers())?;
    let playback = single(request.headers(), "accept") == Some("audio/L16");
    let operation = gateway
        .operations
        .get(id.as_str())
        .ok_or((StatusCode::NOT_FOUND, "Unknown operation"))?;
    let backend = &operation.backend;
    let slot = backend
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| (StatusCode::TOO_MANY_REQUESTS, "Concurrency limit"))?;
    let deadline = Deadline::now() + Duration::from_secs(30);
    timeout_at(deadline, async {
        let document = if matches!(id.as_str(), TYPST | TYPST_PDF) {
            if single(request.headers(), "content-type") != Some(nelfie_document::MIME) {
                return Err((
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "Expected application/cbor",
                ));
            }
            let bytes = axum::body::to_bytes(request.into_body(), nelfie_document::BODY_LIMIT)
                .await
                .map_err(|_| TOO_LARGE)?;
            let doc = nelfie_document::Document::decode(&bytes).map_err(|_| INVALID)?;
            if let Some(response) = backend.check(caller, &doc.source)? {
                return Ok(response);
            }
            let path = if id == TYPST_PDF { "pdf" } else { "render" };
            backend
                .client
                .post(backend.endpoint(path))
                .header(header::CONTENT_TYPE, nelfie_document::MIME)
                .body(bytes)
        } else {
            let Json(input) = Json::<serde_json::Value>::from_request(request, &())
                .await
                .map_err(|e| {
                    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                        TOO_LARGE
                    } else {
                        INVALID
                    }
                })?;
            if !input.is_object() {
                return Err(INVALID);
            }
            match id.as_str() {
                SPEAKERS if input == serde_json::json!({}) => {
                    return Ok((
                        [(header::CONTENT_TYPE, operation.media)],
                        speakers(backend).await?,
                    )
                        .into_response());
                }
                SYNTHESIZE => {
                    let speech: Speech = serde_json::from_value(input).map_err(|_| INVALID)?;
                    if speech.speed.is_some_and(|v| !(0.5..=2.0).contains(&v))
                        || speech.pitch.is_some_and(|v| !(-0.15..=0.15).contains(&v))
                    {
                        return Err(INVALID);
                    }
                    if let Some(response) = backend.check(caller, &speech.text)? {
                        return Ok(response);
                    }
                    return speech::synthesize(backend.clone(), speech, slot, deadline, playback)
                        .await;
                }
                TEX => {
                    let document: Document = serde_json::from_value(input).map_err(|_| INVALID)?;
                    if let Some(response) = backend.check(caller, &document.source)? {
                        return Ok(response);
                    }
                    backend
                        .client
                        .post(backend.endpoint("render"))
                        .json(&document)
                }
                _ => return Err(INVALID),
            }
        };
        let bytes = fetch(document, OUTPUT_LIMIT).await?;
        let signature: &[u8] = if id == TYPST_PDF {
            b"%PDF-"
        } else {
            b"\x89PNG\r\n\x1a\n"
        };
        if !bytes.starts_with(signature) {
            return Err(BAD_ENGINE);
        }
        Ok(([(header::CONTENT_TYPE, operation.media)], bytes).into_response())
    })
    .await
    .map_err(|_| (StatusCode::GATEWAY_TIMEOUT, "Operation deadline exceeded"))?
}

async fn send(request: RequestBuilder, limit: usize) -> Result<reqwest::Response, Failure> {
    let response = request.send().await.map_err(|_| BAD_ENGINE)?;
    match response.status() {
        StatusCode::CONFLICT => return Err((StatusCode::CONFLICT, "Output format conflict")),
        StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY => return Err(INVALID),
        StatusCode::PAYLOAD_TOO_LARGE => return Err(TOO_LARGE),
        StatusCode::TOO_MANY_REQUESTS => {
            return Err((StatusCode::TOO_MANY_REQUESTS, "Backend busy"));
        }
        _ => {}
    }
    if response.status() != StatusCode::OK
        || response.content_length().is_some_and(|n| n > limit as u64)
    {
        return Err(BAD_ENGINE);
    }
    Ok(response)
}

async fn fetch(request: RequestBuilder, limit: usize) -> Result<Vec<u8>, Failure> {
    let mut response = send(request, limit).await?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| BAD_ENGINE)? {
        if chunk.len() > limit - body.len() {
            return Err(BAD_ENGINE);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn speakers(v: &Backend) -> Result<Vec<u8>, Failure> {
    let bytes = fetch(v.client.get(v.endpoint("speakers")), JSON_LIMIT).await?;
    serde_json::from_slice::<Vec<serde::de::IgnoredAny>>(&bytes).map_err(|_| BAD_ENGINE)?;
    Ok(bytes)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Speech {
    text: String,
    speaker: u32,
    speed: Option<f64>,
    pitch: Option<f64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    source: String,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::Body;
    use axum::{body::to_bytes, extract::Query, http::HeaderMap, response::Redirect};
    use futures_util::stream;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    pub(crate) const WAV: &[u8] = b"RIFF(\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x80\xbb\0\0\0\xee\x02\0\x04\0\x10\0data\x04\0\0\0\0\0\0\0";
    const TOKEN: &str = "12345678901234567890123456789012";
    fn voice(engine: Url) -> Backend {
        Backend {
            engine,
            client: engine_client().unwrap(),
            slots: Arc::new(Semaphore::new(1)),
            max_chars: 2,
            quota: 2,
            window: 60,
            started: Instant::now(),
            usage: Mutex::default(),
        }
    }

    pub(crate) fn voice_api(engine: Url) -> Router {
        let mut backend = voice(engine);
        backend.max_chars = 200;
        backend.quota = 10000;
        let mut gateway = Gateway {
            token: "k".repeat(32),
            operations: HashMap::new(),
        };
        gateway.register("VOICE", Arc::new(backend));
        router(gateway)
    }

    #[tokio::test]
    async fn official_access_requires_both_the_bot_peer_and_token() {
        let app = only_bot(
            voice_api(Url::parse("http://127.0.0.1").unwrap()),
            "192.168.10.11".parse().unwrap(),
        );
        for (peer, token, expected) in [
            ("192.168.10.12:1234", "k", StatusCode::FORBIDDEN),
            ("192.168.10.11:1234", "z", StatusCode::UNAUTHORIZED),
            ("192.168.10.11:1234", "k", StatusCode::OK),
        ] {
            let req = Request::builder()
                .uri("/v1/operations")
                .extension(ConnectInfo(peer.parse::<SocketAddr>().unwrap()))
                .header("X-Forwarded-For", "192.168.10.11")
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", token.repeat(32)),
                )
                .body(Body::empty())
                .unwrap();
            assert_eq!(app.clone().oneshot(req).await.unwrap().status(), expected);
        }
    }

    #[test]
    fn quota_is_per_plugin_and_resets_on_period_boundary() {
        let mut v = voice(Url::parse("http://localhost").unwrap());
        let caller = (1, "one".into());
        assert_eq!(v.charge(caller.clone(), 2), None);
        assert!(v.charge(caller.clone(), 1).is_some());
        assert_eq!(v.charge((1, "two".into()), 2), None);
        v.started -= Duration::from_secs(60);
        assert_eq!(v.charge(caller, 2), None);
    }

    #[tokio::test]
    async fn reject_malformed_or_incomplete_streams() {
        use crate::wav::Wav;
        let response = |bytes: Vec<u8>| {
            let data = stream::iter([Ok::<_, std::io::Error>(bytes)]);
            axum::http::Response::new(reqwest::Body::wrap_stream(data)).into()
        };
        let mut invalid = WAV.to_vec();
        invalid[24..28].copy_from_slice(&0_u32.to_le_bytes());
        assert!(Wav::open(response(invalid)).await.is_err());
        let mut over = WAV.to_vec();
        over[40..44].copy_from_slice(&(OUTPUT_LIMIT as u32).to_le_bytes());
        over[4..8].copy_from_slice(&(OUTPUT_LIMIT as u32 + 36).to_le_bytes());
        assert!(Wav::open(response(over)).await.is_err());
        for size in [47, 49] {
            let mut bytes = WAV.to_vec();
            bytes.resize(size, 0);
            let mut wav = Wav::open(response(bytes)).await.unwrap();
            assert!(wav.next().await.is_err());
        }
    }

    async fn call(api: &Router, guild: u64, token: &str, text: &str) -> Response {
        voice_request(api, guild, token, json!({"text":text,"speaker":7})).await
    }

    async fn voice_request(api: &Router, guild: u64, token: &str, input: Value) -> Response {
        let req = Request::post("/v1/call/official.voice.synthesize")
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-nelfie-guild", guild)
            .header("x-nelfie-plugin", "voice")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(input.to_string()))
            .unwrap();
        api.clone().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn local_voicevox_protocol_and_limits() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        async fn query(headers: HeaderMap, Query(input): Query<Speech>) -> Json<Value> {
            assert!(!headers.contains_key(header::AUTHORIZATION));
            assert!(matches!(input.speaker, 7 | 8));
            assert_eq!(input.text, "猫&");
            Json(json!({"speedScale":1,"pitchScale":0,"accentPhrases":[]}))
        }
        async fn synthesis(
            Query(params): Query<HashMap<String, String>>,
            Json(query): Json<Value>,
        ) -> &'static [u8] {
            assert_eq!(params["segment_length"], "0.32");
            let mut expected = match params["speaker"].parse::<u32>().unwrap() {
                7 => json!({"speedScale":1,"pitchScale":0,"accentPhrases":[]}),
                8 => json!({"speedScale":2.0,"pitchScale":-0.15,"accentPhrases":[]}),
                _ => unreachable!(),
            };
            expected["outputSamplingRate"] = json!(48000);
            expected["outputStereo"] = json!(true);
            assert_eq!(query, expected);
            WAV
        }
        let engine = Router::new()
            .route("/audio_query", post(query))
            .route("/streaming_synthesis", post(synthesis))
            .route("/speakers", get(|| async { Redirect::temporary("/other") }))
            .route("/other", get(|| async { "[]" }));
        let task = tokio::spawn(async move { axum::serve(listener, engine).await.unwrap() });
        let v = voice(origin);
        assert_eq!(
            fetch(v.client.get(v.endpoint("speakers")), JSON_LIMIT).await,
            Err(BAD_ENGINE)
        );
        assert_eq!(
            fetch(v.client.get(v.endpoint("other")), 1).await,
            Err(BAD_ENGINE)
        );
        let mut gateway = Gateway {
            token: TOKEN.into(),
            operations: HashMap::new(),
        };
        gateway.register("VOICE", Arc::new(v));
        let api = router(gateway);
        assert_eq!(call(&api, 1, "bad", "猫&").await.status(), 401);
        assert_eq!(call(&api, 0, TOKEN, "猫&").await.status(), 400);
        assert_eq!(call(&api, 1, TOKEN, "猫&犬").await.status(), 413);
        for (speed, pitch, status) in [(0.49, 0.0, 422), (1.0, 0.16, 422), (2.0, -0.15, 200)] {
            let input = json!({"text":"猫&","speaker":8,"speed":speed,"pitch":pitch});
            assert_eq!(voice_request(&api, 3, TOKEN, input).await.status(), status);
        }
        let success = call(&api, 1, TOKEN, "猫&").await;
        assert_eq!(success.headers()[header::CONTENT_TYPE], "audio/wav");
        assert_eq!(to_bytes(success.into_body(), 64).await.unwrap(), WAV);
        let denied = call(&api, 1, TOKEN, "猫&").await;
        assert_eq!(denied.status(), 429);
        assert!(denied.headers().contains_key(header::RETRY_AFTER));
        assert_eq!(call(&api, 2, TOKEN, "猫&").await.status(), 200);
        task.abort();
    }

    #[tokio::test]
    async fn catalog_and_render() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let engine = Router::new()
            .route(
                "/render",
                post(|headers: HeaderMap, data: axum::body::Bytes| async move {
                    assert_eq!(headers[header::CONTENT_TYPE], nelfie_document::MIME);
                    let doc = nelfie_document::Document::decode(&data).unwrap();
                    assert_eq!(doc.files[0].data, [0, 255]);
                    if doc.source == "猫" {
                        (StatusCode::OK, &b"\x89PNG\r\n\x1a\n"[..])
                    } else if doc.source == "2" {
                        (StatusCode::CONFLICT, b"".as_slice())
                    } else {
                        (
                            StatusCode::UNPROCESSABLE_ENTITY,
                            b"private diagnostic".as_slice(),
                        )
                    }
                }),
            )
            .route("/pdf", post(|| async { "%PDF-1.7" }));
        let task = tokio::spawn(async move { axum::serve(listener, engine).await.unwrap() });
        let mut gateway = Gateway {
            token: TOKEN.into(),
            operations: HashMap::new(),
        };
        let mut backend = voice(origin);
        backend.quota = 4;
        gateway.register("TYPST", Arc::new(backend));
        let api = router(gateway);
        let list = |token| {
            api.clone().oneshot(
                Request::get("/v1/operations")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(list("bad").await.unwrap().status(), 401);
        let catalog = list(TOKEN).await.unwrap();
        let body = to_bytes(catalog.into_body(), 1024).await.unwrap();
        let map: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(map.as_object().unwrap().len(), 2);
        assert_eq!(map[TYPST]["filename"], "document.png");
        assert_eq!(map[TYPST_PDF]["filename"], "document.pdf");
        assert!(map[TYPST].get("backend").is_none());
        assert!(map[TYPST]["conflict"].as_str().unwrap().contains("PDF"));
        assert!(map[TYPST_PDF].get("conflict").is_none());
        let render = |id: &str, source: &str| {
            api.clone().oneshot(
                Request::post(format!("/v1/call/{id}"))
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .header("x-nelfie-guild", "1")
                    .header("x-nelfie-plugin", "test")
                    .header(header::CONTENT_TYPE, nelfie_document::MIME)
                    .body(Body::from(
                        nelfie_document::Document {
                            source: source.to_owned(),
                            files: vec![nelfie_document::Asset {
                                path: "bin".into(),
                                data: vec![0, 255],
                            }],
                        }
                        .encode()
                        .unwrap(),
                    ))
                    .unwrap(),
            )
        };
        assert_eq!(render(TYPST, "2").await.unwrap().status(), 409);
        let failure = render(TYPST, "#").await.unwrap();
        assert_eq!(failure.status(), 422);
        assert_eq!(to_bytes(failure.into_body(), 128).await.unwrap(), INVALID.1);
        let success = render(TYPST, "猫").await.unwrap();
        assert_eq!(success.headers()[header::CONTENT_TYPE], "image/png");
        let success = render(TYPST_PDF, "猫").await.unwrap();
        assert_eq!(success.headers()[header::CONTENT_TYPE], "application/pdf");
        assert_eq!(
            to_bytes(success.into_body(), 128).await.unwrap(),
            "%PDF-1.7"
        );
        assert_eq!(render(TYPST, "猫").await.unwrap().status(), 429);
        task.abort();
    }
}
