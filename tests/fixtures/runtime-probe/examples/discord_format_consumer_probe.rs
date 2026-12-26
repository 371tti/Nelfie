wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-format-consumer-probe;
        world probe {
            import nelfie:api/discord-format@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::common::{Binary, File};
use nelfie::api::discord_format;
use nelfie::api::discord_types::{Button, Draft, Embed, MentionPolicy};

nelfie_plugin_sdk::draft_api!(MessageDraft, Draft, Embed, File, Button, MentionPolicy);

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let (mut writer, bytes) = wit_stream::new::<u8>();
        let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
        wit_bindgen::spawn_local(async move {
            let written = writer.write_all(b"input".to_vec()).await.is_empty();
            drop(writer);
            let _ = completion
                .write(if written {
                    Ok(())
                } else {
                    Err(CallError::Internal)
                })
                .await;
        });

        let mut result = discord_format::message(
            MessageDraft::new("source")
                .attachments([File {
                    name: "input.txt".to_owned(),
                    data: Binary {
                        mime: "text/plain".to_owned(),
                        length: Some(5),
                        bytes,
                        done,
                    },
                }])
                .build(),
        )
        .await?;
        if result.text != "source-formatted" || result.attachments.len() != 1 {
            return Err(CallError::InvalidResult);
        }
        let file = result.attachments.remove(0);
        if file.name != "output.txt"
            || file.data.mime != "text/plain"
            || file.data.length != Some(6)
            || file.data.bytes.collect().await != b"output"
            || file.data.done.await.is_err()
        {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
