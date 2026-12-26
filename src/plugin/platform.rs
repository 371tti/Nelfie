use std::ops::Bound::{Excluded, Included, Unbounded};

use anyhow::{Result, ensure};
use semver::Version;

use super::super::database::{Change, hex};
use super::{AccessError, Administrator, CallContext, Identity, InstanceId, Registry};
use crate::plugin::execution::{
    plugin_id,
    wit::nelfie::api::platform_types::{PluginInfo, PluginPage},
};

const CONFIG: &str = "core.plugin.config.get";
const KV_GET: &str = "core.storage.kv.get";
const KV_SET: &str = "core.storage.kv.set";
const KV_COMPARE_EXCHANGE: &str = "core.storage.kv.compare-exchange";
const KV_DELETE: &str = "core.storage.kv.delete";
const PLUGIN_LIST: &str = "core.bot-control.guild.plugin.list";
const MAX_VALUE: usize = 64 * 1024;
const MAX_KV_BYTES: usize = 1024 * 1024;
const MAX_KV_ENTRIES: usize = 1024;
const MAX_KEY_BYTES: usize = 256;
const MAX_PAGE: u16 = 100;

impl Registry {
    pub fn set_config(
        &self,
        admin: Administrator,
        id: &InstanceId,
        value: &serde_json::Value,
    ) -> Result<()> {
        ensure!(value.is_object(), "plugin config must be a JSON object");
        self.manage(admin, id)?;
        let body = serde_json::to_string(value)?;
        ensure!(
            body.len() <= MAX_VALUE,
            "plugin config exceeds the size limit"
        );
        self.db.apply(&[Change::Put {
            key: config_key(id),
            value: body.into_bytes(),
        }])?;
        Ok(())
    }

    pub(in crate::plugin) fn config(&self, context: &CallContext) -> Result<String, AccessError> {
        let id = self.platform_id(context, CONFIG)?;
        let Some(config) = self
            .db
            .get(&config_key(&id))
            .map_err(|_| AccessError::Internal)?
        else {
            return Ok("{}".to_owned());
        };
        let config = String::from_utf8(config).map_err(|_| AccessError::Internal)?;
        if !serde_json::from_str::<serde_json::Value>(&config).is_ok_and(|value| value.is_object())
        {
            return Err(AccessError::Internal);
        }
        Ok(config)
    }

    pub(in crate::plugin) fn kv_get(
        &self,
        context: &CallContext,
        key: &str,
    ) -> Result<Option<Vec<u8>>, AccessError> {
        let id = self.platform_id(context, KV_GET)?;
        check_key(key)?;
        self.db
            .get(&kv_key(&id, key))
            .map_err(|_| AccessError::Internal)
    }

    pub(in crate::plugin) fn kv_set(
        &self,
        context: &CallContext,
        key: &str,
        value: &[u8],
    ) -> Result<(), AccessError> {
        let id = self.platform_id(context, KV_SET)?;
        check_key(key)?;
        if value.len() > MAX_VALUE {
            return Err(AccessError::Limit);
        }
        let key_bytes = kv_key(&id, key);
        let prefix = kv_prefix(&id);
        let mut other_bytes = 0usize;
        let mut other_entries = 0usize;
        for (stored_key, stored_value) in self
            .db
            .scan_prefix(&prefix)
            .map_err(|_| AccessError::Internal)?
        {
            if stored_key != key_bytes {
                let key_len = stored_key
                    .strip_prefix(prefix.as_slice())
                    .map_or(0, |suffix| suffix.len() / 2);
                other_bytes = other_bytes
                    .saturating_add(key_len)
                    .saturating_add(stored_value.len());
                other_entries += 1;
            }
        }
        if other_entries >= MAX_KV_ENTRIES
            || other_bytes
                .saturating_add(key.len())
                .saturating_add(value.len())
                > MAX_KV_BYTES
        {
            return Err(AccessError::Limit);
        }
        self.db
            .apply(&[Change::Put {
                key: key_bytes,
                value: value.to_vec(),
            }])
            .map_err(|_| AccessError::Internal)?;
        Ok(())
    }

    pub(in crate::plugin) fn kv_compare_exchange(
        &self,
        context: &CallContext,
        key: &str,
        expected: Option<&[u8]>,
        replacement: Option<&[u8]>,
    ) -> Result<bool, AccessError> {
        let id = self.platform_id(context, KV_COMPARE_EXCHANGE)?;
        check_key(key)?;
        if expected.is_some_and(|value| value.len() > MAX_VALUE)
            || replacement.is_some_and(|value| value.len() > MAX_VALUE)
        {
            return Err(AccessError::Limit);
        }

        let stored_key = kv_key(&id, key);
        let current = self
            .db
            .get(&stored_key)
            .map_err(|_| AccessError::Internal)?;
        if current.as_deref() != expected {
            return Ok(false);
        }

        if let Some(value) = replacement {
            let prefix = kv_prefix(&id);
            let mut other_bytes = 0usize;
            let mut other_entries = 0usize;
            for (other_key, other_value) in self
                .db
                .scan_prefix(&prefix)
                .map_err(|_| AccessError::Internal)?
            {
                if other_key != stored_key {
                    let key_len = other_key
                        .strip_prefix(prefix.as_slice())
                        .map_or(0, |suffix| suffix.len() / 2);
                    other_bytes = other_bytes
                        .saturating_add(key_len)
                        .saturating_add(other_value.len());
                    other_entries += 1;
                }
            }
            if (current.is_none() && other_entries >= MAX_KV_ENTRIES)
                || other_bytes
                    .saturating_add(key.len())
                    .saturating_add(value.len())
                    > MAX_KV_BYTES
            {
                return Err(AccessError::Limit);
            }
            self.db
                .apply(&[Change::Put {
                    key: stored_key,
                    value: value.to_vec(),
                }])
                .map_err(|_| AccessError::Internal)?;
        } else {
            self.db
                .apply(&[Change::Delete { key: stored_key }])
                .map_err(|_| AccessError::Internal)?;
        }
        Ok(true)
    }

    pub(in crate::plugin) fn kv_delete(
        &self,
        context: &CallContext,
        key: &str,
    ) -> Result<bool, AccessError> {
        let id = self.platform_id(context, KV_DELETE)?;
        check_key(key)?;
        let key = kv_key(&id, key);
        let existed = self
            .db
            .get(&key)
            .map_err(|_| AccessError::Internal)?
            .is_some();
        self.db
            .apply(&[Change::Delete { key }])
            .map_err(|_| AccessError::Internal)?;
        Ok(existed)
    }

    pub(in crate::plugin) fn plugin_list(
        &self,
        context: &CallContext,
        after: Option<&str>,
        limit: u16,
    ) -> Result<PluginPage, AccessError> {
        self.platform_id(context, PLUGIN_LIST)?;
        if !(1..=MAX_PAGE).contains(&limit) {
            return Err(AccessError::InvalidArgument);
        }
        let guild = context.instance.guild;
        let start = if let Some(cursor) = after {
            let (activation, plugin): (u64, Identity) =
                serde_json::from_str(cursor).map_err(|_| AccessError::InvalidArgument)?;
            if activation != context.activation() {
                return Err(AccessError::InvalidArgument);
            }
            let anchor = InstanceId { guild, plugin };
            if !self.installed.contains_key(&anchor) {
                return Err(AccessError::InvalidArgument);
            }
            Excluded(anchor)
        } else {
            let first = Identity {
                id: String::new(),
                version: Version::new(0, 0, 0),
                sha256: [0; 32],
            };
            Included(InstanceId {
                guild,
                plugin: first,
            })
        };
        let mut matching = self
            .installed
            .range((start, Unbounded))
            .take_while(|(id, _)| id.guild == guild)
            .peekable();
        let mut items = Vec::new();
        let mut last = None;
        for (id, instance) in matching.by_ref().take(usize::from(limit)) {
            let manifest = instance.package.manifest();
            let enabled = instance
                .generation
                .as_ref()
                .is_some_and(|generation| !generation.is_cancelled());
            let command_root =
                (enabled && manifest.command.is_some()).then(|| id.plugin.id().to_owned());
            items.push(PluginInfo {
                identity: plugin_id(&id.plugin),
                name: manifest.name().to_owned(),
                description: manifest.description().map(str::to_owned),
                enabled,
                command_root,
            });
            last = Some(&id.plugin);
        }
        let next = if matching.peek().is_some() {
            Some(
                serde_json::to_string(&(context.activation(), last.unwrap()))
                    .map_err(|_| AccessError::Internal)?,
            )
        } else {
            None
        };
        Ok(PluginPage { items, next })
    }

    fn platform_id(&self, context: &CallContext, scope: &str) -> Result<InstanceId, AccessError> {
        let (access, _) = self.check(context, context.instance.guild, scope)?;
        if !access.is_live() {
            return Err(AccessError::Expired);
        }
        Ok(context.instance.clone())
    }
}

fn config_key(id: &InstanceId) -> Vec<u8> {
    format!("config/{}/", super::instance_key(id)).into_bytes()
}

fn kv_prefix(id: &InstanceId) -> Vec<u8> {
    format!("kv/{}/", super::instance_key(id)).into_bytes()
}

fn kv_key(id: &InstanceId, key: &str) -> Vec<u8> {
    let mut path = kv_prefix(id);
    path.extend_from_slice(hex(key.as_bytes()).as_bytes());
    path
}

fn check_key(key: &str) -> Result<(), AccessError> {
    if key.is_empty() || key.len() > MAX_KEY_BYTES {
        return Err(AccessError::InvalidArgument);
    }
    Ok(())
}
