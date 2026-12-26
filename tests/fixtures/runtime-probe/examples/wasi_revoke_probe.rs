wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:wasi-revoke-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::plugin_config;
use wasip3::cli::{stderr, stdout, types::ErrorCode as CliErrorCode};
use wasip3::clocks::monotonic_clock;
use wasip3::filesystem::{
    preopens,
    types::{DescriptorFlags, ErrorCode as FilesystemErrorCode, OpenFlags, PathFlags},
};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        match plugin_config::get().await?.as_str() {
            r#"{"mode":"clock"}"# => {
                monotonic_clock::wait_for(60_000_000_000).await;
                Err(CallError::InvalidResult)
            }
            r#"{"mode":"stdio"}"# => {
                let (mut writer, reader) = wasip3::wit_stream::new::<u8>();
                let completion = stdout::write_via_stream(reader);
                if !writer.write_all(vec![1]).await.is_empty() {
                    return Err(CallError::InvalidResult);
                }
                let result = completion.await;
                drop(writer);
                if matches!(result, Err(CliErrorCode::Pipe)) {
                    Ok(())
                } else {
                    Err(CallError::InvalidResult)
                }
            }
            r#"{"mode":"stderr"}"# => {
                let (mut writer, reader) = wasip3::wit_stream::new::<u8>();
                let completion = stderr::write_via_stream(reader);
                if !writer.write_all(vec![1]).await.is_empty() {
                    return Err(CallError::InvalidResult);
                }
                let result = completion.await;
                drop(writer);
                if matches!(result, Err(CliErrorCode::Pipe)) {
                    Ok(())
                } else {
                    Err(CallError::InvalidResult)
                }
            }
            r#"{"mode":"filesystem"}"# => {
                let mut preopens = preopens::get_directories();
                let (root, _) = preopens.pop().ok_or(CallError::NotFound)?;
                let file = root
                    .open_at(
                        PathFlags::empty(),
                        "data.bin".to_owned(),
                        OpenFlags::empty(),
                        DescriptorFlags::READ,
                    )
                    .await
                    .map_err(|_| CallError::NotFound)?;
                let (stream, done) = file.read_via_stream(0);
                let result = done.await;
                drop(stream);
                if matches!(result, Err(FilesystemErrorCode::Access)) {
                    Ok(())
                } else {
                    Err(CallError::InvalidResult)
                }
            }
            _ => Err(CallError::InvalidArgument),
        }
    }
}

export!(Probe);
