//! Only IDs within the invoking guild/channel are accepted. No guest URL is fetched.
use super::{Access, Data, UserError};
use crate::{
    app::turn::{cdn_url, fetch, image_media},
    policy,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use twilight_model::{channel::Attachment, id::Id, user::User, util::ImageHash};

fn avatar_path(guild: u64, user: &User, local: Option<ImageHash>) -> String {
    if let Some(hash) = local {
        format!(
            "guilds/{guild}/users/{}/avatars/{hash}.png?size=512",
            user.id
        )
    } else if let Some(hash) = user.avatar {
        format!("avatars/{}/{hash}.png?size=512", user.id)
    } else {
        let index = if user.discriminator == 0 {
            (user.id.get() >> 22) % 6
        } else {
            u64::from(user.discriminator) % 5
        };
        format!("embed/avatars/{index}.png")
    }
}

fn monochrome(bytes: Vec<u8>) -> Result<Vec<u8>> {
    use image::{ImageFormat, ImageReader, Limits};
    use std::io::Cursor;
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(16 << 20);
    decoder.limits(limits);
    let mut png = Cursor::new(Vec::new());
    decoder
        .decode()?
        .grayscale()
        .write_to(&mut png, ImageFormat::Png)?;
    Ok(png.into_inner())
}

async fn fetch_message(
    http: &twilight_http::Client,
    guild: u64,
    channel: u64,
    id: u64,
) -> Result<twilight_model::channel::Message> {
    use twilight_model::channel::message::MessageFlags;
    let message = http
        .message(Id::new(channel), Id::new(id))
        .await
        .map_err(|_| {
            UserError(
                "このチャンネルで投稿を取得できません。ID と履歴の閲覧権限を確認してください。"
                    .into(),
            )
        })?
        .model()
        .await?;
    ensure!(
        message.id.get() == id
            && message.channel_id.get() == channel
            && message.guild_id.is_none_or(|g| g.get() == guild)
            && message.webhook_id.is_none()
            && !message
                .flags
                .is_some_and(|f| f.contains(MessageFlags::EPHEMERAL)),
        UserError("この投稿は参照できません。".into())
    );
    Ok(message)
}

impl Access {
    async fn profile(
        &self,
        user: &User,
        nick: Option<&str>,
        local: Option<ImageHash>,
        format: &Value,
    ) -> Result<Value> {
        let avatar = match format.as_str().unwrap_or("none") {
            "none" => None,
            mode @ ("color" | "grayscale") => {
                let url = self
                    .app
                    .0
                    .avatar_origin
                    .join(&avatar_path(self.guild, user, local))?;
                let mut bytes = fetch(&self.app.0.responses.client, url)
                    .await
                    .map_err(|_| UserError("Discord アイコンを取得できませんでした。".into()))?;
                ensure!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"), "Invalid avatar");
                if mode == "grayscale" {
                    bytes = tokio::task::spawn_blocking(move || monochrome(bytes)).await??;
                }
                Some(
                    self.put_file("avatar.png".into(), "image/png".into(), bytes)
                        .map_err(UserError)?,
                )
            }
            _ => anyhow::bail!("Invalid avatar format"),
        };
        Ok(json!({"id":user.id.to_string(),"username":user.name,
            "display":nick.or(user.global_name.as_deref()).unwrap_or(&user.name),"avatar":avatar}))
    }

    async fn upload(
        &self,
        channel: u64,
        file: &Attachment,
        count: usize,
        total: u64,
    ) -> Result<Value> {
        ensure!(
            file.size <= nelfie_document::FILE_LIMIT as u64 && count < nelfie_document::COUNT,
            UserError("添付は1件4 MiB、12件までです。".into())
        );
        ensure!(
            total + file.size <= nelfie_document::TOTAL_LIMIT as u64,
            UserError("添付の合計は8 MiBまでです。".into())
        );
        let url = cdn_url(channel, file)?;
        let bytes = fetch(&self.app.0.responses.client, url)
            .await
            .map_err(|_| UserError("添付ファイルを取得できませんでした。".into()))?;
        ensure!(
            bytes.len() as u64 == file.size,
            UserError("Discord の添付サイズが一致しません。".into())
        );
        let media = file
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream")
            .split(';')
            .next()
            .unwrap()
            .trim();
        let id = self
            .put_file(file.filename.clone(), media.into(), bytes)
            .map_err(UserError)?;
        Ok(json!({"name":file.filename,"media":media,"file":id,"size":file.size}))
    }

    async fn uploads(&self, args: &Value) -> Result<Data> {
        let include_images = args["include_images"] == true;
        let report = args["report_omissions"] == true;
        let mut files = Vec::new();
        let mut omitted = Vec::new();
        if let Some(turn) = &self.turn {
            let channel = self.channel.context("チャンネルがありません")?;
            let mut total = 0;
            for file in turn.attachments.iter().chain(&turn.reply_images) {
                if !include_images {
                    if image_media(file).is_some() {
                        continue;
                    }
                    if file
                        .content_type
                        .as_deref()
                        .is_some_and(|s| s.to_ascii_lowercase().starts_with("image/"))
                    {
                        if report {
                            omitted.push("対応していない画像形式です。".to_owned());
                        }
                        continue;
                    }
                }
                match self.upload(channel, file, files.len(), total).await {
                    Ok(upload) => {
                        total += file.size;
                        files.push(upload);
                    }
                    // A document render requires every input. Chat can still use the
                    // other attachments, provided it reports the missing files.
                    Err(error) if report => omitted.push(error.downcast::<UserError>()?.0),
                    Err(error) => return Err(error),
                }
            }
        }
        let result = if report {
            json!({"files":files,"omitted":omitted})
        } else {
            Value::Array(files)
        };
        Ok(Data::Json(result.to_string()))
    }

    pub(super) async fn discord(&self, op: &str, args: Value) -> Result<Data> {
        if op == policy::UPLOADS {
            return self.uploads(&args).await;
        }
        let http = self
            .http
            .as_ref()
            .context(UserError("Discord 内で実行してください。".into()))?;
        let parse = |v: &Value| {
            v.as_str()
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n != 0)
                .context(UserError("Discord の ID を数字で指定してください。".into()))
        };
        let result = if op == policy::MESSAGE {
            let batch = args.get("message_ids");
            let mut ids = if let Some(value) = batch {
                let list = value
                    .as_array()
                    .filter(|v| (1..=6).contains(&v.len()))
                    .context(UserError("投稿は1〜6件を選択してください。".into()))?;
                ensure!(
                    !self
                        .batch_read
                        .swap(true, std::sync::atomic::Ordering::Relaxed),
                    UserError("投稿の一括取得は1回までです。".into())
                );
                list.iter().map(parse).collect::<Result<Vec<_>>>()?
            } else {
                vec![parse(&args["message_id"])?]
            };
            ids.sort_unstable();
            ensure!(
                !ids.windows(2).any(|pair| pair[0] == pair[1]),
                UserError("同じ投稿を複数回指定できません。".into())
            );
            let channel = self.channel.context("チャンネルがありません")?;
            use futures_util::{StreamExt, TryStreamExt, stream};
            let messages: Vec<_> = stream::iter(ids)
                .map(|id| fetch_message(http, self.guild, channel, id))
                .buffered(3)
                .try_collect()
                .await?;
            let mut authors = std::collections::BTreeMap::new();
            let mut posts = Vec::new();
            for message in messages {
                let member = message.member.as_ref();
                let author = match authors.entry(message.author.id) {
                    std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::btree_map::Entry::Vacant(e) => e.insert(
                        self.profile(
                            &message.author,
                            member.and_then(|m| m.nick.as_deref()),
                            member.and_then(|m| m.avatar),
                            &args["avatar"],
                        )
                        .await?,
                    ),
                };
                posts.push(
                    json!({"id":message.id.to_string(),"content":message.content,"author":author}),
                );
            }
            if batch.is_some() {
                Value::Array(posts)
            } else {
                posts.pop().unwrap()
            }
        } else {
            let id = parse(&args["user_id"])?;
            let member = http
                .guild_member(Id::new(self.guild), Id::new(id))
                .await
                .map_err(|_| UserError("このサーバーでメンバーを取得できません。".into()))?
                .model()
                .await?;
            ensure!(
                member.user.id.get() == id,
                "Discord のメンバーが一致しません"
            );
            self.profile(
                &member.user,
                member.nick.as_deref(),
                member.avatar,
                &args["avatar"],
            )
            .await?
        };
        Ok(Data::Json(result.to_string()))
    }
}
