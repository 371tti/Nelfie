//! Image bytes stay in the host. Guests select an existing scoped reference.
use super::{App, Control, revision, turn::Scope};
use crate::services::{Attachment, Data, Destination, File, UserError};
use anyhow::{Result, ensure};
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage, imageops};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    io::Cursor,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Emoji,
    Sticker,
}

pub(crate) struct Preview {
    pub kind: Kind,
    pub name: String,
    source: String,
    provider: String,
}

struct Pending {
    id: String,
    at: Instant,
    origin: (u64, u64, u64),
    preview: Preview,
    png: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Previews(parking_lot::Mutex<VecDeque<Pending>>);

const TTL: Duration = Duration::from_secs(5 * 60);

impl App {
    // Only files actually selected for the final Discord reply get a button.
    pub(crate) fn expression_controls(
        &self,
        guild: u64,
        channel: u64,
        user: u64,
        files: &mut [Attachment],
    ) -> Vec<Control> {
        let mut queue = self.0.previews.0.lock();
        let mut controls = Vec::new();
        for (index, file) in files.iter_mut().enumerate() {
            let Some(preview) = file.expression.take() else {
                continue;
            };
            while queue.len() >= 64 || queue.front().is_some_and(|p| p.at.elapsed() >= TTL) {
                queue.pop_front();
            }
            let kind = match preview.kind {
                Kind::Emoji => "絵文字",
                Kind::Sticker => "スタンプ",
            };
            let id = format!("expr:{}", revision());
            controls.push(Control {
                choices: Vec::new(),
                label: format!("{}. {kind}「{}」をサーバーに追加", index + 1, preview.name),
                custom_id: id.clone(),
            });
            queue.push_back(Pending {
                id,
                at: Instant::now(),
                origin: (guild, channel, user),
                preview: *preview,
                png: file.bytes.clone(),
            });
        }
        controls
    }

    pub(crate) fn take_expression(
        &self,
        guild: u64,
        channel: u64,
        user: u64,
        id: &str,
    ) -> Result<(Preview, Vec<u8>), &'static str> {
        let pending = {
            let mut queue = self.0.previews.0.lock();
            let index = queue
                .iter()
                .position(|p| p.id == id && p.at.elapsed() < TTL)
                .ok_or("プレビューは期限切れか使用済みです。もう一度作成してください。")?;
            if queue[index].origin != (guild, channel, user) {
                return Err("画像を依頼した本人だけが元のチャンネルで登録できます。");
            }
            queue.remove(index).unwrap()
        };
        let state = self
            .guild(guild)
            .map_err(|_| "サーバーを管理していません。")?;
        let preview = pending.preview;
        for rev in [&preview.source, &preview.provider] {
            if !state
                .plugins
                .values()
                .any(|p| p.saved.enabled && &p.revision == rev)
            {
                return Err("プラグインの設定が変更されています。もう一度作成してください。");
            }
        }
        Ok((preview, pending.png))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Draft {
    pub image: String,
    kind: Kind,
    name: String,
    crop: bool,
}

impl Draft {
    fn validate(&self) -> Result<()> {
        let name = &self.name;
        match self.kind {
            Kind::Emoji => ensure!(
                (2..=32).contains(&name.len())
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                UserError("絵文字名は半角英数字と _ で 2〜32 文字にしてください。".into())
            ),
            Kind::Sticker => ensure!(
                twilight_validate::sticker::name(name).is_ok()
                    && name.trim() == name
                    && !name.chars().any(char::is_control),
                UserError("スタンプ名は前後の空白や改行を除いて 2〜30 文字にしてください。".into())
            ),
        }
        Ok(())
    }
}

impl App {
    pub(super) async fn prepare_expression(
        &self,
        scope: &Scope,
        provider: &str,
        draft: Draft,
        destination: Destination,
        files: &Arc<Semaphore>,
    ) -> Result<Data> {
        draft.validate()?;
        let Destination::Attachment(limit) = destination else {
            anyhow::bail!("画像は添付ファイルとしてのみ利用できます")
        };
        let acquire = |s: &Arc<Semaphore>| {
            s.clone().try_acquire_owned().map_err(|_| {
                UserError("画像の変換が混み合っています。少し待って再実行してください。".into())
            })
        };
        let slots = [acquire(&self.0.conversions)?, acquire(files)?];
        let source = self.0.images.source(scope, &draft.image)?;
        let preview = Preview {
            kind: draft.kind,
            name: draft.name,
            source: scope.revision.clone(),
            provider: provider.to_owned(),
        };
        // Keep both permits while the blocking task runs, even on cancellation.
        tokio::task::spawn_blocking(move || {
            let bytes = render(&source, draft.kind, draft.crop).map_err(|_| UserError(
                "画像を変換できません。PNG・JPEG・WebP で、各辺 8192 px 以下、合計 1600 万画素以内にしてください。".into()
            ))?;
            let (filename, max) = match draft.kind {
                Kind::Emoji => ("emoji.png", 256 << 10),
                Kind::Sticker => ("sticker.png", 512 << 10),
            };
            ensure!(bytes.len() <= limit.min(max), UserError("変換結果が添付サイズの上限を超えました。".into()));
            Ok(Data::File(File::Attachment(Attachment {
                redraw: None, controls: vec![],
                caption: Some("プレビューです。サーバーに追加するには、依頼した本人が 5 分以内にボタンを押してください。".into()),
                expression: Some(Box::new(preview)),
                filename: filename.into(),
                media: "image/png".into(),
                bytes,
                _slots: slots,
            })))
        }).await?
    }
}

fn render(source: &[u8], kind: Kind, crop: bool) -> Result<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(source)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 << 20);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    ensure!(
        w > 0
            && h > 0
            && u64::from(w) * u64::from(h) <= 16_000_000
            && decoder.total_bytes() <= 64 << 20
    );
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    let side = match kind {
        Kind::Emoji => 128,
        Kind::Sticker => 320,
    };
    if crop {
        // Crop *before* resampling to bound work even on very thin panoramas.
        let d = w.min(h);
        image = image.crop_imm((image.width() - d) / 2, (image.height() - d) / 2, d, d);
    }
    let fit = image
        .resize(side, side, imageops::FilterType::Lanczos3)
        .into_rgba8();
    let mut canvas = RgbaImage::new(side, side);
    imageops::replace(
        &mut canvas,
        &fit,
        ((side - fit.width()) / 2).into(),
        ((side - fit.height()) / 2).into(),
    );
    let mut png = Cursor::new(Vec::new());
    canvas.write_to(&mut png, ImageFormat::Png)?;
    Ok(png.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn center_crop_uses_the_center_pixels_and_rejects_invalid_input() -> Result<()> {
        let mut source = RgbaImage::from_pixel(30, 10, image::Rgba([255, 0, 0, 255]));
        for (x, _, p) in source.enumerate_pixels_mut() {
            if (10..20).contains(&x) {
                *p = image::Rgba([0, 255, 0, 255]);
            }
        }
        let mut png = Cursor::new(Vec::new());
        source.write_to(&mut png, ImageFormat::Png)?;
        let cropped =
            image::load_from_memory(&render(png.get_ref(), Kind::Emoji, true)?)?.into_rgba8();
        assert_eq!(cropped.dimensions(), (128, 128));
        assert!(cropped.pixels().all(|p| p.0 == [0, 255, 0, 255]));
        assert!(render(&png.get_ref()[..16], Kind::Emoji, true).is_err());
        Ok(())
    }
}
