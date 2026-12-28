// Only follow the Guild's existing provider choices. Never install a new plugin,
// switch publishers, or grant a capability while calculating an update.
use super::{App, Delivery, Guild, Installed, Values, policy};
use crate::{
    registry::{Offer, Selection},
    runtime::Manifest,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(crate) const MAX_UPDATES: usize = 8;
const MAX_ATTEMPTS: usize = 256;

#[derive(Serialize)]
pub(crate) struct Planned {
    budget: crate::resources::Budget,
    #[serde(flatten)]
    offer: Offer,
    permissions: policy::Permissions,
    providers: Values,
    aliases: Values,
    subscriptions: BTreeMap<u64, String>,
}

#[derive(Deserialize)]
pub(crate) struct Update {
    #[serde(flatten)]
    pub selection: Selection,
    pub grants: policy::Grants,
    pub providers: Values,
    pub aliases: Values,
    #[serde(default)]
    pub api_grants: Values,
    #[serde(default)]
    pub subscriptions: BTreeMap<u64, String>,
}

fn can_subscribe(manifest: &Manifest, name: &str) -> bool {
    manifest
        .commands
        .iter()
        .any(|c| c.name == name && c.uses.iter().any(|s| s == policy::MENTIONS))
}

fn bindings(old: &Installed, new: &Manifest) -> Option<Values> {
    fn family(api: &str) -> &str {
        api.rsplit_once('@').unwrap().0
    }
    let mut result = Values::new();
    for req in &new.requires {
        let target = if let Some(id) = old.saved.providers.get(&req.api) {
            id
        } else {
            let name = family(&req.api);
            let mut matches = old
                .saved
                .providers
                .iter()
                .filter(|(api, _)| family(api) == name)
                .map(|(_, id)| id);
            let id = matches.next()?;
            if matches.any(|other| other != id) {
                return None;
            }
            id
        };
        result.insert(req.api.clone(), target.clone());
    }
    Some(result)
}

type Set<'a> = BTreeMap<String, (&'a Offer, Values)>;

struct Planner<'g, 'a> {
    guild: &'g Guild,
    candidates: BTreeMap<String, Vec<&'a Offer>>,
    remaining: usize,
}

impl<'g, 'a> Planner<'g, 'a> {
    fn new(
        state: &'g Guild,
        origin: &str,
        offers: impl IntoIterator<Item = &'a Offer>,
        pinned: Option<(&str, &str)>,
    ) -> Self {
        let mut planner = Planner {
            guild: state,
            candidates: BTreeMap::new(),
            remaining: MAX_ATTEMPTS,
        };
        for offer in offers {
            let m = &offer.listing.manifest;
            let Some(old) = state.plugins.get(&m.id) else {
                continue;
            };
            if !old
                .saved
                .source
                .as_ref()
                .is_some_and(|s| s.registry == origin && s.publisher == offer.publisher)
                || !m
                    .version
                    .cmp_precedence(&old.package.manifest.version)
                    .is_gt()
                || pinned.is_some_and(|(id, digest)| id == m.id && digest != offer.listing.digest)
                || (!m.version.pre.is_empty() && pinned.is_none_or(|(id, _)| id != m.id))
            {
                continue;
            }
            planner
                .candidates
                .entry(m.id.clone())
                .or_default()
                .push(offer);
        }
        for candidates in planner.candidates.values_mut() {
            candidates.sort_by(|a, b| b.listing.manifest.version.cmp(&a.listing.manifest.version));
        }
        planner
    }

    // Resolve the first broken edge in either direction. Backtrack when a newer
    // release breaks another caller, including one that is currently disabled.
    fn conflict(&self, chosen: &Set<'_>) -> Option<String> {
        for (id, old) in &self.guild.plugins {
            let (manifest, links) = chosen
                .get(id)
                .map(|(o, links)| (&o.listing.manifest, links))
                .unwrap_or((&old.package.manifest, &old.saved.providers));
            for req in &manifest.requires {
                let Some(provider) = links.get(&req.api) else {
                    continue;
                };
                if !chosen.contains_key(id) && !chosen.contains_key(provider) {
                    continue;
                }
                let installed = &self.guild.plugins[provider];
                let next = chosen
                    .get(provider)
                    .map(|(o, _)| &o.listing.manifest)
                    .unwrap_or(&installed.package.manifest);
                if !req.accepts(next) {
                    return Some(
                        if chosen.contains_key(id) {
                            provider
                        } else {
                            id
                        }
                        .clone(),
                    );
                }
            }
        }
        None
    }

    fn resolve(&mut self, id: &str, chosen: &mut Set<'a>) -> Result<bool> {
        if chosen.contains_key(id) || chosen.len() >= MAX_UPDATES {
            return Ok(false);
        }
        let old = &self.guild.plugins[id];
        for offer in self.candidates.get(id).cloned().unwrap_or_default() {
            self.remaining = self
                .remaining
                .checked_sub(1)
                .context("更新候補が多すぎます。バージョンを指定してください。")?;
            let Some(links) = bindings(old, &offer.listing.manifest) else {
                continue;
            };
            if links
                .values()
                .any(|target| !self.guild.plugins[target].saved.enabled)
            {
                continue;
            }
            chosen.insert(id.to_owned(), (offer, links));
            match self.conflict(chosen) {
                None => return Ok(true),
                Some(other) if self.resolve(&other, chosen)? => return Ok(true),
                _ => {
                    chosen.remove(id);
                }
            }
        }
        Ok(false)
    }
}

impl App {
    // Only advertise versions that the same dependency planner can actually select.
    pub(crate) fn update_digests<'a>(
        &self,
        guild: u64,
        origin: &str,
        offers: impl IntoIterator<Item = &'a Offer>,
    ) -> Result<std::collections::HashSet<String>> {
        let state = self.guild(guild)?;
        let mut planner = Planner::new(&state, origin, offers, None);
        let mut digests = std::collections::HashSet::new();
        for id in state.plugins.keys() {
            if !planner.candidates.contains_key(id) {
                continue;
            }
            let mut chosen = Set::new();
            planner.remaining = MAX_ATTEMPTS;
            if planner.resolve(id, &mut chosen)? {
                digests.insert(chosen[id].0.listing.digest.clone());
            }
        }
        Ok(digests)
    }

    pub(crate) fn plan_updates(
        &self,
        guild: u64,
        revision: &str,
        origin: &str,
        root: &str,
        digest: Option<&str>,
        offers: &[Offer],
    ) -> Result<Vec<Planned>> {
        let state = self.guild(guild)?;
        ensure!(
            state.revision == revision,
            "構成が変更されました。再読み込みしてください。"
        );
        ensure!(state.plugins.contains_key(root), "未導入のプラグインです");
        let mut planner = Planner::new(&state, origin, offers, digest.map(|d| (root, d)));
        if !planner.candidates.contains_key(root) {
            ensure!(
                digest.is_none(),
                "指定された審査済みの更新を利用できません。"
            );
            return Ok(vec![]);
        }
        let mut chosen = Set::new();
        ensure!(
            planner.resolve(root, &mut chosen)?,
            "現在の提供元を維持できる更新の組み合わせがありません。必須 API と提供元の有効状態を確認してください。"
        );
        Ok(chosen
            .into_iter()
            .map(|(id, (offer, providers))| {
                let old = &state.plugins[&id].saved;
                let m = &offer.listing.manifest;
                let mut aliases = old.aliases.clone();
                aliases.retain(|name, _| m.commands.iter().any(|cmd| cmd.root() == name));
                let mut subscriptions = old.records.mentions.clone();
                subscriptions.retain(|_, name| can_subscribe(m, name));
                Planned {
                    budget: self.budget(m),
                    offer: offer.clone(),
                    providers,
                    aliases,
                    subscriptions,
                    permissions: policy::permissions(m),
                }
            })
            .collect())
    }

    pub(crate) fn update(
        &self,
        guild: u64,
        revision: &str,
        origin: String,
        items: Vec<(Update, Vec<u8>)>,
    ) -> Result<()> {
        ensure!(
            (1..=MAX_UPDATES).contains(&items.len()),
            "一度に更新できるのは 1〜8 件です。"
        );
        let mut prepared = BTreeMap::new();
        for (u, bytes) in items {
            let id = u.selection.id.clone();
            ensure!(!prepared.contains_key(&id), "更新対象が重複しています。");
            let plugin = self.prepare(
                &bytes,
                Delivery::Registry {
                    origin: origin.clone(),
                    selection: u.selection,
                    grants: u.grants,
                },
                u.aliases,
                u.providers,
            )?;
            prepared.insert(id, (plugin, bytes, u.api_grants, u.subscriptions));
        }
        self.edit(guild, revision, |next| {
            let mut checks = vec![];
            for (id, (mut plugin, bytes, apis, subscriptions)) in prepared {
                plugin.check_host(&self.0.host)?;
                let old = next.plugins.get(&id).context("更新対象が未導入です")?;
                ensure!(
                    plugin
                        .package
                        .manifest
                        .version
                        .cmp_precedence(&old.package.manifest.version)
                        .is_gt(),
                    "新しいバージョンを指定してください。"
                );
                plugin.upgrade_from(old, &self.0.storage, guild)?;
                for (channel, command) in &subscriptions {
                    ensure!(
                        old.saved.records.mentions.get(channel) == Some(command)
                            && can_subscribe(&plugin.package.manifest, command),
                        "購読対象が変更されました。再確認してください。"
                    );
                }
                plugin.saved.records.mentions = subscriptions;
                ensure!(
                    apis.iter()
                        .all(|(name, d)| old.saved.api_grants.get(name) == Some(d)),
                    "許可済みの任意 API だけを再承認できます。"
                );
                next.plugins.insert(id.clone(), plugin);
                checks.push((id, bytes, apis));
            }
            next.validate()?;
            for (id, bytes, apis) in checks {
                next.check_links(&id)?;
                next.check_apis(&id, &apis)?;
                let p = next.plugins.get_mut(&id).unwrap();
                p.saved.api_grants = apis;
                self.0.storage.cache(&p.saved.digest, &bytes)?;
            }
            // edit reconciles the final graph and publishes commands once, after commit.
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
