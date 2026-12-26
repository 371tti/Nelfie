wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-time-tool;
        world guest {
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use chrono::{DateTime, Utc};
use chrono_tz::Tz;
use exports::nelfie::api::lm_tool_service::Guest;
use nelfie::api::{
    common::{CallError, Caller, File},
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
use nelfie_plugin_sdk::ToolInput;
use wasip3::clocks::system_clock;

nelfie_plugin_sdk::tool_value_api!(ToolValue, File);

struct Plugin;

const COUNTRY_TIMEZONES: &[(&str, &str)] = &[
    ("AE", "Asia/Dubai"),
    ("AR", "America/Argentina/Buenos_Aires"),
    ("AT", "Europe/Vienna"),
    ("AU", "Australia/Sydney"),
    ("BE", "Europe/Brussels"),
    ("BG", "Europe/Sofia"),
    ("BO", "America/La_Paz"),
    ("BR", "America/Sao_Paulo"),
    ("CA", "America/Toronto"),
    ("CH", "Europe/Zurich"),
    ("CL", "America/Santiago"),
    ("CN", "Asia/Shanghai"),
    ("CO", "America/Bogota"),
    ("CZ", "Europe/Prague"),
    ("DE", "Europe/Berlin"),
    ("DK", "Europe/Copenhagen"),
    ("EC", "America/Guayaquil"),
    ("EG", "Africa/Cairo"),
    ("ES", "Europe/Madrid"),
    ("FI", "Europe/Helsinki"),
    ("FR", "Europe/Paris"),
    ("GB", "Europe/London"),
    ("GR", "Europe/Athens"),
    ("HK", "Asia/Hong_Kong"),
    ("HU", "Europe/Budapest"),
    ("ID", "Asia/Jakarta"),
    ("IE", "Europe/Dublin"),
    ("IL", "Asia/Jerusalem"),
    ("IN", "Asia/Kolkata"),
    ("IR", "Asia/Tehran"),
    ("IT", "Europe/Rome"),
    ("JP", "Asia/Tokyo"),
    ("KR", "Asia/Seoul"),
    ("MX", "America/Mexico_City"),
    ("MY", "Asia/Kuala_Lumpur"),
    ("NG", "Africa/Lagos"),
    ("NL", "Europe/Amsterdam"),
    ("NO", "Europe/Oslo"),
    ("NZ", "Pacific/Auckland"),
    ("PE", "America/Lima"),
    ("PH", "Asia/Manila"),
    ("PK", "Asia/Karachi"),
    ("PL", "Europe/Warsaw"),
    ("PT", "Europe/Lisbon"),
    ("PY", "America/Asuncion"),
    ("QA", "Asia/Qatar"),
    ("RO", "Europe/Bucharest"),
    ("RU", "Europe/Moscow"),
    ("SA", "Asia/Riyadh"),
    ("SE", "Europe/Stockholm"),
    ("SG", "Asia/Singapore"),
    ("TH", "Asia/Bangkok"),
    ("TR", "Europe/Istanbul"),
    ("TW", "Asia/Taipei"),
    ("UA", "Europe/Kyiv"),
    ("US", "America/New_York"),
    ("UY", "America/Montevideo"),
    ("VE", "America/Caracas"),
    ("VN", "Asia/Ho_Chi_Minh"),
    ("ZA", "Africa/Johannesburg"),
];

fn tool_id(name: &str) -> ToolId {
    ToolId {
        plugin: "time-tool".to_owned(),
        name: name.to_owned(),
    }
}

fn tool(name: &str, description: &str, input_schema: serde_json::Value) -> ToolDefinition {
    ToolDefinition {
        id: tool_id(name),
        description: description.to_owned(),
        input_schema: input_schema.to_string(),
        accepts_attachments: false,
    }
}

fn input(arguments: ToolValue) -> Result<serde_json::Value, CallError> {
    let input = ToolInput::<serde_json::Value, File>::decode(arguments)
        .map_err(|_| CallError::InvalidArgument)?;
    if !input.attachments.is_empty() {
        return Err(CallError::InvalidArgument);
    }
    Ok(input.body)
}

fn current_time() -> Result<ToolValue, CallError> {
    let now = system_clock::now();
    Ok(ToolValue {
        body: serde_json::json!({
            "unix_seconds": now.seconds,
            "nanoseconds": now.nanoseconds
        })
        .to_string(),
        attachments: Vec::new(),
    })
}

fn location_time(country_code: &str) -> Result<ToolValue, CallError> {
    let timezone = COUNTRY_TIMEZONES
        .iter()
        .find(|(code, _)| *code == country_code)
        .and_then(|(_, timezone)| timezone.parse::<Tz>().ok())
        .ok_or(CallError::InvalidArgument)?;
    let now = system_clock::now();
    let utc = DateTime::<Utc>::from_timestamp(now.seconds, now.nanoseconds)
        .ok_or(CallError::InvalidResult)?;
    let local = utc.with_timezone(&timezone);
    Ok(ToolValue {
        body: serde_json::json!({
            "country_code": country_code,
            "timezone": timezone.name(),
            "local_time": local.format("%Y-%m-%d %H:%M:%S %:z").to_string()
        })
        .to_string(),
        attachments: Vec::new(),
    })
}

impl Guest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![
            tool(
                "current-time",
                "現在時刻をUnix秒とナノ秒で返します。",
                serde_json::json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            ),
            tool(
                "get-location-time",
                "対応するISO 3166-1 alpha-2国コードの代表Timezoneで現地時刻を返します。都市別のTimezone検索は行いません。",
                serde_json::json!({
                    "type": "object",
                    "properties": {
                        "country_code": {
                            "type": "string",
                            "description": "対応国の大文字ISO 3166-1 alpha-2コード（例: JP, US, FR）。"
                        },
                        "$explain": {"type": "string"}
                    },
                    "required": ["country_code"],
                    "additionalProperties": false
                }),
            ),
        ])
    }

    async fn invoke(
        _requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        _context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        if id.plugin != "time-tool" {
            return Err(CallError::NotFound);
        }
        let arguments = input(arguments)?;
        match id.name.as_str() {
            "current-time" => {
                if arguments.as_object().is_some_and(serde_json::Map::is_empty) {
                    current_time()
                } else {
                    Err(CallError::InvalidArgument)
                }
            }
            "get-location-time" => arguments
                .get("country_code")
                .and_then(serde_json::Value::as_str)
                .ok_or(CallError::InvalidArgument)
                .and_then(location_time),
            _ => Err(CallError::NotFound),
        }
    }
}

export!(Plugin);
