use std::{collections::HashMap, error::Error, fmt::Display, str::FromStr, time::Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use form_urlencoded::parse;
use futures_util::{StreamExt as _, stream};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::{
    Response,
    body::{Frame, Incoming},
    http::{StatusCode, Uri, header::CONTENT_TYPE, uri::Authority},
};
use serde_json::{Value, json};
use voicevox_core::StyleType;
use voicevox_engine_lite::{
    AudioQuery, Engine, EnglishMode, FrontendBackend, PronunciationProfile,
    english_transducer_input_error,
};

type ResponseError = Box<dyn Error + Send + Sync>;
type ApiBody = UnsyncBoxBody<Bytes, ResponseError>;
pub(super) type ApiResponse = Response<ApiBody>;

pub(super) async fn audio_query(engine: &Engine, uri: &Uri) -> Result<ApiResponse, ApiError> {
    let params = parameters(uri);
    let text = required::<String>(&params, "text")?;
    let speaker = required(&params, "speaker")?;
    check_core_version(params.get("core_version").map(String::as_str))?;
    let (backend, mode, _, profile) = resolve_frontend(engine, uri, false)?;
    if matches!(
        mode,
        EnglishMode::NaturalV2
            | EnglishMode::NaturalV3
            | EnglishMode::NaturalV4
            | EnglishMode::NaturalV5
    ) && let Some(detail) = english_transducer_input_error(&text)
    {
        return Err(ApiError::invalid(detail));
    }

    if !engine.supports_style(speaker) {
        return Err(ApiError::invalid(format!(
            "unknown speaker style: {speaker}"
        )));
    }

    let query = engine
        .audio_query_with_frontend_profile(&text, speaker, backend, mode, profile)
        .await
        .map_err(ApiError::internal)?;
    Ok(audio_query_response(query))
}

pub(super) async fn accent_phrases(engine: &Engine, uri: &Uri) -> Result<ApiResponse, ApiError> {
    let params = parameters(uri);
    let text = required::<String>(&params, "text")?;
    let speaker = required(&params, "speaker")?;
    let is_kana = optional::<bool>(&params, "is_kana", false)
        .map_err(|error| ApiError::invalid(error.detail))?;
    check_core_version(params.get("core_version").map(String::as_str))?;
    let (backend, mode, _, profile) = resolve_frontend(engine, uri, is_kana)?;
    if !is_kana
        && matches!(
            mode,
            EnglishMode::NaturalV2
                | EnglishMode::NaturalV3
                | EnglishMode::NaturalV4
                | EnglishMode::NaturalV5
        )
        && let Some(detail) = english_transducer_input_error(&text)
    {
        return Err(ApiError::invalid(detail));
    }

    if !engine.supports_style(speaker) {
        return Err(ApiError::invalid(format!(
            "unknown speaker style: {speaker}"
        )));
    }
    let query = if is_kana {
        engine.audio_query_from_kana(&text, speaker).await
    } else {
        engine
            .audio_query_with_frontend_profile(&text, speaker, backend, mode, profile)
            .await
    }
    .map_err(ApiError::internal)?;
    Ok(json_response(
        StatusCode::OK,
        serde_json::to_value(query.accent_phrases).map_err(ApiError::internal)?,
    ))
}

fn audio_query_response(query: AudioQuery) -> ApiResponse {
    let mut result = serde_json::to_value(query).expect("AudioQuery serialization is infallible");
    let object = result
        .as_object_mut()
        .expect("AudioQuery serialization must produce an object");
    object.insert("pauseLength".to_owned(), Value::Null);
    object.insert("pauseLengthScale".to_owned(), json!(1.0));
    json_response(StatusCode::OK, result)
}

fn resolve_frontend(
    engine: &Engine,
    uri: &Uri,
    is_kana: bool,
) -> Result<(FrontendBackend, EnglishMode, bool, PronunciationProfile), ApiError> {
    let backend_override = unique_extension_param(uri, "frontend_backend")?
        .map(|value| {
            FrontendBackend::parse(&value)
                .ok_or_else(|| ApiError::invalid("frontend_backend must be legacy or haqumei"))
        })
        .transpose()?;
    let mode_override = unique_extension_param(uri, "english_mode")?
        .map(|value| {
            EnglishMode::parse(&value).ok_or_else(|| {
                ApiError::invalid(
                    "english_mode must be legacy, off, kana, natural_v1, natural_v2, natural_v3, natural_v4, or natural_v5",
                )
            })
        })
        .transpose()?;
    let profile_override = unique_extension_param(uri, "english_profile")?
        .map(|value| {
            PronunciationProfile::parse(&value)
                .ok_or_else(|| ApiError::invalid("english_profile must be natural or phonetic"))
        })
        .transpose()?;
    let enable_katakana_english = unique_extension_param(uri, "enable_katakana_english")?
        .map(|value| {
            value
                .parse::<bool>()
                .map_err(|_| ApiError::invalid("enable_katakana_english must be true or false"))
        })
        .transpose()?
        .unwrap_or(true);

    let defaults = engine.frontend_defaults();
    let backend = backend_override.unwrap_or(defaults.backend);
    let mut mode = mode_override.unwrap_or(match backend {
        FrontendBackend::Legacy => defaults.legacy_english_mode,
        FrontendBackend::Haqumei => defaults.haqumei_english_mode,
    });
    if profile_override.is_some() && mode != EnglishMode::NaturalV3 {
        return Err(ApiError::invalid(
            "english_profile can only be used with english_mode=natural_v3",
        ));
    }
    let profile = profile_override.unwrap_or(PronunciationProfile::Natural);
    if is_kana {
        return Ok((backend, mode, enable_katakana_english, profile));
    }
    if !enable_katakana_english {
        mode = EnglishMode::Off;
    }
    if backend == FrontendBackend::Haqumei && mode == EnglishMode::Legacy {
        return Err(ApiError::invalid(
            "english_mode=legacy is not supported with frontend_backend=haqumei",
        ));
    }
    Ok((backend, mode, enable_katakana_english, profile))
}

fn unique_extension_param(uri: &Uri, name: &str) -> Result<Option<String>, ApiError> {
    let values = parse(uri.query().unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .collect::<Vec<_>>();
    match values.as_slice() {
        [] => Ok(None),
        [value] => Ok(Some(value.clone())),
        _ => Err(ApiError::invalid(format!(
            "query parameter {name} must not be repeated"
        ))),
    }
}

pub(super) async fn synthesis(
    engine: std::sync::Arc<Engine>,
    uri: &Uri,
    body: Incoming,
) -> Result<ApiResponse, ApiError> {
    let params = parameters(uri);
    let speaker = required(&params, "speaker")?;
    let enable_interrogative_upspeak = optional(&params, "enable_interrogative_upspeak", true)?;
    check_core_version(params.get("core_version").map(String::as_str))?;
    let body = body
        .collect()
        .await
        .map_err(ApiError::bad_request)?
        .to_bytes();
    let query: Value = serde_json::from_slice(&body).map_err(ApiError::bad_request)?;
    let query = parse_audio_query(query)?;

    if !engine.supports_style(speaker) {
        return Err(ApiError::invalid(format!(
            "unknown speaker style: {speaker}"
        )));
    }
    let wav = engine
        .synthesis(&query, speaker, enable_interrogative_upspeak)
        .await
        .map_err(ApiError::internal)?;
    Ok(Response::builder()
        .header(CONTENT_TYPE, "audio/wav")
        .body(full_body(Bytes::from(wav)))
        .unwrap())
}

pub(super) async fn streaming_synthesis(
    engine: std::sync::Arc<Engine>,
    uri: &Uri,
    body: Incoming,
) -> Result<ApiResponse, ApiError> {
    let request = parse_streaming_request(&engine, uri, body).await?;

    let (header, chunks) = engine
        .streaming_synthesis(
            request.query,
            request.speaker,
            request.enable_interrogative_upspeak,
            request.segment_length,
        )
        .await
        .map_err(ApiError::internal)?;
    Ok(Response::builder()
        .header(CONTENT_TYPE, "audio/wav")
        .body(streaming_body(header, chunks))
        .unwrap())
}

pub(super) async fn synthesis_pcm(
    engine: std::sync::Arc<Engine>,
    uri: &Uri,
    body: Incoming,
) -> Result<ApiResponse, ApiError> {
    let params = parameters(uri);
    let format = parse_pcm_format(&params)?;
    let request = parse_streaming_request(&engine, uri, body).await?;

    let sample_rate = request.query.output_sampling_rate.get().get();
    let channels = if request.query.output_stereo { 2 } else { 1 };

    let (wav_header, chunks) = engine
        .streaming_synthesis(
            request.query,
            request.speaker,
            request.enable_interrogative_upspeak,
            request.segment_length,
        )
        .await
        .map_err(ApiError::internal)?;
    pcm_response(wav_header, chunks, format, sample_rate, channels)
}

struct StreamingRequest {
    query: AudioQuery,
    speaker: u32,
    enable_interrogative_upspeak: bool,
    segment_length: Option<f64>,
}

async fn parse_streaming_request(
    engine: &Engine,
    uri: &Uri,
    body: Incoming,
) -> Result<StreamingRequest, ApiError> {
    let params = parameters(uri);
    let speaker = required(&params, "speaker")?;
    let enable_interrogative_upspeak = optional(&params, "enable_interrogative_upspeak", true)?;
    let segment_length = parse_segment_length(&params)?;
    check_core_version(params.get("core_version").map(String::as_str))?;

    let body = body
        .collect()
        .await
        .map_err(ApiError::bad_request)?
        .to_bytes();
    let query: Value = serde_json::from_slice(&body).map_err(ApiError::bad_request)?;
    let query = parse_audio_query(query)?;

    if !engine.supports_style(speaker) {
        return Err(ApiError::invalid(format!(
            "unknown speaker style: {speaker}"
        )));
    }
    if !engine.supports_streaming_style(speaker) {
        return Err(ApiError::invalid(format!(
            "streaming synthesis requires a StreamingTalk style: {speaker}"
        )));
    }

    Ok(StreamingRequest {
        query,
        speaker,
        enable_interrogative_upspeak,
        segment_length,
    })
}

fn parse_segment_length(params: &HashMap<String, String>) -> Result<Option<f64>, ApiError> {
    let Some(value) = params.get("segment_length") else {
        return Ok(None);
    };
    let length = value.parse::<f64>().map_err(ApiError::bad_request)?;
    if !length.is_finite() || length * voicevox_core::FRAME_RATE <= 0.5 {
        return Err(ApiError::bad_request(format!(
            "segment_length must be finite and greater than {} seconds",
            0.5 / voicevox_core::FRAME_RATE
        )));
    }
    Ok(Some(length))
}

#[derive(Clone, Copy, Debug)]
enum PcmFormat {
    I16,
    F32,
}

impl PcmFormat {
    fn as_str(self) -> &'static str {
        match self {
            Self::I16 => "i16",
            Self::F32 => "f32",
        }
    }
}

fn parse_pcm_format(params: &HashMap<String, String>) -> Result<PcmFormat, ApiError> {
    match params.get("format").map(String::as_str).unwrap_or("i16") {
        "i16" => Ok(PcmFormat::I16),
        "f32" => Ok(PcmFormat::F32),
        format => Err(ApiError::bad_request(format!(
            "unsupported format: {format}; expected i16 or f32"
        ))),
    }
}

fn pcm_response(
    wav_header: Vec<u8>,
    chunks: tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>>,
    format: PcmFormat,
    sample_rate: u32,
    channels: u16,
) -> Result<ApiResponse, ApiError> {
    validate_streaming_wav_header(&wav_header, sample_rate, channels)?;
    let body = pcm_streaming_body(chunks, format);
    Ok(Response::builder()
        .header(CONTENT_TYPE, "application/octet-stream")
        .header("X-Audio-Format", format.as_str())
        .header("X-Audio-Sample-Rate", sample_rate.to_string())
        .header("X-Audio-Channels", channels.to_string())
        .body(body)
        .unwrap())
}

fn validate_streaming_wav_header(
    header: &[u8],
    sample_rate: u32,
    channels: u16,
) -> Result<(), ApiError> {
    let block_align = channels * 2;
    let byte_rate = sample_rate
        .checked_mul(u32::from(block_align))
        .ok_or_else(|| ApiError::internal("AudioQuery audio format is out of range"))?;
    if header.len() != 44
        || &header[0..4] != b"RIFF"
        || &header[8..16] != b"WAVEfmt "
        || u32::from_le_bytes(header[16..20].try_into().unwrap()) != 16
        || u16::from_le_bytes(header[20..22].try_into().unwrap()) != 1
        || u16::from_le_bytes(header[22..24].try_into().unwrap()) != channels
        || u32::from_le_bytes(header[24..28].try_into().unwrap()) != sample_rate
        || u32::from_le_bytes(header[28..32].try_into().unwrap()) != byte_rate
        || u16::from_le_bytes(header[32..34].try_into().unwrap()) != block_align
        || u16::from_le_bytes(header[34..36].try_into().unwrap()) != 16
        || &header[36..40] != b"data"
    {
        return Err(ApiError::internal(
            "VOICEVOX CORE returned an unexpected streaming WAV header",
        ));
    }
    Ok(())
}

fn pcm_streaming_body(
    chunks: tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>>,
    format: PcmFormat,
) -> ApiBody {
    let started = Instant::now();
    let pcm_chunks = stream::unfold(
        (Some(chunks), 0_u64, 0_u64, started),
        move |(chunks, mut chunk_count, mut total_bytes, started)| async move {
            let mut chunks = chunks?;
            match chunks.recv().await {
                Some(Ok(bytes)) => {
                    let pcm = match convert_pcm_chunk(bytes, format) {
                        Ok(pcm) => pcm,
                        Err(detail) => {
                            tracing::error!(%detail, "PCM chunk conversion failed");
                            return Some((
                                Err(anyhow::anyhow!(detail).into_boxed_dyn_error()),
                                (None, chunk_count, total_bytes, started),
                            ));
                        }
                    };
                    chunk_count += 1;
                    total_bytes += pcm.len() as u64;
                    Some((
                        Ok(Frame::data(Bytes::from(pcm))),
                        (Some(chunks), chunk_count, total_bytes, started),
                    ))
                }
                Some(Err(error)) => Some((
                    Err(error.into_boxed_dyn_error()),
                    (None, chunk_count, total_bytes, started),
                )),
                None => {
                    tracing::info!(
                        chunk_count,
                        total_pcm_bytes = total_bytes,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "PCM stream complete"
                    );
                    None
                }
            }
        },
    );
    StreamBody::new(pcm_chunks).boxed_unsync()
}

fn convert_pcm_chunk(bytes: Vec<u8>, format: PcmFormat) -> Result<Vec<u8>, &'static str> {
    if bytes.len() % 2 != 0 {
        return Err("CORE returned a PCM chunk with an odd byte count");
    }
    match format {
        PcmFormat::I16 => Ok(bytes),
        PcmFormat::F32 => {
            let mut converted = Vec::with_capacity(bytes.len() * 2);
            for sample in bytes.chunks_exact(2) {
                let sample = i16::from_le_bytes([sample[0], sample[1]]);
                let sample = f32::from(sample) / 32768.0;
                converted.extend_from_slice(&sample.to_le_bytes());
            }
            Ok(converted)
        }
    }
}

pub(super) fn speakers(engine: &Engine, uri: &Uri) -> Result<ApiResponse, ApiError> {
    let params = parameters(uri);
    check_core_version(params.get("core_version").map(String::as_str))?;

    let speakers = engine
        .speakers()
        .iter()
        .filter(|speaker| is_speaking_speaker(speaker))
        .map(|speaker| {
            json!({
                "name": speaker.name,
                "speaker_uuid": speaker.speaker_uuid,
                "styles": speaker.styles.iter().map(|style| json!({
                    "name": style.name,
                    "id": style.id.0,
                    "type": style.r#type,
                })).collect::<Vec<_>>(),
                "version": speaker.version.0,
                "supported_features": {
                    "permitted_synthesis_morphing": "ALL"
                },
            })
        })
        .collect::<Vec<_>>();
    Ok(json_response(StatusCode::OK, json!(speakers)))
}

pub(super) fn speaker_info(
    engine: &Engine,
    uri: &Uri,
    host: Option<&str>,
) -> Result<ApiResponse, ApiError> {
    let params = parameters(uri);
    let speaker_uuid = params
        .get("speaker_uuid")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::invalid("speaker_uuid is required"))?;
    check_core_version(params.get("core_version").map(String::as_str))?;
    let resource_format = params
        .get("resource_format")
        .map(String::as_str)
        .unwrap_or("base64");
    if !matches!(resource_format, "base64" | "url") {
        return Err(ApiError::invalid(
            "resource_format must be either base64 or url",
        ));
    }

    let speaker = engine
        .speakers()
        .iter()
        .find(|speaker| speaker.speaker_uuid == *speaker_uuid && is_speaking_speaker(speaker))
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "該当する話者が見つかりません"))?;

    let (portrait, icon, voice_sample) = if resource_format == "base64" {
        let sample = BASE64.encode(test_tone_wav());
        (
            DUMMY_PNG_BASE64.to_owned(),
            DUMMY_PNG_BASE64.to_owned(),
            sample,
        )
    } else {
        let host = host.ok_or_else(|| ApiError::bad_request("Host header is required"))?;
        let authority = host
            .parse::<Authority>()
            .map_err(|error| ApiError::bad_request(format!("invalid Host header: {error}")))?;
        let base_url = format!(
            "{}://{authority}/_resources",
            uri.scheme_str().unwrap_or("http")
        );
        (
            format!("{base_url}/placeholder.png"),
            format!("{base_url}/placeholder.png"),
            format!("{base_url}/test-tone.wav"),
        )
    };

    let style_infos = speaker
        .styles
        .iter()
        .map(|style| {
            json!({
                "id": style.id.0,
                "icon": icon.clone(),
                "portrait": null,
                "voice_samples": [
                    voice_sample.clone(),
                    voice_sample.clone(),
                    voice_sample.clone()
                ],
            })
        })
        .collect::<Vec<_>>();
    Ok(json_response(
        StatusCode::OK,
        json!({
            "policy": "ダミー情報です。キャラクター固有の利用規約は含まれていません。",
            "portrait": portrait,
            "style_infos": style_infos,
        }),
    ))
}

pub(super) fn dummy_resource(uri: &Uri) -> Result<ApiResponse, ApiError> {
    let (content_type, bytes) = match uri.path() {
        "/_resources/placeholder.png" => (
            "image/png",
            BASE64
                .decode(DUMMY_PNG_BASE64)
                .expect("built-in PNG must be valid base64"),
        ),
        "/_resources/test-tone.wav" => ("audio/wav", test_tone_wav()),
        _ => return Err(ApiError::new(StatusCode::NOT_FOUND, "Not Found")),
    };
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, content_type)
        .header("cache-control", "public, max-age=2592000")
        .body(full_body(Bytes::from(bytes)))
        .unwrap())
}

pub(super) fn version() -> ApiResponse {
    json_response(StatusCode::OK, json!(env!("CARGO_PKG_VERSION")))
}

pub(super) fn playground() -> ApiResponse {
    Response::builder()
        .header(CONTENT_TYPE, "text/html; charset=utf-8")
        .body(full_body(Bytes::from_static(include_bytes!(
            "playground.html"
        ))))
        .unwrap()
}

fn parse_audio_query(mut value: Value) -> Result<AudioQuery, ApiError> {
    const FIELDS: &[&str] = &[
        "accent_phrases",
        "speedScale",
        "pitchScale",
        "intonationScale",
        "volumeScale",
        "prePhonemeLength",
        "postPhonemeLength",
        "outputSamplingRate",
        "outputStereo",
        "kana",
        "pauseLength",
        "pauseLengthScale",
    ];
    let object = value
        .as_object_mut()
        .ok_or_else(|| ApiError::invalid("AudioQuery must be a JSON object"))?;
    if let Some(field) = object
        .keys()
        .find(|field| !FIELDS.contains(&field.as_str()))
    {
        return Err(ApiError::unsupported(format!(
            "AudioQuery field {field} is not supported by this server"
        )));
    }
    if object
        .get("pauseLength")
        .is_some_and(|value| !value.is_null())
        || object
            .get("pauseLengthScale")
            .is_some_and(|value| value.as_f64() != Some(1.0))
    {
        return Err(ApiError::unsupported(
            "non-default pause length is not supported by the pinned VOICEVOX CORE API",
        ));
    }
    object.remove("pauseLength");
    object.remove("pauseLengthScale");
    let query: AudioQuery = serde_json::from_value(value).map_err(ApiError::invalid)?;
    query.validate().map_err(ApiError::invalid)?;
    Ok(query)
}

fn parameters(uri: &Uri) -> HashMap<String, String> {
    parse(uri.query().unwrap_or_default().as_bytes())
        .into_owned()
        .collect()
}

fn required<T>(params: &HashMap<String, String>, name: &str) -> Result<T, ApiError>
where
    T: FromStr,
    T::Err: Display,
{
    params
        .get(name)
        .ok_or_else(|| ApiError::bad_request(format!("missing query parameter: {name}")))?
        .parse()
        .map_err(|error| ApiError::bad_request(format!("invalid {name}: {error}")))
}

fn optional<T>(params: &HashMap<String, String>, name: &str, default: T) -> Result<T, ApiError>
where
    T: FromStr,
    T::Err: Display,
{
    params.get(name).map_or(Ok(default), |value| {
        value
            .parse()
            .map_err(|error| ApiError::bad_request(format!("invalid {name}: {error}")))
    })
}

fn check_core_version(version: Option<&str>) -> Result<(), ApiError> {
    if version.is_some_and(|version| version != voicevox_core::VERSION) {
        return Err(ApiError::invalid(format!(
            "requested core_version does not match the pinned VOICEVOX CORE version ({})",
            voicevox_core::VERSION
        )));
    }
    Ok(())
}

fn is_speaking_speaker(speaker: &voicevox_core::CharacterMeta) -> bool {
    speaker
        .styles
        .iter()
        .any(|style| matches!(style.r#type, StyleType::Talk | StyleType::StreamingTalk))
}

const DUMMY_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+/6DsAAAAASUVORK5CYII=";

fn test_tone_wav() -> Vec<u8> {
    const SAMPLE_RATE: u32 = 24_000;
    const DURATION_MILLIS: u32 = 100;
    const FREQUENCY_HZ: f64 = 440.0;
    const SAMPLE_COUNT: u32 = SAMPLE_RATE * DURATION_MILLIS / 1_000;
    const DATA_SIZE: u32 = SAMPLE_COUNT * 2;

    let mut wav = Vec::with_capacity((44 + DATA_SIZE) as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + DATA_SIZE).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&DATA_SIZE.to_le_bytes());
    for frame in 0..SAMPLE_COUNT {
        let phase =
            std::f64::consts::TAU * FREQUENCY_HZ * f64::from(frame) / f64::from(SAMPLE_RATE);
        let sample = (phase.sin() * 8_000.0) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

fn json_response(status: StatusCode, value: Value) -> ApiResponse {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(full_body(Bytes::from(serde_json::to_vec(&value).unwrap())))
        .unwrap()
}

fn full_body(bytes: Bytes) -> ApiBody {
    Full::new(bytes)
        .map_err(|never| -> ResponseError { match never {} })
        .boxed_unsync()
}

fn streaming_body(
    header: Vec<u8>,
    chunks: tokio::sync::mpsc::Receiver<anyhow::Result<Vec<u8>>>,
) -> ApiBody {
    let header_bytes = header.len() as u64;
    let started = Instant::now();
    let remaining = stream::unfold(
        (chunks, 0_u64, header_bytes, false, started),
        move |(mut chunks, mut chunk_count, mut total_bytes, mut failed, started)| async move {
            match chunks.recv().await {
                Some(Ok(bytes)) => {
                    chunk_count += 1;
                    total_bytes += bytes.len() as u64;
                    Some((
                        Ok(Frame::data(Bytes::from(bytes))),
                        (chunks, chunk_count, total_bytes, failed, started),
                    ))
                }
                Some(Err(error)) => {
                    failed = true;
                    Some((
                        Err(error.into_boxed_dyn_error()),
                        (chunks, chunk_count, total_bytes, failed, started),
                    ))
                }
                None => {
                    if failed {
                        tracing::debug!(
                            chunk_count,
                            total_bytes,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "WAV stream closed after synthesis failure"
                        );
                    } else {
                        tracing::info!(
                            chunk_count,
                            total_bytes,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "WAV stream complete"
                        );
                    }
                    None
                }
            }
        },
    );
    let body_stream =
        stream::once(async move { Ok::<_, ResponseError>(Frame::data(Bytes::from(header))) })
            .chain(remaining);
    StreamBody::new(body_stream).boxed_unsync()
}

#[derive(Debug)]
pub(super) struct ApiError {
    status: StatusCode,
    detail: String,
}

impl ApiError {
    pub(super) fn new(status: StatusCode, detail: impl ToString) -> Self {
        Self {
            status,
            detail: detail.to_string(),
        }
    }

    fn bad_request(error: impl ToString) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error)
    }

    fn invalid(error: impl ToString) -> Self {
        Self::new(StatusCode::UNPROCESSABLE_ENTITY, error)
    }

    fn internal(error: impl ToString) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, error)
    }

    fn unsupported(error: impl ToString) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, error)
    }

    pub(super) fn into_response(self) -> ApiResponse {
        json_response(self.status, json!({ "detail": self.detail }))
    }

    pub(super) fn status(&self) -> StatusCode {
        self.status
    }

    pub(super) fn detail(&self) -> &str {
        &self.detail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn pcm_i16_response_is_headerless_and_has_format_headers() {
        let (sender, receiver) = mpsc::channel(1);
        let pcm = vec![0x34, 0x12, 0xFE, 0xFF];
        sender.send(Ok(pcm.clone())).await.unwrap();
        drop(sender);

        let response = pcm_response(
            test_wav_header(48_000, 2),
            receiver,
            PcmFormat::I16,
            48_000,
            2,
        )
        .unwrap();
        assert_eq!(response.headers()[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(response.headers()["X-Audio-Format"], "i16");
        assert_eq!(response.headers()["X-Audio-Sample-Rate"], "48000");
        assert_eq!(response.headers()["X-Audio-Channels"], "2");
        assert!(response.headers().get("Content-Length").is_none());

        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(bytes.as_ref(), pcm.as_slice());
        assert!(!bytes.starts_with(b"RIFF"));
        assert_eq!(bytes.len() % 2, 0);
    }

    #[tokio::test]
    async fn pcm_f32_response_converts_each_sample_to_f32le() {
        let (sender, receiver) = mpsc::channel(1);
        let mut pcm = i16::MIN.to_le_bytes().to_vec();
        pcm.extend_from_slice(&i16::MAX.to_le_bytes());
        sender.send(Ok(pcm)).await.unwrap();
        drop(sender);

        let response = pcm_response(
            test_wav_header(24_000, 1),
            receiver,
            PcmFormat::F32,
            24_000,
            1,
        )
        .unwrap();
        assert_eq!(response.headers()["X-Audio-Format"], "f32");
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let expected = [
            (-1.0_f32).to_le_bytes(),
            (f32::from(i16::MAX) / 32768.0).to_le_bytes(),
        ]
        .concat();
        assert_eq!(bytes.as_ref(), expected.as_slice());
        assert!(!bytes.starts_with(b"RIFF"));
        assert_eq!(bytes.len() % 4, 0);
    }

    #[tokio::test]
    async fn existing_wav_stream_body_keeps_its_riff_header() {
        let (sender, receiver) = mpsc::channel(1);
        sender.send(Ok(vec![0x34, 0x12])).await.unwrap();
        drop(sender);

        let bytes = streaming_body(test_wav_header(24_000, 1), receiver)
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert!(bytes.starts_with(b"RIFF"));
        assert_eq!(&bytes[44..], &[0x34, 0x12]);
    }

    #[test]
    fn invalid_pcm_format_is_a_bad_request() {
        let params = HashMap::from([("format".to_owned(), "s16".to_owned())]);
        let error = parse_pcm_format(&params).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn streaming_segment_length_defaults_to_core_default() {
        assert_eq!(parse_segment_length(&HashMap::new()).unwrap(), None);
        let params = HashMap::from([("segment_length".to_owned(), "0.8".to_owned())]);
        assert_eq!(parse_segment_length(&params).unwrap(), Some(0.8));
    }

    #[test]
    fn invalid_streaming_segment_length_is_a_bad_request() {
        for value in ["NaN", "inf", "0", "-1", "0.005"] {
            let params = HashMap::from([("segment_length".to_owned(), value.to_owned())]);
            let error = parse_segment_length(&params).unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{value}");
        }
    }

    #[tokio::test]
    async fn full_wav_body_keeps_the_wav_header() {
        let mut wav = test_wav_header(24_000, 1);
        wav.extend_from_slice(&[0x34, 0x12]);
        let bytes = full_body(Bytes::from(wav))
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert!(bytes.starts_with(b"RIFF"));
        assert_eq!(&bytes[44..], &[0x34, 0x12]);
    }

    fn test_wav_header(sample_rate: u32, channels: u16) -> Vec<u8> {
        let block_align = channels * 2;
        let mut header = vec![0; 44];
        header[0..4].copy_from_slice(b"RIFF");
        header[4..8].copy_from_slice(&36_u32.to_le_bytes());
        header[8..16].copy_from_slice(b"WAVEfmt ");
        header[16..20].copy_from_slice(&16_u32.to_le_bytes());
        header[20..22].copy_from_slice(&1_u16.to_le_bytes());
        header[22..24].copy_from_slice(&channels.to_le_bytes());
        header[24..28].copy_from_slice(&sample_rate.to_le_bytes());
        header[28..32].copy_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
        header[32..34].copy_from_slice(&block_align.to_le_bytes());
        header[34..36].copy_from_slice(&16_u16.to_le_bytes());
        header[36..40].copy_from_slice(b"data");
        header
    }
}
