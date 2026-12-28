//! Only IDs within the invoking guild/channel are accepted. No guest URL is fetched.
use super::{Access, Data, UserError};
use crate::{
    app::turn::{cdn_url, fetch, image_media},
    policy,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use twilight_model::{id::Id, user::User, util::ImageHash};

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

    pub(super) async fn discord(&self, op: &str, args: Value) -> Result<Data> {
        if op == policy::UPLOADS {
            let mut uploads = Vec::new();
            if let Some(turn) = &self.turn {
                let include_images = args["include_images"] == true;
                let channel = self.channel.context("チャンネルがありません")?;
                let mut total = 0;
                for file in turn.attachments.iter().chain(&turn.reply_images) {
                    if !include_images && image_media(file).is_some() {
                        continue;
                    }
                    ensure!(
                        file.size <= nelfie_document::FILE_LIMIT as u64
                            && uploads.len() < nelfie_document::COUNT,
                        UserError("添付は1件4 MiB、12件までです。".into())
                    );
                    total += file.size;
                    ensure!(
                        total <= nelfie_document::TOTAL_LIMIT as u64,
                        UserError("添付の合計は8 MiBまでです。".into())
                    );
                    let url = cdn_url(channel, file)?;
                    let bytes = fetch(&self.app.0.responses.client, url)
                        .await
                        .map_err(|_| UserError("添付ファイルを取得できませんでした。".into()))?;
                    ensure!(
                        bytes.len() as u64 == file.size,
                        "Discord の添付サイズが一致しません"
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
                    uploads.push(
                        json!({"name":file.filename,"media":media,"file":id,"size":file.size}),
                    );
                }
            }
            return Ok(Data::Json(serde_json::to_string(&uploads)?));
        }
        let http = self
            .http
            .as_ref()
            .context(UserError("Discord 内で実行してください。".into()))?;
        let arg = if op == policy::MESSAGE {
            "message_id"
        } else {
            "user_id"
        };
        let id = args[arg]
            .as_str()
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n != 0)
            .context(UserError("Discord の ID を数字で指定してください。".into()))?;
        let result = if op == policy::MESSAGE {
            let channel = self.channel.context("チャンネルがありません")?;
            let message=http.message(Id::new(channel),Id::new(id)).await
                .map_err(|_|UserError("このチャンネルで投稿を取得できません。ID と履歴の閲覧権限を確認してください。".into()))?.model().await?;
            ensure!(
                message.id.get() == id
                    && message.channel_id.get() == channel
                    && message.guild_id.is_none_or(|g| g.get() == self.guild)
                    && message.webhook_id.is_none()
                    && !message
                        .flags
                        .is_some_and(|f| f
                            .contains(twilight_model::channel::message::MessageFlags::EPHEMERAL)),
                UserError("この投稿は参照できません。".into())
            );
            let member = message.member.as_ref();
            let author = self
                .profile(
                    &message.author,
                    member.and_then(|m| m.nick.as_deref()),
                    member.and_then(|m| m.avatar),
                    &args["avatar"],
                )
                .await?;
            json!({"id":message.id.to_string(),"content":message.content,"author":author})
        } else {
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

#[cfg(test)]
mod tests {
    use crate::{
        Reply,
        app::{Origin, Turn, testing::official},
    };
    use anyhow::Result;
    use axum::{
        Json, Router,
        body::Bytes,
        routing::{get, post},
    };
    use serde_json::{Value, json};
    use std::sync::Arc;

    #[tokio::test]
    #[ignore = "requires the Rust wasm32-unknown-unknown target"]
    async fn quote_passes_user_text_as_data_and_scopes_the_lookup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let origin = format!("http://{addr}");
        let (send, mut receive) = tokio::sync::mpsc::channel(1);
        let router=Router::new()
          .route("/api/v10/channels/10/messages/77",get(async || Json(json!({
              "id":"77","guild_id":"42","channel_id":"10","type":0,
              "author":{"id":"100","username":"sora","discriminator":"0","global_name":"そら"},
              "content":"#panic(123)\n雨のち晴れ","timestamp":"2026-01-01T00:00:00.000000+00:00","tts":false,
              "mention_everyone":false,"mentions":[],"mention_roles":[],"attachments":[],"embeds":[],"pinned":false
          }))))
          .route("/embed/avatars/0.png",get(async || include_bytes!("../../../web/nelfie.png").as_slice()))
          .route("/v1/operations",get(async ||Json(json!({
              "official.typst.render":{"description":"png","media":"image/png","filename":"document.png"},
              "official.typst.pdf":{"description":"pdf","media":"application/pdf","filename":"document.pdf"}
          }))))
          .route("/v1/call/official.typst.render",post(move |bytes:Bytes|{
              let send=send.clone();
              async move {send.send(bytes).await.unwrap();([("content-type","image/png")],b"\x89PNG\r\n\x1a\n".as_slice())}
          }));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let (mut app, _) = official(dir.path(), &origin, &["typst", "quote"]).await?;
        Arc::get_mut(&mut app.0).unwrap().avatar_origin = origin.parse()?;
        let commands = app.discord_commands(42);
        let (menu, source) = commands
            .iter()
            .find(|(cmd, _)| cmd.name == "Quote")
            .unwrap();
        assert_eq!(
            menu.kind,
            twilight_model::application::command::CommandType::Message
        );
        let http = twilight_http::Client::builder()
            .proxy(addr.to_string(), true)
            .ratelimiter(None)
            .build();
        let turn = Turn {
            http: Some(Arc::new(http)),
            ..Turn::default()
        };
        let origin = Origin::Discord {
            user: 2,
            channel: 10,
            can_manage: false,
            source,
            elapsed: 1,
            attachment_limit: 1 << 20,
        };
        let reply = app
            .run_turn(
                42,
                origin,
                "quote",
                [("message_id".into(), "77".into())].into(),
                Some(turn),
            )
            .await?;
        assert!(matches!(reply, Reply::Attachments(_)));
        let data = receive.try_recv()?;
        let doc = nelfie_document::Document::decode(&data).unwrap();
        assert!(!doc.source.contains("#panic"));
        let get = |name| &doc.files.iter().find(|a| a.path == name).unwrap().data;
        let text: Value = serde_json::from_slice(get("quote.json"))?;
        assert_eq!(
            text,
            json!({"username":"sora","display":"そら","content":"#panic(123)\n雨のち晴れ"})
        );
        assert!(
            !image::load_from_memory(get("avatar.png"))?
                .color()
                .has_color()
        );
        Ok(())
    }
}
