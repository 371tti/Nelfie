use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, ensure};
use wit_parser::{Resolve, SourceMap, WorldId, WorldItem, decoding};

const ABI_FILES: &[(&str, &str)] = &[
    (
        "common.wit",
        include_str!("../../docs/wasi-api-scopes/wit/common.wit"),
    ),
    (
        "command.wit",
        include_str!("../../docs/wasi-api-scopes/wit/command.wit"),
    ),
    (
        "discord-types.wit",
        include_str!("../../docs/wasi-api-scopes/wit/discord-types.wit"),
    ),
    (
        "discord.wit",
        include_str!("../../docs/wasi-api-scopes/wit/discord.wit"),
    ),
    (
        "dynamic.wit",
        include_str!("../../docs/wasi-api-scopes/wit/dynamic.wit"),
    ),
    (
        "lm-chat.wit",
        include_str!("../../docs/wasi-api-scopes/wit/lm-chat.wit"),
    ),
    (
        "lm-provider.wit",
        include_str!("../../docs/wasi-api-scopes/wit/lm-provider.wit"),
    ),
    (
        "lm-tool.wit",
        include_str!("../../docs/wasi-api-scopes/wit/lm-tool.wit"),
    ),
    (
        "lm-types.wit",
        include_str!("../../docs/wasi-api-scopes/wit/lm-types.wit"),
    ),
    (
        "platform.wit",
        include_str!("../../docs/wasi-api-scopes/wit/platform.wit"),
    ),
    (
        "worlds.wit",
        include_str!("../../docs/wasi-api-scopes/wit/worlds.wit"),
    ),
];

const CORE_API: &str = include_str!("../../docs/wasi-api-scopes/core-api.md");
const WASI_VERSION: &str = "0.3.0";
pub(crate) const DYNAMIC_HANDLER: &str = "nelfie:api/dynamic-handler@0.2.0";
pub(crate) const LIFECYCLE: &str = "nelfie:api/lifecycle@0.2.0";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Approval {
    Automatic,
    GuildAdmin,
    BotAdmin,
}

pub struct Catalog {
    resolve: Resolve,
    client: WorldId,
    service: WorldId,
    scopes: BTreeMap<String, Approval>,
    provided_by: BTreeMap<String, BTreeSet<String>>,
    wasi_interfaces: BTreeSet<String>,
}

impl Catalog {
    pub fn new() -> Result<Self> {
        let mut files = SourceMap::default();
        for (name, text) in ABI_FILES {
            files.push_str(name, *text);
        }
        let package = files
            .parse()
            .map_err(|(_, error)| anyhow!("invalid built-in WIT: {error:?}"))?;
        let mut resolve = Resolve::default();
        let package = resolve.push_group(package)?;
        let worlds = &resolve.packages[package].worlds;
        let client = worlds["contract-client"];
        let service = worlds["contract-service"];
        let mut scopes = BTreeMap::new();
        let mut provided_by = BTreeMap::<_, BTreeSet<_>>::new();

        let exports: BTreeSet<_> = resolve.worlds[service]
            .exports
            .values()
            .filter_map(|item| match item {
                WorldItem::Interface { id, .. } => resolve.id_of(*id),
                _ => None,
            })
            .collect();

        for item in resolve.worlds[client].imports.values() {
            let WorldItem::Interface { id, .. } = item else {
                continue;
            };
            let interface = &resolve.interfaces[*id];
            let qualified = resolve.id_of(*id).context("unnamed API interface")?;
            for function in interface.functions.values() {
                let Some(scope) = function.docs.contents.as_deref().and_then(|docs| {
                    docs.lines()
                        .find_map(|line| line.trim().strip_prefix("scope = "))
                }) else {
                    continue;
                };
                ensure!(valid_scope(scope), "invalid scope annotation {scope}");
                ensure!(
                    scopes
                        .insert(scope.to_owned(), approval_for(scope))
                        .is_none(),
                    "duplicate scope {scope}"
                );
                if scope.starts_with("extension.") {
                    let (name, version) =
                        qualified.rsplit_once('@').context("missing ABI version")?;
                    let service_name = format!("{name}-service@{version}");
                    let provider = if exports.contains(&service_name) {
                        service_name
                    } else {
                        qualified.clone()
                    };
                    ensure!(
                        exports.contains(&provider),
                        "missing provider contract for {scope}"
                    );
                    provided_by
                        .entry(provider)
                        .or_default()
                        .insert(scope.to_owned());
                }
            }
        }

        let mut wasi_interfaces = BTreeSet::from([
            "wasi:clocks/types@0.3.0".to_owned(),
            "wasi:cli/types@0.3.0".to_owned(),
        ]);
        let rows = CORE_API
            .lines()
            .skip_while(|line| *line != "## WASI")
            .skip(1);
        for row in rows.filter(|line| line.starts_with("| `")) {
            let mut cells = row.split('|').skip(1);
            let path = cells.next().context("missing WASI interface")?;
            let operations = cells.next().context("missing WASI operations")?;
            for path in strings_in_code(path) {
                let mut parts = path.split('.');
                let package = parts.next().context("missing WASI package")?;
                let interface = parts.next().context("missing WASI interface")?;
                wasi_interfaces.insert(format!("wasi:{package}/{interface}@{WASI_VERSION}"));
                for operation in strings_in_code(operations) {
                    let scope = format!("core.wasi.{path}.{operation}");
                    ensure!(valid_scope(&scope), "invalid WASI scope {scope}");
                    ensure!(
                        scopes.insert(scope.clone(), approval_for(&scope)).is_none(),
                        "duplicate WASI scope {scope}"
                    );
                }
            }
        }
        Ok(Self {
            resolve,
            client,
            service,
            scopes,
            provided_by,
            wasi_interfaces,
        })
    }

    pub fn scopes(&self) -> impl Iterator<Item = (&str, Approval)> {
        self.scopes
            .iter()
            .map(|(name, approval)| (name.as_str(), *approval))
    }

    pub fn approval(&self, scope: &str) -> Option<Approval> {
        self.scopes.get(scope).copied()
    }

    pub(crate) fn validates_use(&self, pattern: &str) -> bool {
        if let Some(prefix) = pattern.strip_suffix(".*") {
            valid_path(prefix)
                && (self
                    .scopes
                    .keys()
                    .any(|scope| scope_matches(pattern, scope))
                    || prefix == "extension.custom"
                    || prefix
                        .strip_prefix("extension.custom.")
                        .is_some_and(valid_path))
        } else {
            self.approval(pattern).is_some() || custom_owner(pattern).is_some()
        }
    }

    pub(crate) fn required_exports(
        &self,
        provides: &BTreeSet<String>,
        command: bool,
        autocomplete: bool,
    ) -> Result<BTreeSet<String>> {
        let mut exports = BTreeSet::new();
        let mut recognized = BTreeSet::new();
        for (name, scopes) in &self.provided_by {
            if !scopes.is_disjoint(provides) {
                ensure!(
                    scopes.is_subset(provides),
                    "provide the full WIT interface {name}"
                );
                exports.insert(name.to_owned());
                recognized.extend(scopes.iter().cloned());
            }
        }
        for scope in provides.difference(&recognized) {
            ensure!(
                custom_owner(scope).is_some(),
                "unknown extension scope {scope}"
            );
            exports.insert(DYNAMIC_HANDLER.to_owned());
        }
        if command {
            exports.insert("nelfie:api/command-service@0.2.0".to_owned());
        }
        if autocomplete {
            exports.insert("nelfie:api/command-autocomplete-service@0.2.0".to_owned());
        }
        Ok(exports)
    }

    pub(crate) fn check_component(
        &self,
        bytes: &[u8],
        uses: &BTreeSet<String>,
        provides: &BTreeSet<String>,
        command: bool,
        autocomplete: bool,
    ) -> Result<BTreeSet<String>> {
        let decoding::DecodedWasm::Component(actual, world) =
            decoding::decode(bytes).context("decode the Component WIT")?
        else {
            anyhow::bail!("expected an executable Component");
        };
        let expected_exports = self.required_exports(provides, command, autocomplete)?;
        let mut imports = BTreeSet::new();
        let mut exports = BTreeSet::new();
        let actual_world = &actual.worlds[world];
        for item in actual_world.imports.values() {
            let name = interface_name(&actual, item)?;
            let known = self.wasi_interfaces.contains(&name)
                || self.resolve.worlds[self.client]
                    .imports
                    .values()
                    .any(|item| {
                        interface_name(&self.resolve, item).is_ok_and(|value| value == name)
                    });
            ensure!(known, "unsupported import {name}");
            imports.insert(name);
        }
        let socket_scopes = self.socket_scopes_for(&imports);
        for scope in &socket_scopes {
            ensure!(
                uses.iter().any(|pattern| scope_matches(pattern, scope)),
                "WASI Sockets imports require declaring every operation scope; missing {scope}"
            );
        }
        for item in actual_world.exports.values() {
            let name = interface_name(&actual, item)?;
            ensure!(
                expected_exports.contains(&name) || name == LIFECYCLE,
                "undeclared export {name}"
            );
            exports.insert(name);
        }
        ensure!(
            expected_exports.is_subset(&exports),
            "missing export for provided API"
        );

        // Conform to the selected Nelfie interfaces. Standard WASI signatures
        // are additionally checked against the host linker during admission.
        let mut resolve = self.resolve.clone();
        let remap = resolve
            .merge(actual)
            .context("match the published WIT interfaces")?;
        let actual_id = remap.worlds[world.index()].context("missing Component world")?;
        let mut expected = resolve.worlds[self.client].clone();
        expected.imports.retain(|_, item| {
            interface_name(&resolve, item).is_ok_and(|name| imports.contains(&name))
        });
        for (key, item) in &resolve.worlds[actual_id].imports {
            if interface_name(&resolve, item).is_ok_and(|name| self.wasi_interfaces.contains(&name))
            {
                expected.imports.insert(key.clone(), item.clone());
            }
        }
        expected.exports = resolve.worlds[self.service]
            .exports
            .iter()
            .filter(|(_, item)| {
                interface_name(&resolve, item).is_ok_and(|name| exports.contains(&name))
            })
            .map(|(key, item)| (key.clone(), item.clone()))
            .collect();
        let world = resolve.worlds.alloc(expected);
        wit_component::targets(&resolve, world, bytes, false)
            .context("match Component import/export signatures")
            .map(|()| socket_scopes)
    }

    fn socket_scopes_for(&self, imports: &BTreeSet<String>) -> BTreeSet<String> {
        let types = imports.contains("wasi:sockets/types@0.3.0");
        let lookup = imports.contains("wasi:sockets/ip-name-lookup@0.3.0");
        self.scopes
            .keys()
            .filter(|scope| {
                (types && scope.starts_with("core.wasi.sockets.types."))
                    || (lookup && scope.starts_with("core.wasi.sockets.ip-name-lookup."))
            })
            .cloned()
            .collect()
    }
}

fn interface_name(resolve: &Resolve, item: &WorldItem) -> Result<String> {
    match item {
        WorldItem::Interface { id, .. } => resolve.id_of(*id).context("unnamed WIT interface"),
        _ => Err(anyhow!(
            "expected an interface, not a top-level function or value"
        )),
    }
}

fn strings_in_code(text: &str) -> impl Iterator<Item = &str> {
    text.split('`').skip(1).step_by(2)
}

fn approval_for(scope: &str) -> Approval {
    if matches!(
        scope,
        "core.wasi.http.client.send" | "core.discord.gateway.metrics.get"
    ) || scope.starts_with("core.wasi.sockets.")
    {
        Approval::BotAdmin
    } else if scope == "core.runtime.info.get" {
        Approval::Automatic
    } else if scope == "core.plugin.config.get"
        || scope.starts_with("core.wasi.")
        || scope.starts_with("extension.lm.provider.")
        || scope.starts_with("extension.lm.tool.")
    {
        Approval::Automatic
    } else {
        Approval::GuildAdmin
    }
}

pub(crate) fn valid_slug(s: &str) -> bool {
    let mut bytes = s.bytes();
    if !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase()) {
        return false;
    }
    let mut dash = false;
    for b in bytes {
        match b {
            b'a'..=b'z' | b'0'..=b'9' => dash = false,
            b'-' if !dash => dash = true,
            _ => return false,
        }
    }
    !dash
}

fn valid_path(s: &str) -> bool {
    s.split('.').all(valid_slug)
}

pub(crate) fn valid_scope(scope: &str) -> bool {
    matches!(scope.split('.').next(), Some("core" | "extension"))
        && scope.contains('.')
        && valid_path(scope)
}

pub(crate) fn custom_owner(scope: &str) -> Option<&str> {
    if !valid_scope(scope) {
        return None;
    }
    let (owner, _) = scope.strip_prefix("extension.custom.")?.split_once('.')?;
    Some(owner)
}

pub(crate) fn scope_matches(pattern: &str, scope: &str) -> bool {
    pattern == scope
        || pattern.strip_suffix(".*").is_some_and(|prefix| {
            scope
                .strip_prefix(prefix)
                .is_some_and(|suffix| suffix.starts_with('.'))
        })
}

pub(crate) fn approval_scope_matches(pattern: &str, scope: &str) -> bool {
    pattern == "*" || scope_matches(pattern, scope)
}

#[cfg(test)]
mod tests {
    use super::{Approval, Catalog};

    #[test]
    fn catalog_finds_scope_annotations_after_descriptive_wit_docs() {
        let catalog = Catalog::new().unwrap();
        assert_eq!(
            catalog.approval("core.discord.voice.audio.send-f32"),
            Some(Approval::GuildAdmin)
        );
        assert_eq!(
            catalog.approval("core.discord.voice.audio.receive-i16"),
            Some(Approval::GuildAdmin)
        );
    }
}
