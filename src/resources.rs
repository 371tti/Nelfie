//! Package requests are part of the immutable manifest. Only the Bot sets ceilings.
use crate::{policy, runtime::Manifest};
use serde::{Deserialize, Serialize};
use std::num::NonZeroU32;

pub(crate) const BASE_FUEL: u64 = 10_000_000;
pub(crate) const MAX_RECORD: usize = 128 << 10;
pub(crate) const MAX_PREFERENCE: usize = 16 << 10;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fuel: Option<NonZeroU32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_kib: Option<NonZeroU32>,
}

impl Request {
    pub(crate) fn is_empty(&self) -> bool {
        self.fuel.is_none() && self.storage_kib.is_none()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    pub max_fuel: NonZeroU32,
    pub max_storage_kib: NonZeroU32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_fuel: NonZeroU32::new(250_000_000).unwrap(),
            max_storage_kib: NonZeroU32::new(32 * 1024).unwrap(),
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Budget {
    pub fuel: u64,
    pub automatic: bool,
    pub storage_kib: u32,
    #[serde(flatten)]
    limits: Limits,
}

impl Manifest {
    pub(crate) fn uses_storage(&self) -> bool {
        self.scopes().any(|id| {
            matches!(
                id.as_str(),
                policy::CHANNEL | policy::PERSONAL | policy::SETTINGS
            )
        })
    }
}

impl Limits {
    pub fn budget(self, manifest: &Manifest) -> Budget {
        let request = manifest.resources;
        Budget {
            fuel: u64::from(
                request
                    .fuel
                    .map_or(self.max_fuel.get().min(100_000_000), NonZeroU32::get),
            ),
            automatic: request.fuel.is_none(),
            storage_kib: if manifest.uses_storage() {
                request
                    .storage_kib
                    .map_or(self.max_storage_kib.get().min(8192), NonZeroU32::get)
            } else {
                0
            },
            limits: self,
        }
    }
}

impl Budget {
    pub fn exceeded(self) -> bool {
        self.fuel > u64::from(self.limits.max_fuel.get())
            || self.storage_kib > self.limits.max_storage_kib.get()
    }

    pub(crate) fn storage_bytes(self) -> u64 {
        u64::from(self.storage_kib) * 1024
    }

    pub(crate) fn execution_fuel(
        self,
        completing: bool,
        characters: u64,
        loaded_bytes: usize,
    ) -> u64 {
        if completing {
            return self.fuel.min(BASE_FUEL);
        }
        if !self.automatic {
            return self.fuel;
        }
        // Only count data supplied at invocation. Repeated calls cannot top up this store.
        let work = BASE_FUEL.max(25_000 * characters) + 128 * loaded_bytes as u64;
        self.fuel.min(work)
    }
}
