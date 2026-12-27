// Links are local to a Guild and point at an explicitly approved installation.
// Removing a provider clears the link, even if the same ID is installed again.
use super::{App, Guild, Installed, revision};
use crate::runtime::Requirement;
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};

impl Guild {
    pub(super) fn callers<'a>(&'a self, id: &'a str) -> BTreeSet<&'a str> {
        // A caller of this plugin cannot also be one of its providers.
        let mut excluded = BTreeSet::from([id]);
        loop {
            let before = excluded.len();
            for (name, p) in &self.plugins {
                if p.saved
                    .providers
                    .values()
                    .any(|target| excluded.contains(target.as_str()))
                {
                    excluded.insert(name.as_str());
                }
            }
            if excluded.len() == before {
                break;
            }
        }
        excluded
    }

    // A new approval or an explicit restart requires all targets to be live.
    // Shape and version compatibility are checked once for the entire graph below.
    pub(super) fn check_links(&self, id: &str) -> Result<()> {
        let caller = &self.plugins[id];
        ensure!(
            caller.saved.providers.len() == caller.package.manifest.requires.len(),
            "すべての提供元を選択してください"
        );
        for target in caller.saved.providers.values() {
            ensure!(
                self.plugins.get(target).is_some_and(|p| p.saved.enabled),
                "先に {target} を導入して有効化してください"
            );
        }
        Ok(())
    }

    // Visit providers before their callers, including disabled installations so
    // that a latent cycle or incompatible upgrade cannot be saved.
    pub(super) fn reconcile(&mut self, previous: Option<&Guild>) -> Result<bool> {
        let mut waiting = BTreeMap::<String, usize>::new();
        let mut dependents = BTreeMap::<String, Vec<String>>::new();
        let mut ready = vec![];
        for (id, plugin) in &self.plugins {
            let manifest = &plugin.package.manifest;
            let links = &plugin.saved.providers;
            if plugin.saved.enabled {
                ensure!(
                    links.len() == manifest.requires.len(),
                    "{id} の提供元が未設定です"
                );
            }
            for (api, target) in links {
                let req = manifest
                    .requires
                    .iter()
                    .find(|r| r.api == *api)
                    .context("未宣言の連携先です")?;
                let provider = self.plugins.get(target).context("提供元が見つかりません")?;
                ensure!(
                    req.accepts(&provider.package.manifest),
                    "{target} は {id} が必要とする {api} の操作・型またはバージョン条件を満たしません"
                );
                dependents
                    .entry(target.clone())
                    .or_default()
                    .push(id.clone());
            }
            if links.is_empty() {
                ready.push(id.clone());
            }
            waiting.insert(id.clone(), links.len());
        }
        let mut changed = BTreeSet::new();
        let mut stopped = false;
        while let Some(id) = ready.pop() {
            waiting.remove(&id);
            let plugin = &self.plugins[&id];
            let targets = &plugin.saved.providers;
            let lost = targets
                .values()
                .find(|p| plugin.saved.enabled && !self.plugins[*p].saved.enabled)
                .cloned();
            let invalidate = targets.values().any(|p| changed.contains(p));
            let plugin = self.plugins.get_mut(&id).unwrap();
            if let Some(target) = lost {
                plugin.stop_for(&target);
                stopped = true;
            } else if invalidate {
                plugin.revision = revision();
            }
            if previous.is_some_and(|old| {
                old.plugins
                    .get(&id)
                    .is_none_or(|p| p.revision != plugin.revision)
            }) {
                changed.insert(id.clone());
            }
            for caller in dependents.get(&id).into_iter().flatten() {
                let count = waiting.get_mut(caller).unwrap();
                *count -= 1;
                if *count == 0 {
                    ready.push(caller.clone());
                }
            }
        }
        ensure!(
            waiting.is_empty(),
            "依存関係が循環しています。提供元を変更してください"
        );
        Ok(stopped)
    }
}

impl Installed {
    pub(super) fn stop_for(&mut self, target: &str) {
        self.saved.enabled = false;
        self.saved.stopped_by = Some(target.into());
        self.saved.pending.clear();
        self.revision = revision();
    }
}

impl App {
    pub(crate) fn excluded_providers(&self, guild: u64, id: &str) -> Result<BTreeSet<String>> {
        Ok(self
            .guild(guild)?
            .callers(id)
            .into_iter()
            .map(str::to_owned)
            .collect())
    }

    pub fn candidates(
        &self,
        guild: u64,
        id: &str,
        requires: &[Requirement],
    ) -> Result<BTreeMap<String, Vec<String>>> {
        let state = self.guild(guild)?;
        let excluded = state.callers(id);
        Ok(requires
            .iter()
            .map(|req| {
                let ids = state
                    .plugins
                    .iter()
                    .filter(|(name, p)| {
                        !excluded.contains(name.as_str())
                            && p.saved.enabled
                            && req.accepts(&p.package.manifest)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                (req.api.clone(), ids)
            })
            .collect())
    }
}
