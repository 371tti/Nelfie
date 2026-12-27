use anyhow::{Result, bail};
use twilight_model::application::command::{
    CommandOption, CommandOptionChoice, CommandOptionChoiceValue, CommandOptionType,
    CommandOptionValue,
};

pub(super) fn choice(kind: &str, label: String, value: String) -> Result<CommandOptionChoice> {
    let value = match kind {
        "string" => CommandOptionChoiceValue::String(value),
        "integer" => CommandOptionChoiceValue::Integer(value.parse()?),
        "number" => CommandOptionChoiceValue::Number(value.parse()?),
        _ => bail!("候補を指定できない引数型です: {kind}"),
    };
    Ok(CommandOptionChoice {
        name: label,
        name_localizations: None,
        value,
    })
}

pub(super) fn arguments(command: &crate::runtime::Command) -> Vec<CommandOption> {
    let mut args = command.arguments.clone();
    args.sort_by_key(|a| !a.required);
    args.into_iter()
        .map(|a| {
            let kind = match a.kind.as_str() {
                "string" => CommandOptionType::String,
                "integer" => CommandOptionType::Integer,
                "number" => CommandOptionType::Number,
                "boolean" => CommandOptionType::Boolean,
                "user" => CommandOptionType::User,
                "channel" => CommandOptionType::Channel,
                "role" => CommandOptionType::Role,
                "mentionable" => CommandOptionType::Mentionable,
                "attachment" => CommandOptionType::Attachment,
                _ => unreachable!("validated argument kind"),
            };
            let bound = |n: serde_json::Number| match kind {
                CommandOptionType::Integer => CommandOptionValue::Integer(n.as_i64().unwrap()),
                _ => CommandOptionValue::Number(n.as_f64().unwrap()),
            };
            CommandOption {
                kind,
                name: a.name,
                description: a.description,
                required: Some(a.required),
                autocomplete: a.autocomplete.then_some(true),
                choices: (!a.choices.is_empty()).then(|| {
                    a.choices
                        .into_iter()
                        .map(|(label, value)| {
                            choice(&a.kind, label, value).expect("validated choice")
                        })
                        .collect()
                }),
                min_length: a.min_length,
                max_length: a.max_length,
                min_value: a.min.map(bound),
                max_value: a.max.map(bound),
                name_localizations: None,
                description_localizations: None,
                channel_types: None,
                file_types: None,
                options: None,
            }
        })
        .collect()
}
