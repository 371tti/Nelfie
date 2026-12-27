#[nelfie_sdk::plugin]
mod api {
    use chrono::DateTime;
    use chrono_tz::Tz;
    use nelfie_sdk::{ApiOutput, Context};
    use std::collections::BTreeMap;

    #[derive(serde::Deserialize)]
    struct Input {
        #[serde(default)]
        timezones: Vec<Tz>,
    }

    /// 指定した各タイムゾーンの現在時刻を UTC オフセット付きで返します。省略時や空配列の場合は UTC を返します。
    #[provide(
        path = "time-tool/time@1.current-time",
        discoverable,
        result = r#"{"type":"object","additionalProperties":{"type":"string"}}"#,
        parameters = r#"{
            "type": "object",
            "properties": {
                "timezones": {
                    "type": "array",
                    "items": {"type": "string","maxLength": 64}, "maxItems": 32,
                    "description": "IANA タイムゾーン名の一覧（例 Asia/Tokyo、America/New_York）"
                }
            },
            "additionalProperties": false
        }"#
    )]
    fn now(_: &Context, input: Input) -> Result<ApiOutput, String> {
        let instant = DateTime::from_timestamp(nelfie_sdk::unix_time().as_secs() as i64, 0)
            .ok_or("現在時刻が表現可能な範囲を超えています")?;
        let mut zones = input.timezones;
        if zones.is_empty() {
            zones.push(Tz::UTC);
        }
        let times = zones
            .into_iter()
            .map(|zone| (zone.name(), instant.with_timezone(&zone).to_rfc3339()))
            .collect::<BTreeMap<_, _>>();
        nelfie_sdk::json_output(&times)
    }
}
