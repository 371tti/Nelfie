//! A single logical synthesis request. Only playback negotiates raw audio,
//! since the length of all sentences is unknown until the last one is ready.
use super::{BAD_ENGINE, Backend, Failure, JSON_LIMIT, OUTPUT_LIMIT, Speech, fetch, send};
use crate::wav::Wav;
use anyhow::{Result, ensure};
use axum::{
    body::Body,
    http::header,
    response::{IntoResponse, Response},
};
use futures_util::{StreamExt, stream};
use std::sync::Arc;
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};

fn sentences(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut len = 0;
    let mut prev = ' ';
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        len += 1;
        let next = chars.peek().map(|(_, c)| *c).unwrap_or(' ');
        let numeric = matches!(c, '.' | ',' | ':' | '．' | '，')
            && prev.is_ascii_digit()
            && next.is_ascii_digit();
        let inside_word = c == '.' && prev.is_ascii_alphanumeric() && next.is_ascii_alphanumeric();
        let end = matches!(c, '。' | '！' | '？' | '!' | '?' | '.' | '．' | '\n' | '\r')
            || (len >= 12 && matches!(c, '、' | ',' | '，' | '；' | ';' | '：' | ':'));
        prev = c;
        if len >= 60
            || (len >= 36 && c.is_whitespace())
            || (end
                && !numeric
                && !inside_word
                && !matches!(next, '。' | '！' | '？' | '!' | '?' | '.' | '．'))
        {
            let part = text[start..i + c.len_utf8()].trim();
            if !part.is_empty() {
                parts.push(part.to_owned());
            }
            start = i + c.len_utf8();
            len = 0;
            // Bound engine calls even for a punctuation-heavy message.
            if parts.len() == 15 {
                break;
            }
        }
    }
    let rest = text[start..].trim();
    if !rest.is_empty() {
        parts.push(rest.to_owned());
    }
    parts
}

async fn segment(v: &Backend, input: &Speech, text: &str, playback: bool) -> Result<Wav, Failure> {
    let speaker = input.speaker.to_string();
    let query = fetch(
        v.client
            .post(v.endpoint("audio_query"))
            .query(&[("speaker", speaker.as_str()), ("text", text)]),
        JSON_LIMIT,
    )
    .await?;
    let mut query: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(&query).map_err(|_| BAD_ENGINE)?;
    query.insert("outputSamplingRate".into(), crate::wav::RATE.into());
    query.insert("outputStereo".into(), true.into());
    if let Some(speed) = input.speed {
        query.insert("speedScale".into(), speed.into());
    }
    if let Some(pitch) = input.pitch {
        query.insert("pitchScale".into(), pitch.into());
    }
    // Keep the default silence for downloadable files. For live audio, let
    // the engine start speaking in its first chunk without clipping any PCM.
    let length = if playback {
        query.insert("prePhonemeLength".into(), 0.0.into());
        query.insert("postPhonemeLength".into(), 0.04.into());
        "0.16"
    } else {
        "0.32"
    };
    let response = send(
        v.client
            .post(v.endpoint("streaming_synthesis"))
            .query(&[("speaker", speaker.as_str()), ("segment_length", length)])
            .json(&query),
        OUTPUT_LIMIT,
    )
    .await?;
    Wav::open(response).await.map_err(|_| BAD_ENGINE)
}

pub(super) async fn synthesize(
    v: Arc<Backend>,
    input: Speech,
    slot: OwnedSemaphorePermit,
    deadline: Instant,
    playback: bool,
) -> Result<Response, Failure> {
    if !playback {
        let wav = segment(&v, &input, &input.text, false).await?;
        let length = wav.header.len() + wav.remaining;
        let header = wav.header.to_vec();
        let pcm = stream::try_unfold((wav, slot), move |(mut wav, slot)| async move {
            let block = timeout_at(deadline, wav.next()).await??;
            Ok::<_, anyhow::Error>(block.map(|b| (b, (wav, slot))))
        });
        let body = Body::from_stream(stream::once(async { Ok(header) }).chain(pcm));
        return Ok((
            [
                (header::CONTENT_TYPE, "audio/wav".to_owned()),
                (header::CONTENT_LENGTH, length.to_string()),
            ],
            body,
        )
            .into_response());
    }

    let mut parts = sentences(&input.text).into_iter();
    let first = segment(&v, &input, &parts.next().unwrap(), true).await?;
    // Keep one inference in flight. Once the current sentence has been sent
    // to the player, the next can synthesize while the previous one is playing.
    let state = (first, parts, OUTPUT_LIMIT, slot, v, input);
    let pcm = stream::try_unfold(
        state,
        move |(mut wav, mut parts, mut left, slot, v, input)| async move {
            let block = timeout_at(deadline, async {
                if wav.remaining == 0 {
                    let Some(text) = parts.next() else {
                        return Ok(None);
                    };
                    wav = segment(&v, &input, &text, true)
                        .await
                        .map_err(|_| anyhow::anyhow!("文の合成に失敗しました"))?;
                }
                ensure!(wav.remaining <= left, "音声が上限を超えました");
                wav.next().await
            })
            .await??;
            Ok::<_, anyhow::Error>(block.map(|mut pcm| {
                left -= pcm.len();
                for sample in pcm.as_chunks_mut::<2>().0 {
                    sample.swap(0, 1);
                }
                (pcm, (wav, parts, left, slot, v, input))
            }))
        },
    );
    Ok((
        [(header::CONTENT_TYPE, crate::wav::MEDIA)],
        Body::from_stream(pcm),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_at_sentences_without_breaking_numbers_or_unbounded_requests() {
        assert_eq!(
            sentences("時刻は12:30。\r\nRust 1.90です！？ 値は1,024.5です。"),
            ["時刻は12:30。", "Rust 1.90です！？", "値は1,024.5です。"]
        );
        let long = "声".repeat(61);
        let pieces = sentences(&long);
        assert_eq!(pieces[0].chars().count(), 60);
        assert_eq!(pieces.concat(), long);
        let many = "あ。".repeat(90);
        assert_eq!(sentences(&many).len(), 16);
        assert_eq!(sentences(&many).concat(), many);
    }
}
