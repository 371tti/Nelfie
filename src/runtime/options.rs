use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Number;
use twilight_model::application::command::CommandOptionValue;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Argument {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub required: bool,
    #[serde(default)]
    pub autocomplete: bool,
    #[serde(default)]
    pub choices: Vec<(String, String)>,
    pub min: Option<Number>,
    pub max: Option<Number>,
    pub min_length: Option<u16>,
    pub max_length: Option<u16>,
}

impl Argument {
    pub fn validate_definition(&self) -> Result<()> {
        let numeric = matches!(self.kind.as_str(), "integer" | "number");
        let string = self.kind == "string";
        ensure!(
            numeric
                || string
                || matches!(
                    self.kind.as_str(),
                    "boolean" | "user" | "channel" | "role" | "mentionable" | "attachment"
                ),
            "未対応の引数型: {}",
            self.kind
        );
        ensure!(
            numeric || (self.min.is_none() && self.max.is_none()),
            "数値以外には範囲を指定できません"
        );
        for bound in self.min.iter().chain(&self.max) {
            self.number(&bound.to_string())?;
        }
        if let (Some(min), Some(max)) = (&self.min, &self.max) {
            ensure!(min.as_f64() <= max.as_f64(), "最小値が最大値を超えています");
        }
        ensure!(
            string || (self.min_length.is_none() && self.max_length.is_none()),
            "文字列以外には長さを指定できません"
        );
        let max = self.max_length.unwrap_or(6000);
        ensure!(
            (1..=6000).contains(&max) && self.min_length.unwrap_or(0) <= max,
            "文字数の範囲が不正です"
        );
        if self.autocomplete || !self.choices.is_empty() {
            ensure!(numeric || string, "この型には候補を指定できません");
            ensure!(
                !self.autocomplete || self.choices.is_empty(),
                "候補と自動補完は併用できません"
            );
            ensure!(self.choices.len() <= 25, "候補は25件までです");
            for (label, value) in &self.choices {
                ensure!(
                    !label.trim().is_empty() && label.chars().count() <= 100,
                    "候補名は1〜100文字です"
                );
                self.validate_choice(value)?;
            }
        }
        Ok(())
    }

    fn number(&self, value: &str) -> Result<f64> {
        let n = if self.kind == "integer" {
            value.parse::<i64>()? as f64
        } else {
            value.parse::<f64>()?
        };
        ensure!(
            CommandOptionValue::NUMBER_RANGE.contains(&n),
            "数値がDiscordの範囲外です"
        );
        Ok(n)
    }

    pub fn validate_choice(&self, value: &str) -> Result<()> {
        if self.kind == "string" {
            ensure!(
                (1..=100).contains(&value.chars().count()),
                "候補値は1〜100文字です"
            );
        }
        self.validate_input(value)
    }

    pub fn validate_value(&self, value: &str) -> Result<()> {
        self.validate_input(value)?;
        if !self.choices.is_empty() {
            let matched = self
                .choices
                .iter()
                .any(|(_, choice)| match self.kind.as_str() {
                    "integer" | "number" => {
                        self.number(choice).unwrap() == self.number(value).unwrap()
                    }
                    _ => choice == value,
                });
            ensure!(matched, "候補にない値です");
        }
        Ok(())
    }

    fn validate_input(&self, value: &str) -> Result<()> {
        match self.kind.as_str() {
            "string" => {
                let range = usize::from(self.min_length.unwrap_or(0))
                    ..=usize::from(self.max_length.unwrap_or(6000));
                ensure!(range.contains(&value.chars().count()), "文字数が範囲外です");
            }
            "integer" | "number" => {
                let n = self.number(value)?;
                ensure!(
                    self.min
                        .as_ref()
                        .is_none_or(|min| n >= min.as_f64().unwrap())
                        && self
                            .max
                            .as_ref()
                            .is_none_or(|max| n <= max.as_f64().unwrap()),
                    "数値が範囲外です"
                );
            }
            "boolean" => {
                value.parse::<bool>()?;
            }
            "user" | "channel" | "role" | "mentionable" | "attachment" => {
                value.parse::<std::num::NonZeroU64>()?;
            }
            _ => bail!("未対応の引数型: {}", self.kind),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_choices_compare_as_numbers_and_obey_bounds() {
        let mut arg = Argument {
            kind: "number".into(),
            min: Some((-1).into()),
            max: Some(2.into()),
            choices: vec![("低".into(), "-1.0".into())],
            ..Default::default()
        };
        arg.validate_definition().unwrap();
        arg.validate_value("-1").unwrap();
        assert!(arg.validate_value("1").is_err());
        arg.min = Some(0.into());
        assert!(arg.validate_definition().is_err());
    }

    #[test]
    fn autocomplete_limits_suggestions_but_allows_free_input() {
        let mut arg = Argument {
            kind: "string".into(),
            autocomplete: true,
            min_length: Some(2),
            ..Default::default()
        };
        arg.validate_definition().unwrap();
        assert!(arg.validate_choice("字").is_err());
        let input = "字".repeat(101);
        assert!(arg.validate_choice(&input).is_err());
        arg.validate_value(&input).unwrap();
        arg.choices.push(("候補".into(), "固定".into()));
        assert!(arg.validate_definition().is_err());
    }
}
