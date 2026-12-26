wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:platform-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/storage-kv@0.2.0;
            import nelfie:api/guild-plugins@0.2.0;
            import nelfie:api/runtime-info@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{guild_plugins, platform_types, plugin_config, runtime_info, storage_kv as kv};

nelfie_plugin_sdk::guild_plugins_api!(GuildPlugins, guild_plugins, platform_types, CallError);
nelfie_plugin_sdk::runtime_info_api!(Runtime, runtime_info, platform_types, CallError);

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        const KEY: &str = "marker";
        match plugin_config::get().await?.as_str() {
            "{}" => {
                check(kv::get(KEY.to_owned()).await?.is_none())?;
                check(!kv::delete(KEY.to_owned()).await?)?;
                for data in [Vec::new(), vec![0, 1, 2]] {
                    kv::set(KEY.to_owned(), data.clone()).await?;
                    check(kv::get(KEY.to_owned()).await? == Some(data))?;
                }
                check(matches!(
                    kv::set(KEY.to_owned(), vec![0; 65_537]).await,
                    Err(CallError::LimitExceeded)
                ))?;
                check(kv::get(KEY.to_owned()).await? == Some(vec![0, 1, 2]))?;
                let plugins = GuildPlugins::all_with_page_size(2, 1)
                    .await
                    .map_err(page_error)?;
                check(
                    plugins.len() == 2
                        && plugins[0].identity.id.as_str() == "fixture"
                        && plugins[1].identity.id.as_str() == "zulu",
                )?;
                let info = Runtime::get().await?;
                check(!info.version.is_empty() && !info.os.is_empty() && !info.arch.is_empty())?;
            }
            r#"{"phase":"read"}"# => {
                check(kv::get(KEY.to_owned()).await? == Some(vec![0, 1, 2]))?;
                check(kv::delete(KEY.to_owned()).await?)?;
                check(kv::get(KEY.to_owned()).await?.is_none())?;
                check(!kv::delete(KEY.to_owned()).await?)?;
            }
            r#"{"phase":"readonly"}"# => {
                check(kv::get(KEY.to_owned()).await?.is_none())?;
                check(matches!(
                    kv::set(KEY.to_owned(), vec![0]).await,
                    Err(CallError::PermissionDenied)
                ))?;
                check(matches!(
                    kv::delete(KEY.to_owned()).await,
                    Err(CallError::PermissionDenied)
                ))?;
                check(matches!(
                    GuildPlugins::all(5).await,
                    Err(nelfie_plugin_sdk::PageError::Fetch(
                        CallError::PermissionDenied
                    ))
                ))?;
                check(!Runtime::get().await?.version.is_empty())?;
            }
            _ => return Err(CallError::InvalidArgument),
        }
        Ok(())
    }
}

fn check(condition: bool) -> Result<(), CallError> {
    if condition {
        Ok(())
    } else {
        Err(CallError::InvalidResult)
    }
}

fn page_error(error: nelfie_plugin_sdk::PageError<CallError>) -> CallError {
    match error {
        nelfie_plugin_sdk::PageError::Fetch(error) => error,
        nelfie_plugin_sdk::PageError::CursorCycle => CallError::InvalidResult,
        nelfie_plugin_sdk::PageError::LimitExceeded => CallError::LimitExceeded,
    }
}

export!(Probe);
