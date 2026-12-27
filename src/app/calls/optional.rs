//! Optional API grants belong to the caller and pin each provider package.
use crate::{
    app::{Guild, Installed},
    config::Values,
    policy,
    runtime::Export,
    services::{Data, UserError},
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) fn contract(name: &str, op: &Export) -> Value {
    json!({
        "name":name, "description":op.description, "parameters":op.parameters,
        "output":op.output, "result":op.result
    })
}

impl Guild {
    pub(crate) fn optional_apis(&self, caller: &str) -> BTreeMap<String, (&Installed, &Export)> {
        let mut available = BTreeMap::new();
        let source = &self.plugins[caller];
        if !source.saved.grants.contains(policy::OPTIONAL_API) {
            return available;
        }
        let excluded = self.callers(caller);
        for (id, p) in &self.plugins {
            if !p.saved.enabled || excluded.contains(id.as_str()) {
                continue;
            }
            for op in &p.package.manifest.provides {
                if op.discoverable && !source.saved.grants.contains(&op.name) {
                    available.insert(op.name.clone(), (p, op));
                }
            }
        }
        available
    }

    pub(super) fn approved_apis(&self, caller: &str) -> BTreeMap<String, (&Installed, &Export)> {
        let grants = &self.plugins[caller].saved.api_grants;
        let mut available = self.optional_apis(caller);
        available.retain(|name, (provider, _)| grants.get(name) == Some(&provider.saved.digest));
        available
    }

    pub(super) fn catalog(&self, caller: &str) -> Result<Data> {
        let items: Vec<_> = self
            .approved_apis(caller)
            .into_values()
            .map(|(_, op)| contract(&op.name, op))
            .collect();
        let text = serde_json::to_string(&items)?;
        ensure!(
            text.len() <= 16384,
            UserError("API 定義が大きすぎます。許可する操作を減らしてください。".into())
        );
        Ok(Data::Json(text))
    }

    pub(crate) fn check_apis(&self, caller: &str, grants: &Values) -> Result<()> {
        let available = self.optional_apis(caller);
        ensure!(grants.len() <= 16, "許可できる任意 API は 16 個までです");
        for (name, digest) in grants {
            ensure!(
                self.plugins[caller].saved.api_grants.get(name) == Some(digest)
                    || available
                        .get(name)
                        .is_some_and(|(p, _)| p.saved.digest == *digest),
                "利用できない、または更新された任意 API です: {name}"
            );
        }
        Ok(())
    }

    pub(crate) fn prune_apis(&mut self) {
        let versions: BTreeMap<_, _> = self
            .plugins
            .iter()
            .map(|(id, p)| (id.clone(), p.saved.digest.clone()))
            .collect();
        for p in self.plugins.values_mut() {
            p.saved.api_grants.retain(|name, digest| {
                name.split_once('/')
                    .is_some_and(|(id, _)| versions.get(id) == Some(digest))
            });
        }
    }
}
