#[nelfie_sdk::plugin]
mod fixture {
    use nelfie_sdk::{ApiOutput, Context, bindings::Guest, json_output};
    use serde_json::{Value, json};

    #[derive(serde::Deserialize)]
    struct Input {
        number: i64,
    }

    /// Double an integer.
    #[provide(
        path = "nelfie-sdk/math@1.double-number",
        discoverable,
        result = r#"{"type":"integer"}"#,
        parameters = r#"{"type":"object","properties":{"number":{"type":"integer"}},"required":["number"],"additionalProperties":false}"#,
        uses = "example"
    )]
    fn double(_: &Context, input: Input) -> Result<ApiOutput, String> {
        json_output(&(input.number * 2))
    }

    /// Read a file.
    #[provide(path = "nelfie-sdk/math@1.read", output = "file")]
    fn read(_: &Context, _: Value) -> Result<ApiOutput, String> {
        Err("missing file".into())
    }

    #[test]
    fn discoverable_apis_use_provider_dispatch_without_slash_commands() {
        let manifest: Value = serde_json::from_str(&__Plugin::manifest()).unwrap();
        assert_eq!(manifest["commands"], json!([]));
        let apis = &manifest["provides"];
        let name = "nelfie-sdk/math@1.double-number";
        assert_eq!(apis[0]["name"], name);
        assert_eq!(apis[0]["uses"], json!(["example"]));
        assert_eq!(apis[0]["output"], "json");
        assert_eq!(apis[0]["description"], "Double an integer.");
        assert_eq!(apis[0]["parameters"]["required"], json!(["number"]));
        assert_eq!(apis[1]["name"], "nelfie-sdk/math@1.read");
        assert_eq!(apis[1]["output"], "file");
        assert_eq!(
            apis[1]["parameters"],
            json!({
                "type": "object", "properties": {}, "additionalProperties": false
            })
        );
        let result = __Plugin::provide(name.into(), r#"{"number":21}"#.into(), vec![]).unwrap();
        assert!(matches!(result, ApiOutput::Json(data) if data == "42"));
        assert!(__Plugin::provide(name.into(), "{}".into(), vec![]).is_err());
    }
}
