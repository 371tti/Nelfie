wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:discord-format-provider-probe;
        world probe {
            export nelfie:api/discord-format@0.2.0;
        }
    "#,
});

use exports::nelfie::api::discord_format::{CallError, Guest};
use nelfie::api::common::{Binary, CallError as ApiCallError, File};
use nelfie::api::discord_types::Draft;

struct Probe;

impl Guest for Probe {
    async fn message(mut source: Draft) -> Result<Draft, CallError> {
        if source.attachments.len() != 1 {
            return Err(CallError::InvalidResult);
        }
        let input = source.attachments.remove(0);
        if input.name != "input.txt"
            || input.data.length != Some(5)
            || input.data.bytes.collect().await != b"input"
            || input.data.done.await.is_err()
        {
            return Err(CallError::InvalidResult);
        }

        let (mut writer, bytes) = wit_stream::new::<u8>();
        let (completion, done) = wit_future::new(|| Err(ApiCallError::Cancelled));
        wit_bindgen::spawn_local(async move {
            let written = writer.write_all(b"output".to_vec()).await.is_empty();
            drop(writer);
            let _ = completion
                .write(if written {
                    Ok(())
                } else {
                    Err(ApiCallError::Internal)
                })
                .await;
        });

        source.text.push_str("-formatted");
        source.attachments.push(File {
            name: "output.txt".to_owned(),
            data: Binary {
                mime: "text/plain".to_owned(),
                length: Some(6),
                bytes,
                done,
            },
        });
        Ok(source)
    }
}

export!(Probe);
