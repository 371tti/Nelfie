use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::{Deserialize, Deserializer, Serialize};

use super::catalog::{Catalog, custom_owner, valid_slug};
use super::contract::Schema;

const HTTP_SEND_SCOPE: &str = "core.wasi.http.client.send";

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct Identity {
    pub(crate) id: String,
    pub(crate) version: Version,
    pub(crate) sha256: [u8; 32],
}

impl Identity {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn version(&self) -> &Version {
        &self.version
    }

    pub fn sha256(&self) -> &[u8; 32] {
        &self.sha256
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(deserialize_with = "manifest_version")]
    manifest_version: u32,
    pub(crate) plugin: PluginMetadata,
    #[serde(default, rename = "use")]
    pub(crate) uses: BTreeSet<String>,
    #[serde(default, rename = "http-origins")]
    pub(crate) http_origins: Vec<String>,
    #[serde(default)]
    pub(crate) provide: BTreeSet<String>,
    #[serde(default)]
    pub(crate) command: Option<CommandSpec>,
    #[serde(default)]
    pub(crate) tools: Vec<String>,
    #[serde(default)]
    pub(crate) custom_contracts: BTreeMap<String, CustomContract>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PluginMetadata {
    pub id: String,
    pub version: Version,
    pub name: String,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub help: Option<String>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CommandSpec {
    description: String,
    #[serde(default)]
    arguments: Vec<Argument>,
    #[serde(default)]
    groups: Vec<CommandGroup>,
    #[serde(default)]
    subcommands: Vec<Subcommand>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CommandGroup {
    name: String,
    description: String,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Subcommand {
    path: Vec<String>,
    description: String,
    #[serde(default)]
    arguments: Vec<Argument>,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Argument {
    name: String,
    description: String,
    #[serde(rename = "kind")]
    _kind: ArgumentKind,
    #[serde(deserialize_with = "required_argument")]
    required: bool,
    #[serde(default)]
    choices: Vec<CommandChoice>,
    #[serde(default)]
    autocomplete: bool,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct CommandChoice {
    name: String,
    value: ChoiceValue,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(untagged)]
enum ChoiceValue {
    Text(String),
    Integer(i64),
    Number(f64),
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
enum ArgumentKind {
    Text,
    Integer,
    Number,
    Boolean,
    User,
    Channel,
    Role,
    Attachment,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CustomContract {
    pub version: Version,
    pub request: Schema,
    pub response: Schema,
}

impl Manifest {
    pub(crate) fn parse(yaml: &str, catalog: &Catalog) -> Result<Self> {
        let manifest: Self = serde_saphyr::from_str_with_options(
            yaml,
            serde_saphyr::options! {
                merge_keys: serde_saphyr::MergeKeyPolicy::Error,
                no_schema: true,
                strict_booleans: true,
                reject_unsupported_tags: true,
                reject_tagged_field_names: true,
            },
        )?;
        ensure!(
            manifest.manifest_version == 1,
            "unsupported manifest version"
        );
        ensure!(valid_slug(&manifest.plugin.id), "invalid plugin ID");
        ensure!(!manifest.plugin.name.trim().is_empty(), "empty plugin name");

        if let Some(summary) = &manifest.plugin.summary {
            ensure!(
                !summary.trim().is_empty()
                    && !summary.contains(['\n', '\r'])
                    && summary.chars().count() <= 180,
                "invalid plugin summary"
            );
        }
        for (name, text) in [
            ("description", manifest.plugin.description.as_deref()),
            ("help", manifest.plugin.help.as_deref()),
        ] {
            if let Some(text) = text {
                ensure!(
                    !text.trim().is_empty() && text.chars().count() <= 1_800,
                    "invalid plugin {name}"
                );
            }
        }

        for pattern in &manifest.uses {
            ensure!(
                catalog.validates_use(pattern),
                "unknown use scope {pattern}"
            );
        }
        ensure!(
            manifest.http_origins.is_empty() || manifest.uses.contains(HTTP_SEND_SCOPE),
            "http-origins requires core.wasi.http.client.send"
        );
        let mut declared_origins = BTreeSet::new();
        for origin in &manifest.http_origins {
            let url = url::Url::parse(origin).context("parse declared HTTP Origin")?;
            ensure!(
                declared_origins.insert(origin),
                "duplicate HTTP Origin in manifest"
            );
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.path() == "/"
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.origin().ascii_serialization() == *origin,
                "http-origins entries must be canonical HTTP or HTTPS Origins"
            );
        }
        let dynamic_autocomplete = manifest
            .command
            .as_ref()
            .is_some_and(CommandSpec::has_autocomplete);
        catalog.required_exports(
            &manifest.provide,
            manifest.command.is_some(),
            dynamic_autocomplete,
        )?;
        for scope in &manifest.provide {
            if let Some(owner) = custom_owner(scope) {
                ensure!(
                    owner == manifest.plugin.id,
                    "custom API belongs to another plugin"
                );
                ensure!(
                    manifest.custom_contracts.contains_key(scope),
                    "missing custom API contract"
                );
            }
        }
        ensure!(
            manifest
                .custom_contracts
                .keys()
                .all(|scope| { custom_owner(scope).is_some() && manifest.provide.contains(scope) }),
            "contract without a provided custom API"
        );
        if let Some(command) = &manifest.command {
            ensure!(
                manifest.plugin.id != "plugin",
                "the plugin command root is reserved by Nelfie Core"
            );
            ensure!(
                valid_command_name(&manifest.plugin.id),
                "invalid command root"
            );
            command.check()?;
        }
        let provides_tool = manifest
            .provide
            .iter()
            .any(|scope| scope.starts_with("extension.lm.tool."));
        ensure!(
            provides_tool != manifest.tools.is_empty(),
            "tool metadata must match the provided tool API"
        );
        ensure!(
            !provides_tool
                || (manifest.provide.contains("extension.lm.tool.list")
                    && manifest.provide.contains("extension.lm.tool.invoke")),
            "LM Tool providers must provide both list and invoke"
        );
        ensure!(manifest.tools.len() <= 256, "too many LM Tools");
        let mut tools = BTreeSet::new();
        for tool in &manifest.tools {
            ensure!(
                valid_slug(tool) && tools.insert(tool),
                "invalid or duplicate tool name"
            );
        }
        Ok(manifest)
    }

    pub fn name(&self) -> &str {
        &self.plugin.name
    }

    pub fn description(&self) -> Option<&str> {
        self.plugin.description.as_deref()
    }

    pub fn summary(&self) -> Option<&str> {
        self.plugin.summary.as_deref()
    }

    pub fn help(&self) -> Option<&str> {
        self.plugin.help.as_deref()
    }

    pub fn uses(&self) -> &BTreeSet<String> {
        &self.uses
    }

    pub fn http_origins(&self) -> &[String] {
        &self.http_origins
    }

    pub fn provides(&self) -> &BTreeSet<String> {
        &self.provide
    }
}

impl CommandSpec {
    pub(crate) fn has_autocomplete(&self) -> bool {
        self.arguments
            .iter()
            .chain(
                self.subcommands
                    .iter()
                    .flat_map(|subcommand| &subcommand.arguments),
            )
            .any(|argument| argument.autocomplete)
    }

    pub(crate) fn has_dynamic_autocomplete(&self, path: &[String], name: &str) -> bool {
        let arguments = if path.is_empty() {
            &self.arguments
        } else {
            let Some(subcommand) = self.subcommands.iter().find(|item| item.path == path) else {
                return false;
            };
            &subcommand.arguments
        };
        arguments
            .iter()
            .any(|argument| argument.name == name && argument.autocomplete)
    }

    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            valid_description(&self.description),
            "invalid command description"
        );
        ensure!(
            self.arguments.is_empty() || self.subcommands.is_empty(),
            "mixed command arguments and subcommands"
        );
        check_arguments(&self.arguments)?;

        let mut group_names = BTreeSet::new();
        for group in &self.groups {
            ensure!(
                valid_command_name(&group.name) && group_names.insert(group.name.clone()),
                "invalid or duplicate command group"
            );
            ensure!(
                valid_description(&group.description),
                "invalid group description"
            );
        }
        ensure!(self.groups.len() <= 25, "too many command groups");

        let mut roots = BTreeMap::<_, BTreeSet<_>>::new();
        let mut used_groups = BTreeSet::new();
        for subcommand in &self.subcommands {
            ensure!(
                valid_description(&subcommand.description),
                "invalid subcommand description"
            );
            check_arguments(&subcommand.arguments)?;
            let (root, child) = match subcommand.path.as_slice() {
                [root] => (root, None),
                [root, child] => (root, Some(child)),
                _ => anyhow::bail!("invalid subcommand path length"),
            };
            ensure!(valid_command_name(root), "invalid subcommand name");
            ensure!(
                child.is_none_or(|name| valid_command_name(name)),
                "invalid subcommand name"
            );
            let children = roots.entry(root).or_default();
            if child.is_some() {
                used_groups.insert(root.clone());
                ensure!(
                    group_names.contains(root),
                    "missing command group description"
                );
            }
            ensure!(children.insert(child), "duplicate subcommand path");
            ensure!(
                !children.contains(&None) || children.len() == 1,
                "subcommand and group share a name"
            );
            ensure!(children.len() <= 25, "too many subcommands in a group");
        }
        ensure!(roots.len() <= 25, "too many root subcommands");
        ensure!(
            used_groups == group_names,
            "unused command group description"
        );
        Ok(())
    }

    pub(crate) fn api_definition(
        &self,
    ) -> super::execution::wit::nelfie::api::discord_types::CommandDefinition {
        use super::execution::wit::nelfie::api::discord_types::{
            ArgumentKind as ApiArgumentKind, ArgumentSpec, CommandChoice as ApiCommandChoice,
            CommandChoiceValue as ApiChoiceValue, CommandDefinition,
            CommandGroup as ApiCommandGroup, Subcommand as ApiSubcommand,
        };

        let convert_arguments = |arguments: &[Argument]| {
            arguments
                .iter()
                .map(|argument| ArgumentSpec {
                    name: argument.name.clone(),
                    description: argument.description.clone(),
                    kind: match argument._kind {
                        ArgumentKind::Text => ApiArgumentKind::Text,
                        ArgumentKind::Integer => ApiArgumentKind::Integer,
                        ArgumentKind::Number => ApiArgumentKind::Number,
                        ArgumentKind::Boolean => ApiArgumentKind::Boolean,
                        ArgumentKind::User => ApiArgumentKind::User,
                        ArgumentKind::Channel => ApiArgumentKind::Channel,
                        ArgumentKind::Role => ApiArgumentKind::Role,
                        ArgumentKind::Attachment => ApiArgumentKind::Attachment,
                    },
                    required: argument.required,
                    choices: argument
                        .choices
                        .iter()
                        .map(|choice| ApiCommandChoice {
                            name: choice.name.clone(),
                            value: match (&argument._kind, &choice.value) {
                                (ArgumentKind::Text, ChoiceValue::Text(value)) => {
                                    ApiChoiceValue::Text(value.clone())
                                }
                                (ArgumentKind::Integer, ChoiceValue::Integer(value)) => {
                                    ApiChoiceValue::Integer(*value)
                                }
                                (ArgumentKind::Number, ChoiceValue::Number(value)) => {
                                    ApiChoiceValue::Number(*value)
                                }
                                _ => unreachable!("command choices are validated"),
                            },
                        })
                        .collect(),
                    autocomplete: argument.autocomplete,
                })
                .collect()
        };

        CommandDefinition {
            description: self.description.clone(),
            arguments: convert_arguments(&self.arguments),
            groups: self
                .groups
                .iter()
                .map(|group| ApiCommandGroup {
                    name: group.name.clone(),
                    description: group.description.clone(),
                })
                .collect(),
            subcommands: self
                .subcommands
                .iter()
                .map(|subcommand| ApiSubcommand {
                    path: subcommand.path.clone(),
                    description: subcommand.description.clone(),
                    arguments: convert_arguments(&subcommand.arguments),
                })
                .collect(),
        }
    }
}

fn check_arguments(arguments: &[Argument]) -> Result<()> {
    ensure!(arguments.len() <= 25, "too many command arguments");
    let mut names = BTreeSet::new();
    let mut seen_optional = false;
    for argument in arguments {
        ensure!(
            valid_command_name(&argument.name) && names.insert(&argument.name),
            "invalid or duplicate argument name"
        );
        ensure!(
            valid_description(&argument.description),
            "invalid argument description"
        );
        ensure!(argument.choices.len() <= 25, "too many command choices");
        ensure!(
            !(argument.autocomplete && !argument.choices.is_empty()),
            "an argument cannot use both choices and autocomplete"
        );
        ensure!(
            argument.choices.iter().all(|choice| {
                (1..=100).contains(&choice.name.chars().count())
                    && match (&argument._kind, &choice.value) {
                        (ArgumentKind::Text, ChoiceValue::Text(value)) => {
                            value.chars().count() <= 100
                        }
                        (ArgumentKind::Integer, ChoiceValue::Integer(_)) => true,
                        (ArgumentKind::Number, ChoiceValue::Number(value)) => value.is_finite(),
                        _ => false,
                    }
            }),
            "invalid command choice"
        );
        ensure!(
            !argument.autocomplete
                || matches!(
                    argument._kind,
                    ArgumentKind::Text | ArgumentKind::Integer | ArgumentKind::Number
                ),
            "autocomplete only supports text, integer, and number arguments"
        );
        ensure!(
            !argument.required || !seen_optional,
            "required argument follows an optional argument"
        );
        seen_optional |= !argument.required;
    }
    Ok(())
}

pub(crate) fn valid_command_name(name: &str) -> bool {
    static NAME: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[-_'\p{L}\p{N}\p{sc=Deva}\p{sc=Thai}]{1,32}$")
            .expect("static Discord name regex")
    });
    NAME.is_match(name) && name.chars().all(|ch| !ch.is_uppercase())
}

fn valid_description(description: &str) -> bool {
    (1..=100).contains(&description.chars().count())
}

fn manifest_version<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    value
        .as_u64()
        .and_then(|version| u32::try_from(version).ok())
        .ok_or_else(|| serde::de::Error::custom("manifest_version must be an integer"))
}

fn required_argument<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde_json::Value::deserialize(deserializer)?
        .as_bool()
        .ok_or_else(|| serde::de::Error::custom("required must be a boolean"))
}
