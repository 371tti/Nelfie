//! Validate Discord images before they can enter the conversation cache.
use super::MAX_IMAGE;
use crate::services::UserError;
use anyhow::{Context, Result, bail, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageError, ImageFormat, Limits,
    codecs::{
        gif::GifDecoder, jpeg::JpegDecoder, jpeg::JpegEncoder, png::PngDecoder, webp::WebPDecoder,
    },
    metadata::Orientation,
};
use std::io::Cursor;
use tokio::sync::Semaphore;

pub(super) const MAX_DOWNLOAD: usize = 16 << 20;
static DECODERS: Semaphore = Semaphore::const_new(2);

pub(super) async fn prepare(
    media: &'static str,
    bytes: Vec<u8>,
) -> Result<(&'static str, Vec<u8>)> {
    ensure!(
        bytes.len() <= MAX_DOWNLOAD,
        UserError("画像は1枚16 MiBまでです。".into())
    );
    let permit = DECODERS.acquire().await?;
    tokio::task::spawn_blocking(move || {
        // A cancelled request must not release the slot before decoding finishes.
        let _permit = permit;
        let Some(image) = decode(media, &bytes).map_err(|error| {
            let message = match error.downcast_ref::<ImageError>() {
                Some(ImageError::Limits(_)) => {
                    "画像が大きすぎます。一辺8192px、2400万画素以内に縮小してください。"
                }
                _ => "画像の形式が一致しないか、ファイルが壊れています。",
            };
            error.context(UserError(message.into()))
        })?
        else {
            return Ok((media, bytes));
        };
        encode(image).context(UserError(
            "画像を4 MiB以内の静止画に変換できませんでした。".into(),
        ))
    })
    .await?
}

// Decode even when keeping the original. A matching signature alone would
// let a broken attachment invalidate every later request containing it.
fn decode(media: &str, bytes: &[u8]) -> Result<Option<DynamicImage>> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 << 20);
    let reader = Cursor::new(bytes);
    let (mut decoder, animated): (Box<dyn ImageDecoder + '_>, bool) = match media {
        "image/png" => {
            let png = PngDecoder::with_limits(reader, limits.clone())?;
            let animated = png.is_apng()?;
            (Box::new(png), animated)
        }
        "image/jpeg" => (Box::new(JpegDecoder::new(reader)?), false),
        "image/gif" => (Box::new(GifDecoder::new(reader)?), true),
        "image/webp" => {
            let webp = WebPDecoder::new(reader)?;
            let animated = webp.has_animation();
            (Box::new(webp), animated)
        }
        _ => bail!("unsupported image format"),
    };
    let (w, h) = decoder.dimensions();
    ensure!(w > 0 && h > 0);
    if u64::from(w) * u64::from(h) > 24_000_000 {
        return Err(ImageError::Limits(image::error::LimitError::from_kind(
            image::error::LimitErrorKind::DimensionError,
        ))
        .into());
    }
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    let convert = animated || bytes.len() > MAX_IMAGE;
    // WebP's optional EXIF reader allocates from the untrusted RIFF chunk length.
    let orientation = if convert && matches!(media, "image/jpeg" | "image/png") {
        decoder.orientation()?
    } else {
        Orientation::NoTransforms
    };
    // The decoders return just the first frame (default image for APNG).
    let mut image = DynamicImage::from_decoder(decoder)?;
    if !convert {
        return Ok(None);
    }
    if w.max(h) > 2048 {
        image = image.thumbnail(2048, 2048);
    }
    image.apply_orientation(orientation);
    Ok(Some(image))
}

fn encode(mut image: DynamicImage) -> Result<(&'static str, Vec<u8>)> {
    let alpha = image.has_alpha();
    // A noisy transparent PNG can exceed 4 MiB even after the first resize.
    // A 1000×1000 RGBA8 image fits within the budget even without compression.
    loop {
        let mut output = Vec::new();
        let media = if alpha {
            image
                .to_rgba8()
                .write_to(&mut Cursor::new(&mut output), ImageFormat::Png)?;
            "image/png"
        } else {
            JpegEncoder::new_with_quality(&mut output, 90).encode_image(&image.to_rgb8())?;
            "image/jpeg"
        };
        if output.len() <= MAX_IMAGE {
            return Ok((media, output));
        }
        ensure!(image.width().max(image.height()) > 1000);
        image = image.thumbnail(1000, 1000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{
        Frame, ImageEncoder, Rgba, RgbaImage,
        codecs::{
            gif::GifEncoder,
            png::{CompressionType, FilterType, PngEncoder},
        },
    };

    #[tokio::test]
    async fn validate_pixels_before_retaining_the_original() -> Result<()> {
        let mut png = Cursor::new(Vec::new());
        RgbaImage::new(8, 8).write_to(&mut png, ImageFormat::Png)?;
        let png = png.into_inner();
        assert!(prepare("image/png", png[..8].to_vec()).await.is_err());
        assert!(prepare("image/jpeg", png.clone()).await.is_err());
        assert_eq!(prepare("image/png", png.clone()).await?, ("image/png", png));
        Ok(())
    }

    #[tokio::test]
    async fn gif_uses_only_the_first_frame_and_limits_the_canvas() -> Result<()> {
        let first = RgbaImage::from_pixel(2, 1, Rgba([255, 0, 0, 255]));
        let mut gif = Vec::new();
        {
            let mut encoder = GifEncoder::new(&mut gif);
            encoder.encode_frame(Frame::new(first.clone()))?;
            encoder.encode_frame(Frame::new(RgbaImage::new(2, 1)))?;
        }
        let (media, bytes) = prepare("image/gif", gif.clone()).await?;
        assert_eq!(media, "image/png");
        assert_eq!(image::load_from_memory(&bytes)?.into_rgba8(), first);

        // Only the canvas dimensions change. The encoded frame is still tiny.
        gif[6..8].copy_from_slice(&6000u16.to_le_bytes());
        gif[8..10].copy_from_slice(&6000u16.to_le_bytes());
        let err = prepare("image/gif", gif).await.unwrap_err();
        assert!(err.to_string().contains("画素"));
        Ok(())
    }

    #[tokio::test]
    async fn larger_attachment_keeps_transparency_and_aspect_ratio() -> Result<()> {
        let image = RgbaImage::from_pixel(4096, 256, Rgba([0, 80, 200, 128]));
        let mut bytes = Vec::new();
        PngEncoder::new_with_quality(
            &mut bytes,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        )
        .write_image(&image, 4096, 256, image::ExtendedColorType::Rgba8)?;
        assert!(bytes.len() > MAX_IMAGE);
        let (media, bytes) = prepare("image/png", bytes).await?;
        assert_eq!(media, "image/png");
        assert!(bytes.len() <= MAX_IMAGE);
        let resized = image::load_from_memory(&bytes)?.into_rgba8();
        assert_eq!(resized.dimensions(), (2048, 128));
        assert_eq!(resized.get_pixel(0, 0)[3], 128);
        Ok(())
    }
}
