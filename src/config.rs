use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_yaml_ng::Value;
use std::collections::BTreeMap;

pub type Values = BTreeMap<String, String>;

#[derive(Clone, Default)]
pub struct Schema {
    fields: Vec<Definition>,
    pub groups: BTreeMap<String, String>,
}

#[derive(Debug)]
pub(crate) struct SettingKey(pub String);

impl std::fmt::Display for SettingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone)]
struct Definition {
    field: Field,
    pattern: Option<Regex>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Field {
    pub key: String,
    pub kind: String,
    pub description: String,
    pub required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    pub value: String,
    pub configured: bool,
}

fn number(value: &str) -> Result<f64> {
    value
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite())
        .context("有限の数値を指定してください")
}

impl Definition {
    fn parse(key: String, value: &Value, annotations: Values) -> Result<Self> {
        let mut field = Field {
            key,
            ..Default::default()
        };
        (field.kind, field.value) = match value {
            Value::String(s) => ("string".into(), s.clone()),
            Value::Bool(b) => ("boolean".into(), b.to_string()),
            Value::Number(n) if n.is_i64() || n.is_u64() => ("integer".into(), n.to_string()),
            Value::Number(n) => ("number".into(), n.to_string()),
            _ => bail!("文字列、数値、真偽値のみ指定できます"),
        };
        let mut pattern = None;
        for (name, text) in annotations {
            match name.as_str() {
                "description" if !text.is_empty() => field.description = text,
                "required" if text.is_empty() => field.required = true,
                "secret" if text.is_empty() && field.value.is_empty() => {
                    field.kind = "secret".into()
                }
                "pattern"
                    if !text.is_empty() && matches!(field.kind.as_str(), "string" | "secret") =>
                {
                    pattern = Some(Regex::new(&text)?);
                    field.pattern = Some(text);
                }
                "min" if matches!(field.kind.as_str(), "integer" | "number") => {
                    field.min = Some(number(&text)?)
                }
                "max" if matches!(field.kind.as_str(), "integer" | "number") => {
                    field.max = Some(number(&text)?)
                }
                _ => bail!("@{name} の指定が不正です"),
            }
        }
        if let (Some(min), Some(max)) = (field.min, field.max) {
            ensure!(min <= max, "@min が @max を超えています");
        }
        let def = Self { field, pattern };
        if !def.field.value.is_empty() {
            def.check(&def.field.value)?;
        }
        Ok(def)
    }

    fn check(&self, value: &str) -> Result<()> {
        let f = &self.field;
        if value.is_empty() {
            ensure!(!f.required, "必須項目です");
        } else if matches!(f.kind.as_str(), "number" | "integer") {
            if f.kind == "integer" {
                ensure!(
                    value.parse::<i64>().is_ok() || value.parse::<u64>().is_ok(),
                    "整数を指定してください"
                );
            }
            let n = number(value)?;
            ensure!(
                f.min.is_none_or(|min| n >= min) && f.max.is_none_or(|max| n <= max),
                "許容範囲外です"
            );
        } else if f.kind == "boolean" {
            ensure!(
                matches!(value, "true" | "false"),
                "真偽値を指定してください"
            );
        } else if let Some(pattern) = &self.pattern {
            ensure!(pattern.is_match(value), "形式が一致しません");
        }
        Ok(())
    }
}

// Match one block-style YAML entry per line to the decoded tree in document order.
// Unsupported syntax must not shift a secret annotation onto a different field.
struct Entry<'a> {
    key: Option<&'a str>,
    annotations: Values,
}

fn entries(yaml: &str) -> Result<Vec<Entry<'_>>> {
    let mut entries = Vec::new();
    let mut annotations = Values::new();
    let mapping = Regex::new(r"^([a-zA-Z0-9_-]+):(?:\s|$)")?;
    for line in yaml.lines().map(str::trim) {
        if let Some(comment) = line.strip_prefix('#') {
            if let Some(annotation) = comment.trim_start().strip_prefix('@') {
                let (name, arg) = annotation
                    .split_once(char::is_whitespace)
                    .unwrap_or((annotation, ""));
                ensure!(
                    annotations.insert(name.into(), arg.trim().into()).is_none(),
                    "@{name} が重複しています"
                );
            }
            continue;
        }
        if line.is_empty() {
            continue;
        }
        let item = line
            .strip_prefix("- ")
            .or_else(|| (line == "-").then_some(""));
        let body = item.unwrap_or(line);
        let key = mapping.captures(body).map(|c| c.get(1).unwrap().as_str());
        ensure!(
            key.is_some() || item.is_some(),
            "ブロック形式の YAML を指定してください"
        );
        let raw = key.map_or(body, |k| body[k.len() + 1..].trim_start());
        ensure!(
            !raw.starts_with(['|', '>', '&', '*', '!', '[', '{']),
            "未対応の YAML 形式です"
        );
        entries.push(Entry {
            key,
            annotations: std::mem::take(&mut annotations),
        });
    }
    ensure!(annotations.is_empty(), "設定項目がない注釈です");
    Ok(entries)
}

impl Schema {
    pub fn parse(yaml: &str) -> Result<Self> {
        let mut entries = entries(yaml)?.into_iter();
        let tree: Value = serde_yaml_ng::from_str(yaml)?;
        ensure!(tree.is_mapping(), "設定のルートはマップで指定してください");
        let mut schema = Self::default();
        schema.visit("", &tree, &mut entries)?;
        ensure!(entries.next().is_none(), "設定行が対応しません");
        Ok(schema)
    }

    fn visit<'a>(
        &mut self,
        path: &str,
        node: &Value,
        entries: &mut impl Iterator<Item = Entry<'a>>,
    ) -> Result<()> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}.")
        };
        match node {
            Value::Mapping(map) => {
                for (key, value) in map {
                    let key = key.as_str().context("設定名は文字列で指定してください")?;
                    let mut entry = entries.next().context("設定行がありません")?;
                    ensure!(entry.key == Some(key), "設定行が一致しません: {key}");
                    let name = format!("{prefix}{key}");
                    if value.is_mapping() || value.is_sequence() {
                        if let Some(title) = entry.annotations.remove("description") {
                            ensure!(!title.is_empty(), "グループの説明が空です: {name}");
                            self.groups.insert(name.clone(), title);
                        }
                        ensure!(
                            entry.annotations.is_empty(),
                            "グループには @description のみ指定できます: {name}"
                        );
                        self.visit(&name, value, entries)?;
                    } else {
                        self.fields.push(
                            Definition::parse(name.clone(), value, entry.annotations)
                                .context(name)?,
                        );
                    }
                }
            }
            Value::Sequence(list) => {
                for (i, value) in list.iter().enumerate() {
                    let name = format!("{prefix}{i}");
                    if value.is_mapping() {
                        self.visit(&name, value, entries)?;
                    } else {
                        let entry = entries.next().context("リストの設定行がありません")?;
                        ensure!(entry.key.is_none(), "リスト項目が一致しません");
                        self.fields.push(
                            Definition::parse(name.clone(), value, entry.annotations)
                                .context(name)?,
                        );
                    }
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub fn defaults(&self) -> Values {
        self.fields
            .iter()
            .filter(|d| d.field.kind != "secret")
            .map(|d| (d.field.key.clone(), d.field.value.clone()))
            .collect()
    }

    pub fn fields(&self, values: &Values) -> Vec<Field> {
        self.fields
            .iter()
            .map(|d| {
                let mut f = d.field.clone();
                let value = values.get(&f.key);
                f.configured = value.is_some_and(|v| !v.is_empty());
                if f.kind != "secret" {
                    f.value = value.cloned().unwrap_or_default();
                }
                f
            })
            .collect()
    }

    pub fn apply(&self, current: &Values, patch: Values) -> Result<Values> {
        let mut next = current.clone();
        for (key, value) in patch {
            self.known(&key)?;
            if value.is_empty() {
                next.remove(&key);
            } else {
                next.insert(key, value);
            }
        }
        self.restore_empty_strings(&mut next);
        self.validate(&next)?;
        Ok(next)
    }

    // An explicitly cleared string is still a defined setting for the guest.
    // Older saves omitted empty keys. Do not reapply a nonempty default or
    // populate secret keys, for which absence means the credential was removed.
    pub(crate) fn restore_empty_strings(&self, values: &mut Values) {
        for def in &self.fields {
            let field = &def.field;
            if field.kind == "string" && !field.required {
                values.entry(field.key.clone()).or_default();
            }
        }
    }

    fn known(&self, key: &str) -> Result<()> {
        ensure!(
            self.fields.iter().any(|d| d.field.key == key),
            "未知の設定項目です: {key}"
        );
        Ok(())
    }

    pub fn validate(&self, values: &Values) -> Result<()> {
        for key in values.keys() {
            self.known(key)?;
        }
        for d in &self.fields {
            let key = &d.field.key;
            d.check(values.get(key).map_or("", String::as_str))
                .with_context(|| SettingKey(key.clone()))?;
        }
        Ok(())
    }

    pub fn guest(&self, values: &Values) -> Values {
        self.fields
            .iter()
            .filter(|d| d.field.kind != "secret")
            .filter_map(|d| values.get_key_value(&d.field.key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(key: &str, value: &str) -> Values {
        Values::from([(key.into(), value.into())])
    }

    #[test]
    fn clearing_a_public_string_keeps_it_readable_without_restoring_its_default() -> Result<()> {
        let schema = Schema::parse("note: example\n# @secret\ntoken: ''")?;
        let next = schema.apply(&schema.defaults(), patch("note", ""))?;
        assert_eq!(schema.guest(&next), patch("note", ""));
        assert!(!next.contains_key("token"));
        Ok(())
    }

    #[test]
    fn nested_secrets_are_redacted_and_only_explicitly_replaced() -> Result<()> {
        let schema = Schema::parse(
            r#"
services:
  - name: primary
    # @secret
    # @required
    token: ""
  - name: secondary
    # @secret
    token: ""
"#,
        )?;
        let defaults = schema.defaults();
        assert!(schema.validate(&defaults).is_err());
        let first = schema.apply(&defaults, patch("services.0.token", "sensitive"))?;
        let both = schema.apply(&first, patch("services.1.token", "sensitive2"))?;
        assert_eq!(schema.guest(&both), defaults);
        let fields = schema.fields(&both);
        assert!(fields[1].configured && fields[3].configured);
        assert!(!serde_json::to_string(&fields)?.contains("sensitive"));
        assert_eq!(schema.apply(&both, patch("services.1.token", ""))?, first);
        assert!(schema.apply(&both, patch("services.0.token", "")).is_err());
        Ok(())
    }

    #[test]
    fn rejects_invalid_definitions() {
        for yaml in [
            "# @secret\nkey: delivered",
            "# @pattern [\nkey: abc",
            "# @pattern ^abc$\nkey: wrong",
            "# @min 2\nkey: 1",
            "# @max 1\nkey: true",
            "# @required\n# @required\nkey: x",
            "# @secrett\nkey: ''",
            "key: x\n# @secret",
            "key: ''\nkey: other",
        ] {
            assert!(Schema::parse(yaml).is_err(), "{yaml}");
        }
    }

    #[test]
    fn validates_each_changed_value() -> Result<()> {
        let schema = Schema::parse(
            "# @min 1\n# @max 3\nn: 2\nflags:\n  - true\n# @pattern ^[a-z]+$\ns: abc",
        )?;
        for (key, value) in [
            ("n", "NaN"),
            ("n", "1.5"),
            ("n", "0"),
            ("n", "4"),
            ("flags.0", "1"),
            ("s", "abc!"),
            ("unknown", ""),
        ] {
            assert!(schema.apply(&schema.defaults(), patch(key, value)).is_err());
        }
        Ok(())
    }
}
