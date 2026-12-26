wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:time-tool-consumer;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/lm-tool@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::{
    lm_tool,
    lm_types::{ToolId, ToolValue},
    plugin_config,
};
use wasip3::clocks::system_clock;

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        match plugin_config::get().await?.as_str() {
            r#"{"mode":"undeclared"}"# => {
                return match lm_tool::invoke(
                    ToolId {
                        plugin: "time-tool".to_owned(),
                        name: "current-time".to_owned(),
                    },
                    ToolValue {
                        body: "{}".to_owned(),
                        attachments: Vec::new(),
                    },
                    None,
                )
                .await
                {
                    Err(CallError::NotDeclared) => Ok(()),
                    _ => Err(CallError::InvalidResult),
                };
            }
            r#"{"mode":"allowed"}"# => {}
            _ => return Err(CallError::InvalidArgument),
        }

        let tools = lm_tool::list().await?;
        if tools.len() != 2
            || tools
                .iter()
                .any(|tool| tool.id.plugin != "time-tool" || tool.accepts_attachments)
            || !tools.iter().any(|tool| tool.id.name == "current-time")
            || !tools.iter().any(|tool| tool.id.name == "get-location-time")
        {
            return Err(CallError::InvalidResult);
        }

        let before = system_clock::now();
        let value = lm_tool::invoke(
            ToolId {
                plugin: "time-tool".to_owned(),
                name: "current-time".to_owned(),
            },
            ToolValue {
                body: "{}".to_owned(),
                attachments: Vec::new(),
            },
            None,
        )
        .await?;
        let after = system_clock::now();
        if !value.attachments.is_empty() {
            return Err(CallError::InvalidResult);
        }
        let response: serde_json::Value =
            serde_json::from_str(&value.body).map_err(|_| CallError::InvalidResult)?;
        let Some(seconds) = response["unix_seconds"].as_i64() else {
            return Err(CallError::InvalidResult);
        };
        let Some(nanoseconds) = response["nanoseconds"].as_u64() else {
            return Err(CallError::InvalidResult);
        };
        if nanoseconds >= 1_000_000_000
            || (seconds, nanoseconds as u32) < (before.seconds, before.nanoseconds)
            || (seconds, nanoseconds as u32) > (after.seconds, after.nanoseconds)
        {
            return Err(CallError::InvalidResult);
        }

        let value = lm_tool::invoke(
            ToolId {
                plugin: "time-tool".to_owned(),
                name: "get-location-time".to_owned(),
            },
            ToolValue {
                body: r#"{"country_code":"JP"}"#.to_owned(),
                attachments: Vec::new(),
            },
            None,
        )
        .await?;
        let response: serde_json::Value =
            serde_json::from_str(&value.body).map_err(|_| CallError::InvalidResult)?;
        if response["country_code"] != "JP"
            || response["timezone"] != "Asia/Tokyo"
            || !response["local_time"]
                .as_str()
                .is_some_and(|value| value.ends_with("+09:00"))
        {
            return Err(CallError::InvalidResult);
        }
        if !matches!(
            lm_tool::invoke(
                ToolId {
                    plugin: "time-tool".to_owned(),
                    name: "get-location-time".to_owned(),
                },
                ToolValue {
                    body: r#"{"country_code":"ZZ"}"#.to_owned(),
                    attachments: Vec::new(),
                },
                None,
            )
            .await,
            Err(CallError::InvalidArgument)
        ) {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

export!(Probe);
