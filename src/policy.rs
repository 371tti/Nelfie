//! The host approves the exact reviewed artifact. Guild grants are stored
//! separately for each installation, including on updates.
use crate::{
    app::Source,
    runtime::{Manifest, valid_id},
    services::Services,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

pub type Grants = BTreeSet<String>;

pub const OPTIONAL_API: &str = "api.optional";
pub const TYPING: &str = "discord.typing";
pub const PERSONAL: &str = "storage.personal";
pub const CHANNEL: &str = "storage.channel";
pub const ACTOR: &str = "discord.actor";
pub const CONTEXT: &str = "discord.context";
pub const PROGRESS: &str = "discord.progress";
pub const WATCH: &str = "discord.messages.watch";
pub const MENTIONS: &str = "discord.mentions";
pub const RESPONSES: &str = "http.openai.responses";
pub const ANNOUNCEMENTS: &str = "discord.voice.announcements";
pub const VOICE: &str = "discord.voice";
pub const READ: &str = "discord.messages.read";
pub const SETTINGS: &str = "user.settings";

pub fn builtin(id: &str) -> bool {
    matches!(
        id,
        VOICE
            | ANNOUNCEMENTS
            | READ
            | SETTINGS
            | PERSONAL
            | CHANNEL
            | WATCH
            | MENTIONS
            | TYPING
            | ACTOR
            | CONTEXT
            | PROGRESS
    )
}

#[derive(Serialize, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Availability {
    Available,
    LevelExceeded,
    ResourceExceeded,
    OfficialOnly,
    PendingReview,
    Rejected,
    Unsupported,
}

pub const MAX_LEVEL: u8 = 3;

pub struct HostPolicy {
    pub official: Option<OfficialHost>,
    pub max_level: u8,
    pub resources: crate::resources::Limits,
}

impl Default for HostPolicy {
    fn default() -> Self {
        Self {
            official: None,
            max_level: MAX_LEVEL,
            resources: Default::default(),
        }
    }
}

/// Direct capabilities only. Every provider must independently pass the same policy.
#[derive(Serialize)]
pub struct Permissions {
    pub level: u8,
    pub scopes: BTreeMap<String, u8>,
}

pub fn permissions(manifest: &Manifest) -> Permissions {
    let scopes: BTreeMap<_, _> = required(manifest)
        .into_iter()
        .map(|id| {
            let level = match id.as_str() {
                TYPING | PROGRESS | "discord.buttons" | "discord.forms" => 1,
                SETTINGS | PERSONAL | CHANNEL | ACTOR | OPTIONAL_API => 2,
                name if name.contains('/') => 2,
                _ => 3,
            };
            (id, level)
        })
        .collect();
    let level = scopes
        .values()
        .copied()
        .max()
        .unwrap_or_else(|| u8::from(!manifest.provides.is_empty()));
    Permissions { level, scopes }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    registry: String,
    publisher: String,
    digest: String,
    #[serde(default)]
    rejected: bool,
}

pub struct OfficialHost {
    pub(crate) api: Arc<Services>,
    approvals: RwLock<Vec<Approval>>,
    path: PathBuf,
}

impl OfficialHost {
    pub fn new(api: Services, path: &Path) -> Result<Self> {
        let approvals: Vec<Approval> = serde_json::from_slice(&fs::read(path)?)?;
        for a in &approvals {
            ensure!(
                valid_id(&a.publisher)
                    && a.digest.len() == 64
                    && a.digest.bytes().all(|b| b.is_ascii_hexdigit()),
                "承認対象が不正です"
            );
        }
        Ok(Self {
            api: Arc::new(api),
            approvals: RwLock::new(approvals),
            path: path.into(),
        })
    }
    pub(crate) fn decision(&self, source: &Source, digest: &str) -> Option<bool> {
        self.approvals
            .read()
            .unwrap()
            .iter()
            .find(|a| {
                a.registry == source.registry
                    && a.publisher == source.publisher
                    && a.digest == digest
            })
            .map(|a| !a.rejected)
    }
    pub(crate) fn review(
        &self,
        source: &Source,
        digest: &str,
        review: crate::registry::Review,
    ) -> Result<()> {
        use crate::registry::Review;
        let mut current = self.approvals.write().unwrap();
        let mut next = current.clone();
        next.retain(|a| {
            !(a.registry == source.registry
                && a.publisher == source.publisher
                && a.digest == digest)
        });
        if review != Review::Pending {
            next.push(Approval {
                registry: source.registry.clone(),
                publisher: source.publisher.clone(),
                digest: digest.into(),
                rejected: review == Review::Rejected,
            });
        }
        crate::storage::replace(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        *current = next;
        Ok(())
    }
}

pub fn required(manifest: &Manifest) -> Grants {
    let mut grants: Grants = manifest.scopes().cloned().collect();
    if !manifest.actions.is_empty() {
        grants.insert("discord.buttons".into());
    }
    if manifest.actions.iter().any(|a| a.title.is_some()) {
        grants.insert("discord.forms".into());
    }
    grants
}

pub fn availability(
    policy: &HostPolicy,
    source: Option<&Source>,
    manifest: &Manifest,
    digest: &str,
) -> Availability {
    let level = permissions(manifest).level;
    if level > policy.max_level {
        return Availability::LevelExceeded;
    }
    if policy.resources.budget(manifest).exceeded() {
        return Availability::ResourceExceeded;
    }
    let decision = policy
        .official
        .as_ref()
        .and_then(|h| source.and_then(|s| h.decision(s, digest)));
    if decision == Some(false) {
        return Availability::Rejected;
    }
    if level == 0 {
        return Availability::Available;
    }
    let external = manifest
        .scopes()
        .any(|op| crate::services::valid_operation(op));
    let Some(host) = &policy.official else {
        return if external {
            Availability::OfficialOnly
        } else {
            Availability::Available
        };
    };
    if manifest
        .scopes()
        .any(|id| crate::services::valid_operation(id) && !host.api.operations.contains_key(id))
    {
        return Availability::Unsupported;
    }
    if decision == Some(true) {
        Availability::Available
    } else {
        Availability::PendingReview
    }
}
