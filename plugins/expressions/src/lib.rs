#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::{ApiOutput, AttachmentId, CommandResponse, Context};
    use serde::{Deserialize, Serialize};

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Kind {
        Emoji,
        Sticker,
    }

    #[derive(Deserialize, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Draft {
        image: String,
        kind: Kind,
        name: String,
        #[serde(default)]
        crop: bool,
    }

    /// 添付画像や他ツールの生成画像を Discord 絵文字・スタンプ用の PNG に変換します。画像がなければ先に生成。成功しても未登録です。本人が5分以内に追加ボタンを押して登録するよう伝えてください。
    #[provide(
        path = "expressions/image@1.prepare",
        discoverable,
        uses = "discord.expressions.prepare",
        output = "file",
        parameters = r#"{
            "type":"object","additionalProperties":false,"required":["image","kind","name"],
            "properties":{
                "image":{"type":"string","format":"nelfie-image"},
                "kind":{"type":"string","enum":["emoji","sticker"]},
                "name":{"type":"string","minLength":2,"maxLength":32,"description":"絵文字は英数字と _ のみ。スタンプは日本語可、30 文字まで。"},
                "crop":{"type":"boolean","description":"true は中央を正方形に切り抜く。既定は全体を残し余白を透明にする。"}
            }
        }"#
    )]
    fn prepare(ctx: &Context, draft: Draft) -> Result<ApiOutput, String> {
        ctx.call("discord.expressions.prepare", &draft)
    }

    #[derive(Deserialize)]
    struct Uploads {
        images: Vec<String>,
    }

    fn convert(
        ctx: &Context,
        kind: Kind,
        name: String,
        crop: Option<bool>,
    ) -> Result<CommandResponse, String> {
        let mut uploads: Uploads = ctx.json("discord.context", &serde_json::json!({}))?;
        let Some(image) = uploads.images.pop() else {
            return Ok(CommandResponse::Text(
                "PNG・JPEG・WebP の画像を 1 枚添付してください。".into(),
            ));
        };
        ctx.attachment(
            "discord.expressions.prepare",
            &Draft {
                image,
                kind,
                name,
                crop: crop.unwrap_or(false),
            },
        )
    }

    /// 添付画像をサーバー絵文字用の PNG にします。
    #[command(
        path = "expression emoji",
        uses = "discord.context",
        uses = "discord.expressions.prepare"
    )]
    fn emoji(
        ctx: &Context,
        #[arg("英数字と _ で 2〜32 文字", min_length = 2, max_length = 32)] name: String,
        #[arg("PNG・JPEG・WebP、4 MiB まで")] image: AttachmentId,
        #[arg("中央を切り抜く（既定は画像全体を残す）")] crop: Option<bool>,
    ) -> Result<CommandResponse, String> {
        let _ = image;
        convert(ctx, Kind::Emoji, name, crop)
    }

    /// 添付画像をサーバースタンプ用の PNG にします。
    #[command(
        path = "expression sticker",
        uses = "discord.context",
        uses = "discord.expressions.prepare"
    )]
    fn sticker(
        ctx: &Context,
        #[arg("スタンプ名、2〜30 文字", min_length = 2, max_length = 30)] name: String,
        #[arg("PNG・JPEG・WebP、4 MiB まで")] image: AttachmentId,
        #[arg("中央を切り抜く（既定は画像全体を残す）")] crop: Option<bool>,
    ) -> Result<CommandResponse, String> {
        let _ = image;
        convert(ctx, Kind::Sticker, name, crop)
    }
}
