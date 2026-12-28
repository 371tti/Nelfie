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
    let controls = app.expression_controls(guild, channel, user, files);
    if controls.is_empty() {
        vec![]
    } else {
        button_row(controls)
    }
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
    png: &[u8],
) -> Result<&'static str, twilight_http::Error> {
    match kind {
        Kind::Emoji => {
            let data = format!("data:image/png;base64,{}", STANDARD.encode(png));
            http.create_emoji(Id::new(guild), name, &data)
                .await
                .map(|_| "絵文字")
        }
        Kind::Sticker => {
            use twilight_http::{
                request::{Form, Request},
                routing::Route,
            };
            // Twilight 0.18's sticker helper sends a text field with no filename.
            let form = Form::new()
                .part(b"name", name.as_bytes())
                .part(b"description", b"")
                .part(b"tags", name.as_bytes())
                .file_part(b"file", b"sticker.png", png);
            let request = Request::builder(&Route::CreateGuildSticker { guild_id: guild })
                .form(form)
                .build()?;
            http.request::<twilight_model::channel::message::Sticker>(request)
                .await
                .map(|_| "スタンプ")
        }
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
            match upload(http, guild, preview.kind, name, &png).await {
                Ok(kind) => notice::card(
                    "登録しました",
                    format!("サーバーに{kind}「{name}」を追加しました。"),
                )
                .build(),
                Err(error) => {
                    use twilight_http::error::ErrorType;
                    let text = match error.kind() {
                        ErrorType::Response { status, .. } if status.get() == 400 => {
                            "Discord が登録を拒否しました。空き枠と名前を確認してから作り直してください。"
                        }
                        ErrorType::Response { status, .. } if status.get() == 403 => {
                            "Bot のエクスプレッション作成権限を確認してください。"
                        }
                        ErrorType::Response { status, .. } if status.get() == 429 => {
                            "Discord の利用上限です。時間を置いて作り直してください。"
                        }
                        _ => {
                            "登録結果を確認できませんでした。再試行する前にサーバーの一覧を確認してください。"
                        }
                    };
                    notice::error(text)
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
    use axum::{Json, Router, body::Bytes, http::StatusCode, routing::post};

    #[tokio::test]
    async fn uploads_only_the_preview_bytes_using_the_discord_file_formats() -> Result<()> {
        let router =
            Router::new()
                .route(
                    "/api/v10/guilds/42/emojis",
                    post(async |Json(body): Json<serde_json::Value>| {
                        assert_eq!(body["name"], "ok_cat");
                        assert_eq!(body["image"], "data:image/png;base64,AAEC");
                        StatusCode::CREATED
                    }),
                )
                .route(
                    "/api/v10/guilds/42/stickers",
                    post(async |body: Bytes| {
                        let form = String::from_utf8(body.to_vec()).unwrap();
                        assert!(form.contains(
                            "name=\"file\"; filename=\"sticker.png\"\r\n\r\n\0\x01\x02\r\n"
                        ));
                        assert!(form.contains("name=\"name\"\r\n\r\nねこ\r\n"));
                        StatusCode::CREATED
                    }),
                );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let client = Client::builder()
            .proxy(listener.local_addr()?.to_string(), true)
            .ratelimiter(None)
            .build();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        upload(&client, 42, Kind::Emoji, "ok_cat", &[0, 1, 2]).await?;
        upload(&client, 42, Kind::Sticker, "ねこ", &[0, 1, 2]).await?;
        server.abort();
        Ok(())
    }
}
