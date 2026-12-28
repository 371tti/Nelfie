//! Lite returns stereo PCM WAV. The gateway streams playback as headerless audio/L16.
//! HTTP chunks can split the header or even a single sample.
use crate::services::MAX_FILE;
use anyhow::{Result, ensure};
use axum::body::Bytes;
use futures_util::TryStreamExt;
use std::{io, pin::Pin};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::StreamReader;

pub(crate) const RATE: u32 = 48000;
pub(crate) const MEDIA: &str = "audio/L16;rate=48000;channels=2";
const FRAME: usize = 4;
const BYTES_PER_SECOND: usize = RATE as usize * FRAME;
// One Discord voice packet, 960 stereo frames at 48 kHz.
const BLOCK: usize = BYTES_PER_SECOND / 50;
pub(crate) const PLAYBACK_LIMIT: std::time::Duration =
    std::time::Duration::from_secs(40 + MAX_FILE.div_ceil(BYTES_PER_SECOND) as u64);

pub(crate) struct Wav {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    pub header: [u8; 44],
    pub remaining: usize,
}

impl Wav {
    pub async fn open(response: reqwest::Response) -> Result<Self> {
        let length = response.content_length();
        let mut reader = Box::pin(StreamReader::new(
            response.bytes_stream().map_err(io::Error::other),
        ));
        let mut h = [0; 44];
        reader.read_exact(&mut h).await?;
        let number = |i| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        let rate = number(24);
        let remaining = number(40) as usize;
        ensure!(
            &h[..4] == b"RIFF"
                && &h[8..16] == b"WAVEfmt "
                && number(16) == 16
                && &h[20..24] == b"\x01\0\x02\0"
                && rate == RATE
                && number(28) as usize == BYTES_PER_SECOND
                && &h[32..40] == b"\x04\0\x10\0data"
                && (FRAME..=MAX_FILE - 44).contains(&remaining)
                && remaining.is_multiple_of(FRAME)
                && number(4) as usize == remaining + 36
                && length.is_none_or(|n| n == remaining as u64 + 44),
            "音声ストリームの WAV ヘッダーが不正です"
        );
        Ok(Self {
            reader,
            header: h,
            remaining,
        })
    }

    /// Read at most 20 ms. Verify EOF before releasing the final block.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let mut bytes = vec![0; self.remaining.min(BLOCK)];
        self.reader.read_exact(&mut bytes).await?;
        self.remaining -= bytes.len();
        if self.remaining == 0 {
            ensure!(
                self.reader.read(&mut [0]).await? == 0,
                "音声サイズが宣言を超えました"
            );
        }
        Ok(Some(bytes))
    }
}

/// HTTP audio/L16 has signed big-endian samples and no length header.
pub(crate) struct PcmStream {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    remaining: usize,
}

impl PcmStream {
    pub fn open(response: reqwest::Response) -> Result<Self> {
        ensure!(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .is_some_and(|h| h == MEDIA),
            "音声ストリームの形式が不正です"
        );
        Ok(Self {
            reader: Box::pin(StreamReader::new(
                response.bytes_stream().map_err(io::Error::other),
            )),
            remaining: MAX_FILE,
        })
    }

    pub async fn next(&mut self) -> Result<Option<Bytes>> {
        let mut bytes = Vec::with_capacity(BLOCK);
        let len = (&mut self.reader)
            .take(BLOCK as u64)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(
            len.is_multiple_of(FRAME) && len <= self.remaining,
            "音声ストリームのサイズが不正です"
        );
        self.remaining -= len;
        Ok((len != 0).then(|| bytes.into()))
    }
}
