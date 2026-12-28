use super::{Manifest, valid_id};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Json,
    File,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Export {
    pub name: String,
    pub description: String,
    pub implements: Option<String>,
    pub parameters: Value,
    pub output: Kind,
    pub result: Option<Value>,
    pub discoverable: bool,
    pub uses: Vec<String>,
}

pub(crate) struct Validators {
    pub input: jsonschema::Validator,
    pub result: Option<jsonschema::Validator>,
}

impl Export {
    pub(crate) fn validators(&self) -> Result<Validators> {
        fn compile(schema: &Value) -> Result<jsonschema::Validator> {
            jsonschema::options()
                .with_draft(jsonschema::Draft::Draft202012)
                .with_pattern_options(jsonschema::PatternOptions::regex())
                .build(schema)
                .map_err(|_| anyhow::anyhow!("API の JSON Schema が不正です"))
        }
        ensure!(
            self.parameters["type"] == "object"
                && (self.output == Kind::Json) == self.result.is_some(),
            "{} には object の入力定義と、JSON を返す場合は出力定義が必要です",
            self.name
        );
        Ok(Validators {
            input: compile(&self.parameters)?,
            result: self.result.as_ref().map(compile).transpose()?,
        })
    }

    fn same_contract(&self, other: &Self) -> bool {
        self.output == other.output
            && self.parameters == other.parameters
            && self.result == other.result
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub api: String,
    pub operations: BTreeMap<String, Kind>,
    pub plugin: Option<String>,
    pub version: Option<semver::VersionReq>,
}

// Only the namespace owner can establish a definition. Imports and implements
// are references, never claims on another publisher's names.
#[derive(Default)]
pub(crate) struct Definitions<'a>(HashMap<String, &'a Export>);

impl<'a> Definitions<'a> {
    fn define(&mut self, name: String, op: &'a Export) -> Result<()> {
        if let Some(original) = self.0.get(&name) {
            ensure!(
                original.same_contract(op),
                "{name} の入出力が既存の定義と異なります。API のメジャーバージョンを変更してください"
            );
        } else {
            self.0.insert(name, op);
        }
        Ok(())
    }

    pub fn register(&mut self, manifest: &'a Manifest) -> Result<()> {
        for op in &manifest.provides {
            self.define(op.name.clone(), op)?;
        }
        Ok(())
    }

    // A Guild may use local ZIPs or only have an alternate provider installed.
    // Compare all implementations of an interface without granting ownership.
    pub fn check_installed(&mut self, manifest: &'a Manifest) -> Result<()> {
        self.register(manifest)?;
        for op in &manifest.provides {
            if let Some(name) = op.implemented_name() {
                self.define(name, op)?;
            }
        }
        Ok(())
    }

    pub fn check_references(&self, manifest: &Manifest) -> Result<()> {
        for req in &manifest.requires {
            for (method, output) in &req.operations {
                let name = format!("{}.{method}", req.api);
                ensure!(
                    self.0
                        .get(name.as_str())
                        .is_some_and(|op| op.output == *output),
                    "{} の必須 API {name} が未公開か、戻り値が異なります",
                    manifest.id
                );
            }
        }
        for op in &manifest.provides {
            if let Some(name) = op.implemented_name() {
                ensure!(
                    self.0
                        .get(name.as_str())
                        .is_some_and(|original| original.same_contract(op)),
                    "{} の互換先 {name} が未公開か、入出力が異なります",
                    op.name
                );
            }
        }
        Ok(())
    }
}

pub(super) fn valid_api(api: &str) -> bool {
    let Some((namespace, rest)) = api.split_once('/') else {
        return false;
    };
    let Some((name, version)) = rest.split_once('@') else {
        return false;
    };
    valid_id(namespace)
        && valid_id(name)
        && !version.starts_with('0')
        && version.bytes().all(|b| b.is_ascii_digit())
        && version.parse::<u32>().is_ok()
}

impl Export {
    fn implemented_name(&self) -> Option<String> {
        let api = self.implements.as_ref()?;
        let (_, method) = self.name.split_once('.').unwrap();
        Some(format!("{api}.{method}"))
    }

    pub fn matches(&self, operation: &str) -> bool {
        self.name == operation
            || operation.split_once('.').is_some_and(|(api, method)| {
                self.implements.as_deref() == Some(api)
                    && self
                        .name
                        .split_once('.')
                        .is_some_and(|(_, name)| name == method)
            })
    }
}

impl Requirement {
    pub(crate) fn validate(&self, caller: &str) -> Result<()> {
        ensure!(
            valid_api(&self.api) && !self.operations.is_empty(),
            "依存 API が不正です: {}",
            self.api
        );
        ensure!(
            matches!((&self.plugin, &self.version), (None, None))
                || matches!((&self.plugin, &self.version), (Some(id), Some(_)) if valid_id(id) && id != caller),
            "提供元を固定する場合は別のプラグイン ID とバージョン条件が必要です"
        );
        for op in self.operations.keys() {
            ensure!(valid_id(op), "API 操作名が不正です: {op}");
        }
        Ok(())
    }

    pub fn accepts(&self, provider: &Manifest) -> bool {
        self.plugin.as_ref().is_none_or(|id| *id == provider.id)
            && self
                .version
                .as_ref()
                .is_none_or(|req| req.matches(&provider.version))
            && self.operations.iter().all(|(name, kind)| {
                let operation = format!("{}.{name}", self.api);
                provider
                    .provides
                    .iter()
                    .any(|op| op.matches(&operation) && op.output == *kind)
            })
    }
}

impl Manifest {
    pub fn scopes(&self) -> impl Iterator<Item = &String> {
        self.commands
            .iter()
            .flat_map(|c| &c.uses)
            .chain(self.actions.iter().flat_map(|a| &a.uses))
            .chain(self.provides.iter().flat_map(|e| &e.uses))
    }

    pub(super) fn validate_apis(&self) -> Result<()> {
        let mut apis = HashSet::new();
        let mut required = HashSet::new();
        for req in &self.requires {
            req.validate(&self.id)?;
            ensure!(
                apis.insert(&req.api),
                "依存 API が重複しています: {}",
                req.api
            );
            for op in req.operations.keys() {
                required.insert(format!("{}.{op}", req.api));
            }
        }
        let mut names = HashSet::new();
        for op in &self.provides {
            ensure!(
                op.name
                    .split_once('.')
                    .is_some_and(|(api, name)| valid_api(api)
                        && api.split_once('/').unwrap().0 == self.id
                        && valid_id(name))
                    && names.insert(op.name.clone()),
                "提供する API 操作が不正または重複しています: {}",
                op.name
            );
            ensure!(
                !op.description.trim().is_empty() && op.description.len() <= 2048,
                "{} の説明が空か長すぎます",
                op.name
            );
            op.validators()?;
            if let Some(api) = &op.implements {
                let (_, method) = op.name.split_once('.').unwrap();
                ensure!(
                    valid_api(api)
                        && !api.starts_with(&format!("{}/", self.id))
                        && names.insert(format!("{api}.{method}")),
                    "互換 API の宣言が不正または重複しています: {api}"
                );
            }
        }
        let mut used = HashSet::new();
        for (scopes, is_command) in self
            .commands
            .iter()
            .map(|c| (&c.uses, true))
            .chain(self.provides.iter().map(|op| (&op.uses, false)))
        {
            let mut unique = HashSet::new();
            for id in scopes {
                if required.contains(id) {
                    used.insert(id);
                }
                ensure!(
                    unique.insert(id)
                        && (required.contains(id)
                            || crate::services::valid_operation(id)
                            || id == crate::policy::RESPONSES
                            || matches!(
                                id.as_str(),
                                crate::policy::EXPRESSIONS
                                    | crate::policy::MESSAGE
                                    | crate::policy::PROFILE
                                    | crate::policy::EXCHANGE
                            )
                            || (is_command && id == crate::policy::UPLOADS)
                            || id == crate::policy::CHANNEL
                            || (is_command
                                && (crate::policy::builtin(id)
                                    || id == crate::policy::OPTIONAL_API))),
                    "操作 ID が不正または重複しています: {id}"
                );
            }
        }
        ensure!(
            used.len() == required.len(),
            "使用しない API 操作を依存先に指定できません"
        );
        Ok(())
    }
}
