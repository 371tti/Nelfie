use super::{
    App, Client, Component, Interaction, InteractionResponse, InteractionResponseData,
    InteractionResponseType, MessageFlags, button_row, notice,
};
use crate::{app::expressions::Kind, services::Attachment};
use anyhow::Result;
use base64::{Engine, engine::general_purpose::STANDARD};
use twilight_model::{channel::message::AllowedMentions, guild::Permissions, id::Id};

pub(super) fn buttons(
    app: &App,
    guild: u64,
    channel: u64,
    user: u64,
    files: &mut [Attachment],
) -> Vec<Component> {
    let mut rows = Vec::new();
    for file in &mut *files {
        if !file.controls.is_empty() {
            rows.extend(super::redraw::rows(std::mem::take(&mut file.controls)));
        }
    }
    let mut controls = app.expression_controls(guild, channel, user, files);
    while !controls.is_empty() {
        rows.extend(button_row(
            controls.drain(..controls.len().min(5)).collect(),
        ));
    }
    rows
}

fn allowed(permissions: Option<Permissions>) -> bool {
    permissions.is_some_and(|p| {
        p.intersects(Permissions::CREATE_GUILD_EXPRESSIONS | Permissions::ADMINISTRATOR)
    })
}

async fn upload(
    http: &Client,
    guild: u64,
    kind: Kind,
    name: &str,
    png: Vec<u8>,
) -> Result<&'static str> {
    match kind {
        Kind::Emoji => {
            let data = format!("data:image/png;base64,{}", STANDARD.encode(png));
            http.create_emoji(Id::new(guild), name, &data).await?;
            Ok("絵文字")
        }
        Kind::Sticker => {
            use futures_util::TryStreamExt;
            use reqwest::{
                header::CONTENT_TYPE,
                multipart::{Form, Part},
            };
            use twilight_http::{request::Request, routing::Route};

            // Twilight 0.18 cannot set the file part's MIME type. Only encode
            // the form here; Twilight still handles authentication and limits.
            let mut body = Vec::with_capacity(png.len() + 1024);
            let file = Part::bytes(png)
                .file_name("sticker.png")
                .mime_str("image/png")?;
            let form = Form::new()
                .text("name", name.to_owned())
                .text("description", "")
                .text("tags", name.to_owned())
                .part("file", file);
            let content_type =
                format!("multipart/form-data; boundary={}", form.boundary()).parse()?;
            let mut stream = form.into_stream();
            while let Some(chunk) = stream.try_next().await? {
                body.extend_from_slice(&chunk);
            }
            let request = Request::builder(&Route::CreateGuildSticker { guild_id: guild })
                .body(body)
                .headers([(CONTENT_TYPE, content_type)].into_iter())
                .build()?;
            http.request::<twilight_model::channel::message::Sticker>(request)
                .await?;
            Ok("スタンプ")
        }
    }
}

fn upload_error(error: &anyhow::Error) -> String {
    use twilight_http::{api_error::ApiError, error::ErrorType};

    const UNKNOWN: &str =
        "登録結果を確認できませんでした。再試行する前にサーバーの一覧を確認してください。";
    let Some(ErrorType::Response {
        status,
        error,
        body,
    }) = error
        .downcast_ref::<twilight_http::Error>()
        .map(twilight_http::Error::kind)
    else {
        return UNKNOWN.into();
    };
    let code = match error {
        ApiError::General(e) => Some(e.code),
        _ => None,
    };
    let reason = match (status.get(), code) {
        (_, Some(30008)) => {
            "このサーバーの絵文字枠がいっぱいです。空きを作ってから、もう一度プレビューを作成してください。"
        }
        (_, Some(30039)) => {
            "このサーバーのスタンプ枠がいっぱいです。空きを作ってから、もう一度プレビューを作成してください。"
        }
        (_, Some(400001)) => "このサーバーでは Discord がファイルのアップロードを制限しています。",
        (413, _) | (_, Some(40005 | 50045)) => "画像が Discord のサイズ上限を超えています。",
        (_, Some(50046)) => {
            "Discord が登録用の PNG を読み取れませんでした。別の画像で試してください。"
        }
        (_, Some(50035)) => {
            // Only report known fields. Discord's raw validation messages may echo input.
            let details = serde_json::from_slice::<serde_json::Value>(body).ok();
            let fields = details.as_ref().and_then(|v| v.get("errors"));
            let invalid = |key: &str| fields.is_some_and(|v| v.get(key).is_some());
            if invalid("name") {
                "Discord で使用できない名前です。別の名前で作成してください。"
            } else if invalid("file") || invalid("image") {
                "Discord が画像を受け付けませんでした。別の画像で試してください。"
            } else if invalid("tags") {
                "スタンプの検索タグが無効です。別のスタンプ名で作成してください。"
            } else {
                "Discord が登録データの形式を受け付けませんでした。"
            }
        }
        (403, _) | (_, Some(50013)) => "Bot の「エクスプレッションを作成」権限を確認してください。",
        (429, _) => "Discord の利用上限です。時間を置いて作り直してください。",
        (400, _) => "Discord が登録を拒否しました。管理者に下のエラーコードをお知らせください。",
        _ => UNKNOWN,
    };
    let status = status.get();
    match code {
        Some(code) => format!("{reason}\nDiscord {code}（HTTP {status}）"),
        None => format!("{reason}\nHTTP {status}"),
    }
}

pub(super) async fn confirm(
    app: &App,
    http: &Client,
    interaction: &Interaction,
    guild: u64,
    user: u64,
    id: &str,
) -> Result<()> {
    let client = http.interaction(interaction.application_id);
    client
        .create_response(
            interaction.id,
            &interaction.token,
            &InteractionResponse {
                kind: InteractionResponseType::DeferredChannelMessageWithSource,
                data: Some(InteractionResponseData {
                    flags: Some(MessageFlags::EPHEMERAL),
                    ..Default::default()
                }),
            },
        )
        .await?;

    let result = if !allowed(interaction.member.as_ref().and_then(|m| m.permissions)) {
        Err("登録にはサーバーの「エクスプレッションを作成」権限が必要です。")
    } else if !allowed(interaction.app_permissions) {
        Err("Bot に「エクスプレッションを作成」権限を付与してください。")
    } else if let Some(channel) = &interaction.channel {
        app.take_expression(guild, channel.id.get(), user, id)
    } else {
        Err("操作したチャンネルを確認できません。")
    };
    let embed = match result {
        Err(reason) => notice::error(reason),
        Ok((preview, png)) => {
            let name = &preview.name;
            match upload(http, guild, preview.kind, name, png).await {
                Ok(kind) => notice::card(
                    "登録しました",
                    format!("サーバーに{kind}「{name}」を追加しました。"),
                )
                .build(),
                Err(error) => {
                    let reason = upload_error(&error);
                    eprintln!(
                        "Guild {guild} の {:?} 登録に失敗しました。{reason}",
                        preview.kind
                    );
                    notice::error(reason)
                }
            }
        }
    };
    client
        .update_response(&interaction.token)
        .allowed_mentions(Some(&AllowedMentions::default()))
        .embeds(Some(&[embed]))
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, extract::Multipart, http::StatusCode, routing::post};
    use image::{ImageFormat, RgbaImage};
    use std::io::Cursor;

    fn png(side: u32) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        RgbaImage::from_pixel(side, side, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut out, ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    async fn mock(router: Router) -> Result<Client> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let client = Client::builder()
            .proxy(listener.local_addr()?.to_string(), true)
            .ratelimiter(None)
            .build();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Ok(client)
    }

    #[tokio::test]
    async fn uploads_only_the_preview_bytes_using_the_discord_file_formats() -> Result<()> {
        const NAME: &str = "白い全身タイツマン";
        let router = Router::new()
            .route(
                "/api/v10/guilds/42/emojis",
                post(async |Json(body): Json<serde_json::Value>| {
                    assert_eq!(body["name"], "ok_cat");
                    assert_eq!(
                        body["image"],
                        format!("data:image/png;base64,{}", STANDARD.encode(png(128)))
                    );
                    StatusCode::CREATED
                }),
            )
            .route(
                "/api/v10/guilds/42/stickers",
                post(async |mut form: Multipart| {
                    let mut fields = std::collections::BTreeMap::new();
                    while let Some(part) = form.next_field().await.unwrap() {
                        let key = part.name().unwrap().to_owned();
                        if key == "file" {
                            assert_eq!(part.file_name(), Some("sticker.png"));
                            assert_eq!(part.content_type(), Some("image/png"));
                        }
                        assert!(fields.insert(key, part.bytes().await.unwrap()).is_none());
                    }
                    assert_eq!(fields["name"], NAME);
                    assert_eq!(fields["description"], "");
                    assert_eq!(fields["tags"], NAME);
                    assert_eq!(fields["file"], png(320));
                    StatusCode::CREATED
                }),
            );
        let client = mock(router).await?;
        upload(&client, 42, Kind::Emoji, "ok_cat", png(128)).await?;
        upload(&client, 42, Kind::Sticker, NAME, png(320)).await?;
        Ok(())
    }

    #[tokio::test]
    async fn distinguishes_discord_rejections_with_the_same_http_status() -> Result<()> {
        let router = Router::new().route(
            "/api/v10/guilds/{code}/{resource}",
            post(async |axum::extract::Path((code, resource)): axum::extract::Path<(u64,String)>| {
                let field = if resource == "stickers" { "file" } else { "name" };
                let response = serde_json::json!({
                    "code": code,
                    "message": "untrusted input",
                    "errors": { (field): { "_errors": [{"code":"INVALID", "message":"untrusted input"}] } }
                });
                (StatusCode::BAD_REQUEST, Json(response))
            }),
        );
        let client = mock(router).await?;
        for (code, kind, hint) in [
            (30008, Kind::Emoji, "絵文字枠"),
            (30039, Kind::Sticker, "スタンプ枠"),
            (50046, Kind::Sticker, "PNG"),
            (50035, Kind::Emoji, "名前"),
            (50035, Kind::Sticker, "画像"),
            (55555, Kind::Sticker, "管理者"),
        ] {
            let err = upload(&client, code, kind, "ok_cat", png(128))
                .await
                .unwrap_err();
            let message = upload_error(&err);
            assert!(message.contains(hint), "{message}");
            assert!(message.contains(&code.to_string()), "{message}");
            assert!(!message.contains("untrusted input"));
        }
        Ok(())
    }
}
