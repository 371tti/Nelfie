#[nelfie_sdk::plugin]
mod commands {
    use nelfie_sdk::bindings::{CommandRequest, Guest};

    /// 数値の符号を切り替えます。
    #[command]
    fn sign(#[arg("数値")] value: i64, #[arg("反転")] invert: Option<bool>) -> String {
        if invert == Some(true) {
            format!("-{value}")
        } else {
            value.to_string()
        }
    }

    /// テキストを返します。
    #[command]
    fn echo(#[arg("内容")] text: String) -> String {
        text
    }

    fn run(command: &str, arguments: &[(&str, &str)]) -> Result<String, String> {
        __Plugin::handle(CommandRequest {
            command: command.into(),
            arguments: arguments
                .iter()
                .map(|&(k, v)| (k.into(), v.into()))
                .collect(),
            settings: vec![],
            initial_response_ms: None,
            preference: None,
            message: None,
            personal: None,
            channel: None,
            can_manage: false,
            mentions_enabled: false,
        })
        .map(|response| match response {
            nelfie_sdk::CommandResponse::Text(text) => text,
            _ => panic!("expected a text response"),
        })
    }

    #[test]
    fn dispatches_by_command_and_argument_name() {
        assert_eq!(
            run("sign", &[("invert", "true"), ("value", "5")]).unwrap(),
            "-5"
        );
        assert_eq!(run("sign", &[("value", "5")]).unwrap(), "5");
        assert_eq!(run("echo", &[("text", "そら")]).unwrap(), "そら");
    }

    #[test]
    fn rejects_invalid_inputs() {
        assert!(run("sign", &[]).is_err());
        for invalid in [("invert", "maybe"), ("value", "3"), ("unknown", "3")] {
            assert!(run("sign", &[("value", "1"), invalid]).is_err());
        }
    }
}
