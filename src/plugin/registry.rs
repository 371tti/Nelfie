use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, poll_fn};
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use semver::Version;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use url::Url;
use wasmtime::Engine;

use super::DiscordBackend;
use super::catalog::{approval_scope_matches, custom_owner, scope_matches, valid_slug};
use super::database::{Change, Database, FilesystemDatabase, MemoryDatabase, hex};
use super::discord_api::SharedInteractionResponses;
use super::execution::Job;
use super::execution::wit::nelfie::api::common::CallError;
use super::execution::wit::nelfie::api::discord_types::DiscordError;
use super::manifest::CommandSpec;

#[path = "platform.rs"]
mod platform;
use super::{Approval, Catalog, Identity, Package};

const HTTP_SEND: &str = "core.wasi.http.client.send";
const GATEWAY_METRICS: &str = "core.discord.gateway.metrics.get";
const MAX_CALL_DEPTH: usize = 16;
const MAX_LM_TOOL_GRANTS: usize = 256;
const MAX_LM_CHAT_SESSIONS: usize = 4096;
const MAX_OBSERVED_CHANNELS: usize = 4096;
const LM_TOOL_LIST: &str = "extension.lm.tool.list";
const LM_TOOL_INVOKE: &str = "extension.lm.tool.invoke";
const LM_CHAT_MESSAGE_LIST: &str = "core.discord.message.list";

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct InstanceId {
    pub guild: u64,
    pub plugin: Identity,
}

// Management code creates this after checking the authenticated actor.
#[derive(Clone, Copy)]
pub enum Administrator {
    Guild(u64),
    Bot,
}

impl Administrator {
    fn check(self, guild: u64) -> Result<()> {
        ensure!(
            matches!(self, Self::Bot) || matches!(self, Self::Guild(owned) if owned == guild),
            "administrator is not authorized for this guild"
        );
        Ok(())
    }
}

#[derive(Clone)]
pub struct CallContext {
    instance: InstanceId,
    generation: Arc<Generation>,
    stack: Vec<InstanceId>,
    inherited: Vec<CancellationToken>,
}

impl CallContext {
    pub(crate) async fn stopped(&self) {
        let tokens =
            std::iter::once(self.generation.token.clone()).chain(self.inherited.iter().cloned());
        let _ =
            futures_util::future::select_all(tokens.map(|token| Box::pin(token.cancelled_owned())))
                .await;
    }

    pub(crate) fn activation(&self) -> u64 {
        self.generation.number
    }

    pub(crate) fn cancel_generation(&self) {
        self.generation.cancel();
    }

    pub(crate) fn observe_channel(&self, channel: u64) -> bool {
        self.is_live() && self.generation.observe_channel(channel)
    }

    pub(crate) fn cancel_with(&mut self, token: CancellationToken) {
        self.inherited.push(token);
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.generation.is_cancelled() && live(&self.inherited)
    }

    pub fn instance(&self) -> &InstanceId {
        &self.instance
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessError {
    Undeclared,
    Denied,
    NotFound,
    Expired,
    Cycle,
    SchemaVersion,
    InvalidPayload,
    InvalidResponse,
    Internal,
    InvalidArgument,
    InvalidResult,
    Limit,
}

struct Grant {
    version: Option<Version>,
    origins: BTreeSet<String>,
    tools: BTreeSet<(String, String)>,
    token: CancellationToken,
}

struct Generation {
    token: CancellationToken,
    number: u64,
    observed_channels: watch::Sender<BTreeSet<u64>>,
}

impl Generation {
    fn new() -> Arc<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let (observed_channels, _) = watch::channel(BTreeSet::new());
        Arc::new(Self {
            token: CancellationToken::new(),
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            observed_channels,
        })
    }

    fn observe_channel(&self, channel: u64) -> bool {
        observe_channel(&self.observed_channels, channel)
    }
}

fn observe_channel(channels: &watch::Sender<BTreeSet<u64>>, channel: u64) -> bool {
    if channel == 0 {
        return false;
    }
    let mut accepted = false;
    channels.send_if_modified(|observed| {
        if observed.contains(&channel) {
            accepted = true;
            false
        } else if observed.len() < MAX_OBSERVED_CHANNELS {
            accepted = observed.insert(channel);
            accepted
        } else {
            false
        }
    });
    accepted
}

impl Deref for Generation {
    type Target = CancellationToken;

    fn deref(&self) -> &CancellationToken {
        &self.token
    }
}

struct Installed {
    store_claimed: bool,
    worker: Option<mpsc::Sender<Job>>,
    package: Arc<Package>,
    role_id: Option<u64>,
    grants: BTreeMap<String, Grant>,
    generation: Option<Arc<Generation>>,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct GatewayMetrics {
    pub ready: bool,
    pub reconnecting: bool,
    pub heartbeat_rtt_max_ms: Option<u64>,
    pub guild_count: u32,
    pub voice_connected_guild_count: u32,
    pub(crate) ever_ready: bool,
}

pub(crate) struct PreparedInstall {
    guild: u64,
    source: Vec<u8>,
    package: Arc<Package>,
    existing_role_id: Option<u64>,
}

impl PreparedInstall {
    pub(crate) fn plugin_id(&self) -> &str {
        self.package.identity().id()
    }

    pub(crate) fn needs_role(&self) -> bool {
        self.existing_role_id.is_none()
    }
}

#[derive(Clone, Debug)]
pub struct PluginScopeStatus {
    pub scope: String,
    pub approval: Approval,
    pub granted: bool,
}

#[derive(Clone, Debug)]
pub struct PluginStatus {
    pub identity: Identity,
    pub name: String,
    pub summary: Option<String>,
    pub description: Option<String>,
    pub help: Option<String>,
    pub http_origins: Vec<String>,
    pub enabled: bool,
    pub uses: Vec<String>,
    pub provides: Vec<String>,
    pub scopes: Vec<PluginScopeStatus>,
}

struct ChatSession {
    owner: InstanceId,
    owner_generation: u64,
    owner_token: CancellationToken,
    provider: InstanceId,
    provider_generation: u64,
    provider_token: CancellationToken,
    provider_session: String,
    binding_token: CancellationToken,
    idle_ttl: Duration,
    last_used: Instant,
}

struct ManagedCommand {
    id: u64,
    definition: CommandSpec,
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub enum Binding {
    LmChat,
    LmProvider,
    Formatter,
    Custom(String),
}

impl Binding {
    fn for_scope(scope: &str) -> Option<Self> {
        if scope.starts_with("extension.lm.chat.") {
            Some(Self::LmChat)
        } else if scope.starts_with("extension.lm.provider.") {
            Some(Self::LmProvider)
        } else if scope.starts_with("extension.discord.format.") {
            Some(Self::Formatter)
        } else {
            custom_owner(scope).map(|id| Self::Custom(id.to_owned()))
        }
    }
}

struct Selected {
    provider: InstanceId,
    token: CancellationToken,
}

#[derive(Clone)]
#[must_use]
pub struct Access {
    tokens: Vec<CancellationToken>,
    observed_channels: watch::Sender<BTreeSet<u64>>,
}

impl Access {
    pub(crate) fn core() -> Self {
        let (observed_channels, _) = watch::channel(BTreeSet::new());
        Self {
            tokens: Vec::new(),
            observed_channels,
        }
    }
}

impl Access {
    pub(super) fn extend(&mut self, other: &Self) -> bool {
        if self.tokens.len() + other.tokens.len() > 256 {
            return false;
        }
        self.tokens.extend(other.tokens.iter().cloned());
        true
    }
    pub fn is_live(&self) -> bool {
        live(&self.tokens)
    }

    pub(crate) fn observe_channel(&self, channel: u64) -> bool {
        self.is_live() && observe_channel(&self.observed_channels, channel)
    }

    pub(crate) fn subscribe_channels(&self) -> watch::Receiver<BTreeSet<u64>> {
        self.observed_channels.subscribe()
    }

    /// Retain the plugin-generation and grant checks for a plugin-owned resource.
    /// Inherited tokens may belong to one upstream Tool call and expire on reply.
    pub(crate) fn for_plugin_lifetime(&self, context: &CallContext) -> Self {
        Self {
            tokens: self
                .tokens
                .iter()
                .skip(context.inherited.len())
                .cloned()
                .collect(),
            observed_channels: context.generation.observed_channels.clone(),
        }
    }

    pub async fn cancelled(&self) {
        let mut waiters: Vec<_> = self
            .tokens
            .iter()
            .map(|token| Box::pin(token.cancelled()))
            .collect();
        poll_fn(|cx| {
            if waiters
                .iter_mut()
                .any(|waiter| waiter.as_mut().poll(cx).is_ready())
            {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
}

fn live(tokens: &[CancellationToken]) -> bool {
    tokens.iter().all(|token| !token.is_cancelled())
}

#[must_use]
pub struct Route {
    access: Access,
    provider: CallContext,
    package: Arc<Package>,
}

impl Route {
    pub fn provider(&self) -> &CallContext {
        &self.provider
    }

    pub fn is_live(&self) -> bool {
        self.access.is_live()
    }

    pub async fn cancelled(&self) {
        self.access.cancelled().await;
    }

    pub(crate) fn package(&self) -> &Package {
        &self.package
    }
}
#[must_use]
pub struct CustomRoute {
    route: Route,
    scope: String,
}

impl CustomRoute {
    pub fn route(&self) -> &Route {
        &self.route
    }

    pub fn check_response(&self, bytes: &[u8]) -> Result<(), AccessError> {
        if !self.route.is_live() {
            return Err(AccessError::Expired);
        }
        self.route.package.manifest().custom_contracts[&self.scope]
            .response
            .validate(bytes)
            .map_err(|_| AccessError::InvalidResponse)
    }
}

pub struct Registry {
    started_at: Instant,
    engine: Engine,
    db: Box<dyn Database>,
    catalog: Catalog,
    installed: BTreeMap<InstanceId, Installed>,
    bindings: BTreeMap<(u64, Binding), Selected>,
    chat_sessions: BTreeMap<String, ChatSession>,
    commands: BTreeMap<(u64, String), ManagedCommand>,
    command_sync: Arc<tokio::sync::Mutex<()>>,
    gateway_guilds: BTreeSet<u64>,
    bot_admins: BTreeSet<u64>,
    discord: Option<Arc<dyn DiscordBackend>>,
    interaction_responses: SharedInteractionResponses,
    gateway_metrics: watch::Receiver<GatewayMetrics>,
    pending_role_cleanup: Vec<(u64, u64)>,
}

#[derive(Deserialize, Serialize)]
struct StoredPlugin {
    guild: u64,
    identity: Identity,
    package: Vec<u8>,
    #[serde(default)]
    role_id: Option<u64>,
}

#[derive(Deserialize, Serialize)]
struct StoredGrant {
    version: Option<Version>,
    origins: BTreeSet<String>,
    #[serde(default)]
    tools: BTreeSet<(String, String)>,
}

#[derive(Deserialize, Serialize)]
struct StoredCommand {
    guild: u64,
    root: String,
    id: u64,
    definition: CommandSpec,
}

impl Registry {
    pub fn open(path: &Path, engine: Engine, catalog: Catalog) -> Result<Self> {
        Self::with_database(FilesystemDatabase::open(path)?, engine, catalog)
    }

    pub fn in_memory(engine: Engine, catalog: Catalog) -> Result<Self> {
        Self::with_database(MemoryDatabase::default(), engine, catalog)
    }

    pub fn with_database(
        database: impl Database + 'static,
        engine: Engine,
        catalog: Catalog,
    ) -> Result<Self> {
        Self::restore(Box::new(database), engine, catalog)
    }

    /// Replace an installed package before Registry startup while preserving compatible state.
    pub fn upgrade_package_in_database(
        database: &dyn Database,
        guild: u64,
        source: impl AsRef<[u8]>,
        engine: &Engine,
        catalog: &Catalog,
    ) -> Result<InstanceId> {
        ensure!(guild != 0, "Guild ID must be positive");
        let source = source.as_ref();
        let package = Package::load(engine, catalog, source).context("load replacement package")?;
        let new_id = InstanceId {
            guild,
            plugin: package.identity().clone(),
        };
        let mut stored_plugins = database
            .scan_prefix(b"plugin/")?
            .into_iter()
            .map(|(key, value)| {
                let stored: StoredPlugin = decode(&value).context("decode stored plugin")?;
                Ok((key, stored))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut matches = stored_plugins.drain(..).filter(|(_, stored)| {
            stored.guild == guild && stored.identity.id() == new_id.plugin.id()
        });
        let (old_key, stored) = matches.next().with_context(|| {
            format!(
                "plugin {} is not installed in Guild {guild}",
                new_id.plugin.id()
            )
        })?;
        ensure!(
            matches.next().is_none(),
            "multiple versions of {} are installed in Guild {guild}",
            new_id.plugin.id()
        );
        let old_id = InstanceId {
            guild,
            plugin: stored.identity.clone(),
        };
        ensure!(
            old_key == plugin_key(&old_id),
            "stored plugin key is invalid"
        );
        ensure!(
            stored.role_id.is_none_or(|role| role != 0),
            "stored plugin role has an invalid ID"
        );
        if old_id != new_id {
            ensure!(
                database.get(&plugin_key(&new_id))?.is_none(),
                "replacement package identity is already installed"
            );
            ensure!(
                database.scan_prefix(&grant_prefix(&new_id))?.is_empty()
                    && database.scan_prefix(&config_prefix(&new_id))?.is_empty()
                    && database.scan_prefix(&kv_prefix(&new_id))?.is_empty(),
                "replacement package identity already has stored state"
            );
        }

        let mut changes = Vec::new();
        if old_id != new_id {
            changes.push(Change::Delete {
                key: plugin_key(&old_id),
            });
        }
        changes.push(Change::Put {
            key: plugin_key(&new_id),
            value: encode(&StoredPlugin {
                guild,
                identity: new_id.plugin.clone(),
                package: source.to_vec(),
                role_id: stored.role_id,
            })?,
        });
        if let Some(value) = database.get(&enabled_key(&old_id))? {
            let _: bool = decode(&value).context("decode stored plugin enabled state")?;
            if old_id != new_id {
                changes.push(Change::Delete {
                    key: enabled_key(&old_id),
                });
            }
            changes.push(Change::Put {
                key: enabled_key(&new_id),
                value,
            });
        }
        for (key, value) in database.scan_prefix(&grant_prefix(&old_id))? {
            let (_, scope) = parse_scoped_key(&key, b"grant/")?;
            let stored_grant: StoredGrant = decode(&value).context("decode stored grant")?;
            let preserve = valid_stored_grant(catalog, &package, &scope, &stored_grant);
            if preserve {
                changes.push(Change::Put {
                    key: grant_key(&new_id, &scope),
                    value,
                });
            }
            if old_id != new_id || !preserve {
                changes.push(Change::Delete { key });
            }
        }
        for (prefix, destination) in [
            (config_prefix(&old_id), config_prefix(&new_id)),
            (kv_prefix(&old_id), kv_prefix(&new_id)),
        ] {
            for (key, value) in database.scan_prefix(&prefix)? {
                let suffix = key
                    .strip_prefix(prefix.as_slice())
                    .context("stored plugin data key is invalid")?
                    .to_vec();
                if old_id != new_id {
                    changes.push(Change::Delete { key });
                }
                let mut replacement = destination.clone();
                replacement.extend_from_slice(&suffix);
                changes.push(Change::Put {
                    key: replacement,
                    value,
                });
            }
        }
        for (key, value) in database.scan_prefix(b"binding/")? {
            let provider: InstanceId = decode(&value).context("decode stored binding")?;
            if provider != old_id {
                continue;
            }
            let (_, binding) = parse_binding_key(&key)?;
            if provides_binding(&package, &binding) {
                changes.push(Change::Put {
                    key,
                    value: encode(&new_id)?,
                });
            } else {
                changes.push(Change::Delete { key });
            }
        }
        for (scope, approval) in catalog.scopes() {
            if approval == Approval::Automatic && declares(&package, scope) {
                changes.push(Change::Put {
                    key: grant_key(&new_id, scope),
                    value: encode(&StoredGrant {
                        version: None,
                        origins: BTreeSet::new(),
                        tools: BTreeSet::new(),
                    })?,
                });
            }
        }
        database.apply(&changes)?;
        Ok(new_id)
    }

    pub fn installed_instances(&self, guild: u64) -> Vec<(InstanceId, bool)> {
        self.installed
            .iter()
            .filter(|(id, _)| id.guild == guild)
            .map(|(id, installed)| {
                (
                    id.clone(),
                    installed
                        .generation
                        .as_ref()
                        .is_some_and(|generation| !generation.is_cancelled()),
                )
            })
            .collect()
    }

    pub fn plugin_statuses(&self, guild: u64) -> Vec<PluginStatus> {
        self.installed
            .iter()
            .filter(|(id, _)| id.guild == guild)
            .map(|(id, installed)| {
                let manifest = installed.package.manifest();
                let mut scopes: Vec<PluginScopeStatus> = self
                    .catalog
                    .scopes()
                    .filter(|(scope, _)| declares(&installed.package, scope))
                    .map(|(scope, approval)| {
                        let grant = installed.grants.get(scope);
                        PluginScopeStatus {
                            scope: scope.to_owned(),
                            approval,
                            granted: grant.is_some_and(|grant| {
                                scope != HTTP_SEND || !grant.origins.is_empty()
                            }),
                        }
                    })
                    .collect();
                for ((selected_guild, binding), selected) in &self.bindings {
                    if *selected_guild != guild || !matches!(binding, Binding::Custom(_)) {
                        continue;
                    }
                    let Some(provider) = self.installed.get(&selected.provider) else {
                        continue;
                    };
                    for (scope, contract) in &provider.package.manifest().custom_contracts {
                        if !declares(&installed.package, scope) {
                            continue;
                        }
                        let grant = installed.grants.get(scope);
                        scopes.push(PluginScopeStatus {
                            scope: scope.clone(),
                            approval: Approval::GuildAdmin,
                            granted: grant.is_some_and(|grant| {
                                grant.version.as_ref() == Some(&contract.version)
                            }),
                        });
                    }
                }
                scopes.sort_by(|left, right| left.scope.cmp(&right.scope));
                PluginStatus {
                    identity: id.plugin.clone(),
                    name: manifest.name().to_owned(),
                    summary: manifest.summary().map(str::to_owned),
                    description: manifest.description().map(str::to_owned),
                    help: manifest.help().map(str::to_owned),
                    http_origins: manifest.http_origins().to_vec(),
                    enabled: installed
                        .generation
                        .as_ref()
                        .is_some_and(|generation| !generation.is_cancelled()),
                    uses: manifest.uses().iter().cloned().collect(),
                    provides: manifest.provides().iter().cloned().collect(),
                    scopes,
                }
            })
            .collect()
    }

    pub(crate) fn plugin_guild_ids(&self) -> Vec<u64> {
        self.installed
            .keys()
            .map(|id| id.guild)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn plugin_status(&self, guild: u64, plugin_id: &str) -> Result<PluginStatus> {
        let id = self.find_instance(guild, plugin_id)?;
        self.plugin_statuses(guild)
            .into_iter()
            .find(|status| status.identity == id.plugin)
            .context("installed plugin status is unavailable")
    }

    pub fn plugin_http_origins(&self, guild: u64, plugin_id: &str) -> Result<Vec<String>> {
        let id = self.find_instance(guild, plugin_id)?;
        Ok(self.installed[&id]
            .grants
            .get(HTTP_SEND)
            .map(|grant| grant.origins.iter().cloned().collect())
            .unwrap_or_default())
    }

    pub fn selected_binding(&self, guild: u64, binding: Binding) -> Option<InstanceId> {
        self.bindings
            .get(&(guild, binding))
            .map(|selected| selected.provider.clone())
    }

    pub(crate) fn managed_commands(&self, guild: u64) -> Vec<(u64, String)> {
        self.commands
            .iter()
            .filter(|((command_guild, _), _)| *command_guild == guild)
            .map(|((_, root), command)| (command.id, root.clone()))
            .collect()
    }

    pub(crate) fn clear_binding(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
        binding: Binding,
    ) -> Result<bool> {
        admin.check(id.guild)?;
        ensure!(self.installed.contains_key(id), "plugin is not installed");
        let key = (id.guild, binding.clone());
        if !self
            .bindings
            .get(&key)
            .is_some_and(|selected| selected.provider == *id)
        {
            return Ok(false);
        }
        self.db.apply(&[Change::Delete {
            key: binding_key(id.guild, &binding)?,
        }])?;
        if let Some(selected) = self.bindings.remove(&key) {
            selected.token.cancel();
        }
        Ok(true)
    }

    pub fn enabled_instances(&self) -> Vec<InstanceId> {
        self.installed
            .iter()
            .filter(|(_, installed)| {
                installed
                    .generation
                    .as_ref()
                    .is_some_and(|generation| !generation.is_cancelled())
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn find_instance(&self, guild: u64, plugin_id: &str) -> Result<InstanceId> {
        let mut matches = self
            .installed
            .keys()
            .filter(|id| id.guild == guild && id.plugin.id() == plugin_id);
        let id = matches.next().with_context(|| {
            format!("Plugin `{plugin_id}` はこのGuildにインストールされていません")
        })?;
        ensure!(
            matches.next().is_none(),
            "Plugin `{plugin_id}` の複数バージョンがGuild {guild}にあります。不要な版を先にアンインストールしてください"
        );
        Ok(id.clone())
    }

    fn restore(mut db: Box<dyn Database>, engine: Engine, catalog: Catalog) -> Result<Self> {
        let pending_role_cleanup = migrate_legacy_state(&mut *db)?;
        let mut installed = BTreeMap::new();
        for (key, value) in db.scan_prefix(b"plugin/")? {
            let stored: StoredPlugin = decode(&value).context("decode stored plugin")?;
            let id = InstanceId {
                guild: stored.guild,
                plugin: stored.identity,
            };
            ensure!(
                key == plugin_key(&id),
                "plugin key does not match its identity"
            );
            let package = Package::load(&engine, &catalog, &stored.package).with_context(|| {
                format!(
                    "restore plugin {} v{} in guild {}",
                    id.plugin.id(),
                    id.plugin.version(),
                    id.guild
                )
            })?;
            ensure!(
                package.identity() == &id.plugin,
                "stored package identity mismatch"
            );
            ensure!(
                stored.role_id.is_none_or(|role| role != 0),
                "stored plugin role has an invalid ID"
            );
            let enabled = db
                .get(&enabled_key(&id))?
                .map(|value| decode::<bool>(&value))
                .transpose()?
                .unwrap_or(false);
            installed.insert(
                id,
                Installed {
                    store_claimed: false,
                    worker: None,
                    package: Arc::new(package),
                    role_id: stored.role_id,
                    grants: BTreeMap::new(),
                    generation: enabled.then(Generation::new),
                },
            );
        }

        for (key, value) in db.scan_prefix(b"grant/")? {
            let (id, scope) = parse_scoped_key(&key, b"grant/")?;
            let instance = installed
                .get_mut(&id)
                .context("stored grant references an unknown plugin")?;
            let stored: StoredGrant = decode(&value).context("decode stored grant")?;
            validate_stored_grant(&catalog, &instance.package, &scope, &stored)?;
            let mut restored = grant(stored.version, stored.origins);
            restored.tools = stored.tools;
            instance.grants.insert(scope, restored);
        }

        for prefix in [b"config/".as_slice(), b"kv/".as_slice()] {
            for (key, _) in db.scan_prefix(prefix)? {
                let id = parse_instance_from_key(&key, prefix)?;
                ensure!(
                    installed.contains_key(&id),
                    "stored data references an unknown plugin"
                );
            }
        }

        let mut bindings = BTreeMap::new();
        for (key, value) in db.scan_prefix(b"binding/")? {
            let (guild, binding) = parse_binding_key(&key)?;
            let provider: InstanceId = decode(&value).context("decode stored binding")?;
            ensure!(provider.guild == guild, "binding crosses guilds");
            ensure!(
                installed
                    .get(&provider)
                    .is_some_and(|plugin| provides_binding(&plugin.package, &binding)),
                "unknown or invalid binding provider"
            );
            bindings.insert(
                (guild, binding),
                Selected {
                    provider,
                    token: CancellationToken::new(),
                },
            );
        }
        let mut commands = BTreeMap::new();
        for (key, value) in db.scan_prefix(b"command/")? {
            let command: StoredCommand = decode(&value).context("decode stored command")?;
            ensure!(
                command.guild != 0
                    && command.id != 0
                    && super::manifest::valid_command_name(&command.root),
                "stored command has invalid identity"
            );
            ensure!(
                key == command_key(command.guild, &command.root),
                "command key does not match its identity"
            );
            command
                .definition
                .check()
                .context("validate stored command definition")?;
            ensure!(
                commands
                    .insert(
                        (command.guild, command.root.clone()),
                        ManagedCommand {
                            id: command.id,
                            definition: command.definition,
                        },
                    )
                    .is_none(),
                "duplicate stored command root"
            );
        }
        let mut active_roots = BTreeSet::new();
        for (id, instance) in &installed {
            if instance.package.manifest().command.is_some()
                && instance
                    .generation
                    .as_ref()
                    .is_some_and(|generation| !generation.is_cancelled())
            {
                ensure!(
                    active_roots.insert((id.guild, id.plugin.id().to_owned())),
                    "multiple enabled command plugins share a root"
                );
            }
        }
        Ok(Self {
            started_at: Instant::now(),
            engine,
            db,
            catalog,
            installed,
            bindings,
            chat_sessions: BTreeMap::new(),
            commands,
            command_sync: Arc::new(tokio::sync::Mutex::new(())),
            gateway_guilds: BTreeSet::new(),
            bot_admins: BTreeSet::new(),
            discord: None,
            interaction_responses: SharedInteractionResponses::default(),
            gateway_metrics: watch::channel(GatewayMetrics::default()).1,
            pending_role_cleanup,
        })
    }

    pub(crate) fn shared_interaction_responses(&self) -> SharedInteractionResponses {
        self.interaction_responses.clone()
    }

    pub(crate) fn set_bot_admins(&mut self, admins: BTreeSet<u64>) {
        self.bot_admins = admins;
    }

    pub(crate) fn is_bot_admin(&self, user_id: u64) -> bool {
        self.bot_admins.contains(&user_id)
    }

    pub fn set_twilight_client(&mut self, client: Arc<twilight_http::Client>) -> Result<()> {
        let (_, confirmed_intents) = watch::channel(None);
        let (_, gateway_metrics) = watch::channel(GatewayMetrics::default());
        self.set_twilight_gateway(
            client,
            confirmed_intents,
            gateway_metrics,
            None,
            None,
            Arc::new(super::discord_cache::DiscordCache::new(
                twilight_model::gateway::Intents::empty(),
            )),
        )
    }

    pub(crate) fn set_twilight_gateway(
        &mut self,
        client: Arc<twilight_http::Client>,
        confirmed_intents: watch::Receiver<Option<twilight_model::gateway::Intents>>,
        gateway_metrics: watch::Receiver<GatewayMetrics>,
        events: Option<
            tokio::sync::broadcast::Sender<
                std::sync::Arc<super::discord_api::GatewayEventEnvelope>,
            >,
        >,
        voice: Option<Arc<super::discord_voice::VoiceHub>>,
        cache: Arc<super::discord_cache::DiscordCache>,
    ) -> Result<()> {
        self.discord = Some(Arc::new(
            super::twilight_discord::TwilightDiscordBackend::new(
                client,
                cache,
                confirmed_intents,
                events,
                voice,
            )?,
        ));
        self.gateway_metrics = gateway_metrics;
        Ok(())
    }

    pub(crate) fn gateway_metrics(
        &self,
        context: &CallContext,
    ) -> Result<GatewayMetrics, AccessError> {
        let _access = self.authorize_core(context, context.instance.guild, GATEWAY_METRICS)?;
        Ok(*self.gateway_metrics.borrow())
    }

    pub(crate) fn uptime_seconds(&self) -> u64 {
        self.started_at.elapsed().as_secs()
    }

    pub(super) fn discord_backend(&self) -> Option<Arc<dyn DiscordBackend>> {
        self.discord.clone()
    }

    pub(crate) fn role_id(&self, context: &CallContext) -> Result<u64, AccessError> {
        let installed = self.running(context)?;
        installed.role_id.ok_or(AccessError::NotFound)
    }

    pub(crate) fn claim_store(&mut self, context: &CallContext) -> Result<Arc<Package>> {
        ensure!(
            context.stack.is_empty() && context.inherited.is_empty(),
            "store needs a base context"
        );
        self.running(context)
            .map_err(|_| anyhow::anyhow!("plugin generation expired"))?;
        let installed = self.installed.get_mut(&context.instance).unwrap();
        ensure!(
            !installed.store_claimed,
            "plugin already has a Store for this generation"
        );
        installed.store_claimed = true;
        Ok(Arc::clone(&installed.package))
    }

    pub(super) fn worker(&self, context: &CallContext) -> Result<mpsc::Sender<Job>, AccessError> {
        self.running(context)?
            .worker
            .clone()
            .ok_or(AccessError::NotFound)
    }

    pub(super) fn publish_worker(
        &mut self,
        context: &CallContext,
        sender: mpsc::Sender<Job>,
    ) -> Result<()> {
        self.running(context)
            .map_err(|_| anyhow::anyhow!("plugin generation expired"))?;
        self.installed.get_mut(&context.instance).unwrap().worker = Some(sender);
        Ok(())
    }

    pub(crate) fn stop_generation(&mut self, context: &CallContext) -> Result<()> {
        if self.running(context).is_ok() {
            self.stop(
                Administrator::Guild(context.instance.guild),
                &context.instance,
            )?;
        }
        Ok(())
    }

    pub fn package(&self, context: &CallContext) -> Result<&Package, AccessError> {
        Ok(&self.running(context)?.package)
    }

    pub fn active_context(&self, id: &InstanceId) -> Option<CallContext> {
        let generation = self
            .installed
            .get(id)?
            .generation
            .as_ref()
            .filter(|generation| !generation.is_cancelled())?;
        Some(CallContext {
            instance: id.clone(),
            generation: Arc::clone(generation),
            stack: Vec::new(),
            inherited: Vec::new(),
        })
    }

    pub fn register(
        &mut self,
        admin: Administrator,
        guild: u64,
        source: impl AsRef<[u8]>,
    ) -> Result<InstanceId> {
        admin.check(guild)?;
        let source = source.as_ref();
        let package = Arc::new(Package::load(&self.engine, &self.catalog, source)?);
        self.register_package(admin, guild, source, package, None)
    }

    pub async fn register_with_discord(
        &mut self,
        admin: Administrator,
        guild: u64,
        source: impl AsRef<[u8]>,
    ) -> Result<InstanceId> {
        let prepared = self.prepare_install(admin, guild, source)?;
        let backend = self.discord.clone();
        let role_id = if prepared.needs_role() {
            let backend = backend
                .clone()
                .context("Discord client is not configured")?;
            let role_id = backend
                .create_plugin_role(guild, prepared.plugin_id())
                .await
                .map_err(|error| anyhow::anyhow!("create plugin role: {error:?}"))?;
            ensure!(role_id != 0, "Discord returned an invalid plugin role ID");
            Some(role_id)
        } else {
            None
        };
        match self.commit_install(admin, prepared, role_id) {
            Ok(id) => Ok(id),
            Err(error) => {
                if let (Some(backend), Some(role_id)) = (&backend, role_id) {
                    match backend.delete_plugin_role(guild, role_id).await {
                        Ok(()) | Err(DiscordError::Call(CallError::NotFound)) => {}
                        Err(rollback) => {
                            let cleanup = self.queue_role_cleanup(guild, role_id);
                            return Err(error.context(format!(
                                "failed to roll back Discord role {role_id}: {rollback:?}; cleanup queued: {}",
                                cleanup.is_ok()
                            )));
                        }
                    }
                }
                Err(error)
            }
        }
    }

    pub(crate) fn prepare_install(
        &self,
        admin: Administrator,
        guild: u64,
        source: impl AsRef<[u8]>,
    ) -> Result<PreparedInstall> {
        admin.check(guild)?;
        let source = source.as_ref();
        let package = Arc::new(Package::load(&self.engine, &self.catalog, source)?);
        let id = InstanceId {
            guild,
            plugin: package.identity().clone(),
        };
        ensure!(
            !self.installed.keys().any(|existing| {
                existing.guild == guild
                    && existing.plugin.id() == id.plugin.id()
                    && existing.plugin != id.plugin
            }),
            "別バージョンのPluginがこのGuildにインストール済みです。先に`/plugin uninstall`を実行してください"
        );
        let existing_role_id = self
            .installed
            .get(&id)
            .and_then(|installed| installed.role_id);
        Ok(PreparedInstall {
            guild,
            source: source.to_vec(),
            package,
            existing_role_id,
        })
    }

    pub(crate) fn commit_install(
        &mut self,
        admin: Administrator,
        prepared: PreparedInstall,
        new_role_id: Option<u64>,
    ) -> Result<InstanceId> {
        admin.check(prepared.guild)?;
        ensure!(
            prepared.needs_role() == new_role_id.is_some(),
            "plugin role preparation does not match the installation"
        );
        self.register_package(
            admin,
            prepared.guild,
            &prepared.source,
            prepared.package,
            new_role_id,
        )
    }

    pub(crate) fn installed_role_id(&self, id: &InstanceId) -> Result<Option<u64>> {
        let installed = self
            .installed
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("plugin is not installed"))?;
        Ok(installed.role_id)
    }

    pub(crate) fn select_unclaimed_bindings(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
    ) -> Result<Vec<Binding>> {
        let installed = self.manage(admin, id)?;
        let candidates = installed
            .package
            .manifest()
            .provides()
            .iter()
            .filter_map(|scope| Binding::for_scope(scope))
            .collect::<BTreeSet<_>>();
        let selected = candidates
            .into_iter()
            .filter(|binding| !self.bindings.contains_key(&(id.guild, binding.clone())))
            .collect::<Vec<_>>();
        let changes = selected
            .iter()
            .map(|binding| {
                Ok(Change::Put {
                    key: binding_key(id.guild, binding)?,
                    value: encode(id)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if !changes.is_empty() {
            self.db.apply(&changes)?;
        }
        for binding in &selected {
            self.bindings.insert(
                (id.guild, binding.clone()),
                Selected {
                    provider: id.clone(),
                    token: CancellationToken::new(),
                },
            );
        }
        Ok(selected)
    }

    fn register_package(
        &mut self,
        admin: Administrator,
        guild: u64,
        source: &[u8],
        package: Arc<Package>,
        new_role_id: Option<u64>,
    ) -> Result<InstanceId> {
        admin.check(guild)?;
        let id = InstanceId {
            guild,
            plugin: package.identity().clone(),
        };
        if let Some(installed) = self.installed.get_mut(&id) {
            let role_id = installed.role_id.or(new_role_id);
            self.db.apply(&[Change::Put {
                key: plugin_key(&id),
                value: encode(&StoredPlugin {
                    guild,
                    identity: id.plugin.clone(),
                    package: source.to_vec(),
                    role_id,
                })?,
            }])?;
            // Restart a running generation because its preopen is immutable.
            if let Some(old) = installed.generation.take() {
                old.cancel();
                installed.generation = Some(Generation::new());
            }
            installed.store_claimed = false;
            installed.worker = None;
            installed.package = package;
            installed.role_id = role_id;
            return Ok(id);
        }

        let grants: BTreeMap<_, _> = self
            .catalog
            .scopes()
            .filter(|(scope, approval)| {
                *approval == Approval::Automatic && declares(&package, scope)
            })
            .map(|(scope, _)| (scope.to_owned(), grant(None, BTreeSet::new())))
            .collect();
        let mut changes = vec![Change::Put {
            key: plugin_key(&id),
            value: encode(&StoredPlugin {
                guild,
                identity: id.plugin.clone(),
                package: source.to_vec(),
                role_id: new_role_id,
            })?,
        }];
        for (scope, grant) in &grants {
            changes.push(Change::Put {
                key: grant_key(&id, scope),
                value: encode(&StoredGrant {
                    version: grant.version.clone(),
                    origins: grant.origins.clone(),
                    tools: grant.tools.clone(),
                })?,
            });
        }
        self.db.apply(&changes)?;
        self.installed.insert(
            id.clone(),
            Installed {
                store_claimed: false,
                worker: None,
                package,
                role_id: new_role_id,
                grants,
                generation: None,
            },
        );
        Ok(id)
    }
    pub fn start(&mut self, admin: Administrator, id: &InstanceId) -> Result<CallContext> {
        let target = self.manage(admin, id)?;
        for scope in target.package.socket_scopes() {
            ensure!(
                target.grants.contains_key(scope),
                "WASI Sockets require Bot Admin approval for every imported operation; missing {scope}"
            );
        }
        if target.package.manifest().command.is_some() {
            ensure!(
                !self.installed.iter().any(|(other, instance)| {
                    other != id
                        && other.guild == id.guild
                        && other.plugin.id() == id.plugin.id()
                        && instance.package.manifest().command.is_some()
                        && instance
                            .generation
                            .as_ref()
                            .is_some_and(|generation| !generation.is_cancelled())
                }),
                "guild already has an enabled command plugin for this root"
            );
        }
        for name in &target.package.manifest().tools {
            let tool = (&target.package.manifest().plugin.id, name);
            ensure!(
                !self.installed.iter().any(|(other_id, other)| {
                    other_id != id
                        && other_id.guild == id.guild
                        && other
                            .generation
                            .as_ref()
                            .is_some_and(|generation| !generation.is_cancelled())
                        && other.package.manifest().plugin.id == *tool.0
                        && other.package.manifest().tools.contains(tool.1)
                }),
                "guild already has an enabled provider for this LM Tool ID"
            );
        }
        self.set_enabled(admin, id, true)?;
        let installed = self.installed.get_mut(id).unwrap();
        if installed
            .generation
            .as_ref()
            .is_none_or(|generation| generation.is_cancelled())
        {
            installed.generation = Some(Generation::new());
            installed.worker = None;
            installed.store_claimed = false;
        }
        let generation = installed.generation.as_ref().unwrap();
        Ok(CallContext {
            instance: id.clone(),
            generation: generation.clone(),
            stack: Vec::new(),
            inherited: Vec::new(),
        })
    }

    pub fn stop(&mut self, admin: Administrator, id: &InstanceId) -> Result<()> {
        self.set_enabled(admin, id, false)?;
        let installed = self.installed.get_mut(id).unwrap();
        installed.store_claimed = false;
        installed.worker = None;
        if let Some(old) = installed.generation.take() {
            old.cancel();
        }
        Ok(())
    }

    pub(crate) fn role_deleted(&mut self, guild: u64, role_id: u64) -> Result<usize> {
        let affected = self
            .installed
            .iter()
            .filter(|(id, installed)| id.guild == guild && installed.role_id == Some(role_id))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        if affected.is_empty() {
            return Ok(0);
        }

        let disabled = encode(&false)?;
        let changes = affected
            .iter()
            .map(|id| Change::Put {
                key: enabled_key(id),
                value: disabled.clone(),
            })
            .collect::<Vec<_>>();
        let persisted = self.db.apply(&changes);

        for id in &affected {
            if let Some(installed) = self.installed.get_mut(id) {
                installed.store_claimed = false;
                installed.worker = None;
                if let Some(generation) = installed.generation.take() {
                    generation.cancel();
                }
            }
        }
        self.bindings.retain(|_, selected| {
            if affected.contains(&selected.provider) {
                selected.token.cancel();
                false
            } else {
                true
            }
        });

        persisted?;
        Ok(affected.len())
    }

    pub fn unregister(&mut self, admin: Administrator, id: &InstanceId) -> Result<()> {
        self.manage(admin, id)?;
        let mut changes = vec![
            Change::Delete {
                key: plugin_key(id),
            },
            Change::Delete {
                key: enabled_key(id),
            },
        ];
        if let Some(role) = self.installed[id].role_id.filter(|role| *role != 0) {
            changes.push(Change::Put {
                key: role_cleanup_key(id.guild, role),
                value: Vec::new(),
            });
        }
        for prefix in [grant_prefix(id), config_prefix(id), kv_prefix(id)] {
            changes.extend(
                self.db
                    .scan_prefix(&prefix)?
                    .into_iter()
                    .map(|(key, _)| Change::Delete { key }),
            );
        }
        for (key, value) in self.db.scan_prefix(b"binding/")? {
            let provider: InstanceId = decode(&value)?;
            if provider == *id {
                changes.push(Change::Delete { key });
            }
        }
        self.db.apply(&changes)?;
        let installed = self.installed.remove(id).unwrap();
        if let Some(role) = installed.role_id.filter(|role| *role != 0) {
            self.pending_role_cleanup.push((id.guild, role));
            self.pending_role_cleanup.sort_unstable();
            self.pending_role_cleanup.dedup();
        }
        if let Some(generation) = installed.generation {
            generation.cancel();
        }
        self.bindings.retain(|_, selected| {
            if selected.provider == *id {
                selected.token.cancel();
                false
            } else {
                true
            }
        });
        Ok(())
    }

    pub fn select(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
        binding: Binding,
    ) -> Result<()> {
        let installed = self.manage(admin, id)?;
        ensure!(
            provides_binding(&installed.package, &binding),
            "plugin does not provide this binding"
        );
        let key = (id.guild, binding);
        if self
            .bindings
            .get(&key)
            .is_some_and(|selected| selected.provider == *id)
        {
            return Ok(());
        }
        self.db.apply(&[Change::Put {
            key: binding_key(id.guild, &key.1)?,
            value: encode(id)?,
        }])?;
        let selection = Selected {
            provider: id.clone(),
            token: CancellationToken::new(),
        };
        if let Some(old) = self.bindings.insert(key, selection) {
            old.token.cancel();
        }
        Ok(())
    }

    pub fn approve(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
        pattern: &str,
        version: Option<Version>,
    ) -> Result<Vec<String>> {
        admin.check(id.guild)?;
        let installed = self
            .installed
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("plugin is not installed"))?;
        let mut scopes: Vec<_> = self
            .catalog
            .scopes()
            .filter(|(scope, approval)| {
                version.is_none()
                    && *approval == Approval::GuildAdmin
                    && approval_scope_matches(pattern, scope)
                    && declares(&installed.package, scope)
            })
            .map(|(scope, _)| scope.to_owned())
            .collect();
        let mut custom_versions = BTreeMap::new();
        for ((guild, binding), selected) in &self.bindings {
            if *guild == id.guild && matches!(binding, Binding::Custom(_)) {
                let provider = &self.installed[&selected.provider].package;
                for (scope, contract) in &provider.manifest().custom_contracts {
                    if approval_scope_matches(pattern, scope)
                        && declares(&installed.package, scope)
                        && version
                            .as_ref()
                            .is_none_or(|expected| expected == &contract.version)
                    {
                        scopes.push(scope.clone());
                        custom_versions.insert(scope.clone(), contract.version.clone());
                    }
                }
            }
        }
        scopes.sort();
        scopes.dedup();
        ensure!(
            !scopes.is_empty(),
            "no declared scopes eligible for this approval"
        );
        let grants: Vec<_> = scopes
            .iter()
            .map(|scope| {
                let version = if custom_owner(scope).is_some() {
                    Some(
                        custom_versions
                            .get(scope)
                            .with_context(|| {
                                format!("custom API {scope} has no selected provider version")
                            })?
                            .clone(),
                    )
                } else {
                    None
                };
                Ok(grant(version, BTreeSet::new()))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut changes = Vec::new();
        let mut updates = Vec::new();
        for (scope, template) in scopes.iter().zip(&grants) {
            let current = installed.grants.get(scope);
            if current.is_some_and(|current| {
                current.version.as_ref() == template.version.as_ref() && current.origins.is_empty()
            }) {
                continue;
            }
            let mut grant = grant(template.version.clone(), template.origins.clone());
            grant.tools = template.tools.clone();
            if let Some(current) = current {
                grant.tools = current.tools.clone();
            }
            changes.push(Change::Put {
                key: grant_key(id, scope),
                value: encode(&StoredGrant {
                    version: grant.version.clone(),
                    origins: grant.origins.clone(),
                    tools: grant.tools.clone(),
                })?,
            });
            updates.push((scope.clone(), grant));
        }
        if !changes.is_empty() {
            self.db.apply(&changes)?;
        }
        for (scope, grant) in updates {
            let installed = self.installed.get_mut(id).unwrap();
            replace_grant(installed, &scope, grant);
        }
        Ok(scopes)
    }

    pub fn approve_bot_scopes(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
        pattern: &str,
    ) -> Result<Vec<String>> {
        ensure!(
            matches!(admin, Administrator::Bot),
            "Bot administrator approval is required"
        );
        let installed = self
            .installed
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("plugin is not installed"))?;
        let scopes = self
            .catalog
            .scopes()
            .filter(|(scope, approval)| {
                *approval == Approval::BotAdmin
                    && *scope != HTTP_SEND
                    && approval_scope_matches(pattern, scope)
                    && declares(&installed.package, scope)
            })
            .map(|(scope, _)| scope.to_owned())
            .collect::<Vec<_>>();
        ensure!(
            !scopes.is_empty(),
            "no declared Bot administrator scopes match this approval"
        );
        let mut changes = Vec::new();
        let mut updates = Vec::new();
        for scope in &scopes {
            let current = installed.grants.get(scope);
            if current.is_some_and(|grant| grant.version.is_none() && grant.origins.is_empty()) {
                continue;
            }
            let mut grant = grant(None, BTreeSet::new());
            if let Some(current) = current {
                grant.tools = current.tools.clone();
            }
            changes.push(Change::Put {
                key: grant_key(id, scope),
                value: encode(&StoredGrant {
                    version: grant.version.clone(),
                    origins: grant.origins.clone(),
                    tools: grant.tools.clone(),
                })?,
            });
            updates.push((scope.clone(), grant));
        }
        if !changes.is_empty() {
            self.db.apply(&changes)?;
        }
        for (scope, grant) in updates {
            let installed = self.installed.get_mut(id).unwrap();
            replace_grant(installed, &scope, grant);
        }
        Ok(scopes)
    }

    pub fn set_tool_grants(
        &mut self,
        admin: Administrator,
        caller: &InstanceId,
        tools: &[(String, String)],
    ) -> Result<()> {
        admin.check(caller.guild)?;
        let installed = self.manage(admin, caller)?;
        ensure!(
            declares(&installed.package, LM_TOOL_INVOKE)
                && installed.grants.contains_key(LM_TOOL_INVOKE),
            "caller must declare the LM Tool invoke scope"
        );
        ensure!(
            tools.len() <= MAX_LM_TOOL_GRANTS,
            "too many allowed LM Tools"
        );

        let mut allowed = BTreeSet::new();
        for (plugin, name) in tools {
            ensure!(valid_slug(plugin) && valid_slug(name), "invalid LM Tool ID");
            ensure!(
                allowed.insert((plugin.clone(), name.clone())),
                "duplicate LM Tool ID"
            );
            ensure!(
                self.installed.iter().any(|(id, installed)| {
                    id.guild == caller.guild
                        && installed.package.manifest().plugin.id == *plugin
                        && installed.package.manifest().tools.contains(name)
                        && installed.package.manifest().provide.contains(LM_TOOL_LIST)
                        && installed
                            .package
                            .manifest()
                            .provide
                            .contains(LM_TOOL_INVOKE)
                }),
                "LM Tool is not installed in this guild"
            );
        }

        let current = self.installed[caller].grants.get(LM_TOOL_INVOKE).unwrap();
        let mut replacement = grant(current.version.clone(), current.origins.clone());
        replacement.tools = allowed;
        self.db.apply(&[Change::Put {
            key: grant_key(caller, LM_TOOL_INVOKE),
            value: encode(&StoredGrant {
                version: replacement.version.clone(),
                origins: replacement.origins.clone(),
                tools: replacement.tools.clone(),
            })?,
        }])?;
        replace_grant(
            self.installed.get_mut(caller).unwrap(),
            LM_TOOL_INVOKE,
            replacement,
        );
        Ok(())
    }

    pub fn tool_grants(
        &self,
        admin: Administrator,
        caller: &InstanceId,
    ) -> Result<Vec<(String, String)>> {
        let installed = self.manage(admin, caller)?;
        Ok(installed
            .grants
            .get(LM_TOOL_INVOKE)
            .map(|grant| grant.tools.iter().cloned().collect())
            .unwrap_or_default())
    }

    pub(crate) fn create_chat_session(
        &mut self,
        context: &CallContext,
        route: &Route,
        provider_session: String,
        idle_ttl_ms: u64,
    ) -> Result<String, AccessError> {
        if provider_session.is_empty() || provider_session.len() > 256 || idle_ttl_ms == 0 {
            return Err(AccessError::InvalidResult);
        }
        let selected = self
            .bindings
            .get(&(context.instance.guild, Binding::LmChat))
            .filter(|selected| selected.provider == *route.provider.instance())
            .ok_or(AccessError::Expired)?;
        let now = Instant::now();
        self.chat_sessions.retain(|_, session| {
            now.saturating_duration_since(session.last_used) < session.idle_ttl
                && !session.owner_token.is_cancelled()
                && !session.provider_token.is_cancelled()
                && !session.binding_token.is_cancelled()
        });
        if self.chat_sessions.len() >= MAX_LM_CHAT_SESSIONS {
            return Err(AccessError::Limit);
        }

        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| AccessError::Internal)?;
        let id = hex(&bytes);
        if self.chat_sessions.contains_key(&id) {
            return Err(AccessError::Internal);
        }
        self.chat_sessions.insert(
            id.clone(),
            ChatSession {
                owner: context.instance.clone(),
                owner_generation: context.activation(),
                owner_token: context.generation.token.clone(),
                provider: route.provider.instance.clone(),
                provider_generation: route.provider.activation(),
                provider_token: route.provider.generation.token.clone(),
                provider_session,
                binding_token: selected.token.clone(),
                idle_ttl: Duration::from_millis(idle_ttl_ms),
                last_used: now,
            },
        );
        Ok(id)
    }

    pub(crate) fn chat_session_route(
        &mut self,
        context: &CallContext,
        scope: &str,
        session_id: &str,
    ) -> Result<(Route, String), AccessError> {
        let session = self
            .chat_sessions
            .get(session_id)
            .ok_or(AccessError::NotFound)?;
        if session.owner != context.instance || session.owner_generation != context.activation() {
            return Err(AccessError::NotFound);
        }

        let route = self.route(context, scope)?.0;
        let now = Instant::now();
        let session = self
            .chat_sessions
            .get_mut(session_id)
            .ok_or(AccessError::NotFound)?;
        if now.saturating_duration_since(session.last_used) >= session.idle_ttl
            || session.owner_token.is_cancelled()
            || session.provider_token.is_cancelled()
            || session.binding_token.is_cancelled()
            || session.provider != *route.provider.instance()
            || session.provider_generation != route.provider.activation()
        {
            self.chat_sessions.remove(session_id);
            return Err(AccessError::NotFound);
        }
        session.last_used = now;
        Ok((route, session.provider_session.clone()))
    }

    pub(crate) fn close_chat_session(
        &mut self,
        context: &CallContext,
        session_id: &str,
    ) -> Result<(), AccessError> {
        let session = self
            .chat_sessions
            .get(session_id)
            .ok_or(AccessError::NotFound)?;
        if session.owner != context.instance || session.owner_generation != context.activation() {
            return Err(AccessError::NotFound);
        }
        self.chat_sessions.remove(session_id);
        Ok(())
    }

    pub(crate) fn chat_channel_access(
        &self,
        context: &CallContext,
    ) -> Result<(Arc<dyn DiscordBackend>, u64, Access), AccessError> {
        let (access, _) = self.check(context, context.instance.guild, LM_CHAT_MESSAGE_LIST)?;
        let installed = self.running(context)?;
        let role = installed.role_id.ok_or(AccessError::NotFound)?;
        let backend = self.discord.clone().ok_or(AccessError::NotFound)?;
        Ok((backend, role, access))
    }

    pub fn approve_http(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
        origins: &[&str],
    ) -> Result<()> {
        ensure!(
            matches!(admin, Administrator::Bot),
            "HTTP send requires Bot administrator approval"
        );
        let origins = origins
            .iter()
            .map(|input| parse_origin(input))
            .collect::<Result<BTreeSet<_>>>()?;
        ensure!(!origins.is_empty(), "HTTP send requires an allowed origin");
        let installed = self.manage(admin, id)?;
        ensure!(
            declares(&installed.package, HTTP_SEND),
            "HTTP send was not declared"
        );
        let grant = grant(None, origins);
        self.db.apply(&[Change::Put {
            key: grant_key(id, HTTP_SEND),
            value: encode(&StoredGrant {
                version: grant.version.clone(),
                origins: grant.origins.clone(),
                tools: grant.tools.clone(),
            })?,
        }])?;
        replace_grant(self.installed.get_mut(id).unwrap(), HTTP_SEND, grant);
        Ok(())
    }

    pub fn configure_plugin_access(
        &mut self,
        admin: Administrator,
        id: &InstanceId,
        origins: &[String],
        scopes: &[String],
    ) -> Result<()> {
        ensure!(
            matches!(admin, Administrator::Bot),
            "Bot administrator approval is required"
        );
        let installed = self.manage(admin, id)?;
        let mut eligible = BTreeMap::new();
        for (scope, approval) in self.catalog.scopes() {
            if matches!(approval, Approval::GuildAdmin | Approval::BotAdmin)
                && scope != HTTP_SEND
                && declares(&installed.package, scope)
            {
                eligible.insert(scope.to_owned(), None);
            }
        }
        for ((guild, binding), selected) in &self.bindings {
            if *guild != id.guild || !matches!(binding, Binding::Custom(_)) {
                continue;
            }
            let provider = &self.installed[&selected.provider].package;
            for (scope, contract) in &provider.manifest().custom_contracts {
                if declares(&installed.package, scope) {
                    eligible.insert(scope.clone(), Some(contract.version.clone()));
                }
            }
        }
        let mut desired = BTreeMap::new();
        for scope in scopes {
            let version = eligible
                .get(scope)
                .cloned()
                .with_context(|| format!("scope `{scope}` is not manually configurable"))?;
            ensure!(
                desired.insert(scope.clone(), version).is_none(),
                "duplicate scope `{scope}`"
            );
        }
        let origins = origins
            .iter()
            .map(|origin| parse_origin(origin))
            .collect::<Result<BTreeSet<_>>>()?;
        ensure!(
            origins.is_empty() || declares(&installed.package, HTTP_SEND),
            "HTTP send was not declared"
        );
        let declared_origins = installed
            .package
            .manifest()
            .http_origins()
            .iter()
            .map(|origin| parse_origin(origin))
            .collect::<Result<BTreeSet<_>>>()?;
        ensure!(
            origins.is_subset(&declared_origins),
            "許可するHTTP OriginはPlugin Manifestに宣言されている必要があります"
        );

        let mut changes = Vec::new();
        let mut replace = Vec::new();
        let mut remove = Vec::new();
        for scope in eligible.keys() {
            let current = installed.grants.get(scope);
            if let Some(version) = desired.get(scope) {
                if current.is_some_and(|grant| grant.version.as_ref() == version.as_ref()) {
                    continue;
                }
                let mut grant = grant(version.clone(), BTreeSet::new());
                if let Some(current) = current {
                    grant.tools = current.tools.clone();
                }
                changes.push(Change::Put {
                    key: grant_key(id, scope),
                    value: encode(&StoredGrant {
                        version: grant.version.clone(),
                        origins: grant.origins.clone(),
                        tools: grant.tools.clone(),
                    })?,
                });
                replace.push((scope.clone(), grant));
            } else if current.is_some() {
                changes.push(Change::Delete {
                    key: grant_key(id, scope),
                });
                remove.push(scope.clone());
            }
        }
        for scope in installed.grants.keys().filter(|scope| {
            custom_owner(scope.as_str()).is_some() && !eligible.contains_key(scope.as_str())
        }) {
            changes.push(Change::Delete {
                key: grant_key(id, scope),
            });
            remove.push(scope.clone());
        }
        let current_origins = installed.grants.get(HTTP_SEND).map(|grant| &grant.origins);
        if origins.is_empty() {
            if current_origins.is_some() {
                changes.push(Change::Delete {
                    key: grant_key(id, HTTP_SEND),
                });
                remove.push(HTTP_SEND.to_owned());
            }
        } else if current_origins != Some(&origins) {
            let grant = grant(None, origins);
            changes.push(Change::Put {
                key: grant_key(id, HTTP_SEND),
                value: encode(&StoredGrant {
                    version: grant.version.clone(),
                    origins: grant.origins.clone(),
                    tools: grant.tools.clone(),
                })?,
            });
            replace.push((HTTP_SEND.to_owned(), grant));
        }
        if changes.is_empty() {
            return Ok(());
        }
        self.db.apply(&changes)?;
        let installed = self.installed.get_mut(id).unwrap();
        for scope in remove {
            if let Some(old) = installed.grants.remove(&scope) {
                old.token.cancel();
            }
        }
        for (scope, grant) in replace {
            replace_grant(installed, &scope, grant);
        }
        Ok(())
    }

    pub fn revoke(&mut self, admin: Administrator, id: &InstanceId, scope: &str) -> Result<()> {
        self.manage(admin, id)?;
        let stop_sockets = self.installed.get(id).is_some_and(|installed| {
            installed.package.socket_scopes().contains(scope)
                && installed.grants.contains_key(scope)
        });
        let mut changes = vec![Change::Delete {
            key: grant_key(id, scope),
        }];
        if stop_sockets {
            changes.push(Change::Put {
                key: enabled_key(id),
                value: encode(&false)?,
            });
        }
        self.db.apply(&changes)?;
        let installed = self.installed.get_mut(id).unwrap();
        if let Some(old) = installed.grants.remove(scope) {
            old.token.cancel();
        }
        if stop_sockets {
            installed.store_claimed = false;
            installed.worker = None;
            if let Some(generation) = installed.generation.take() {
                generation.cancel();
            }
        }
        Ok(())
    }

    pub fn authorize_core(
        &self,
        context: &CallContext,
        guild: u64,
        scope: &str,
    ) -> Result<Access, AccessError> {
        if !scope.starts_with("core.") || scope == HTTP_SEND {
            return Err(AccessError::Denied);
        }
        self.check(context, guild, scope).map(|(access, _)| access)
    }

    pub fn authorize_http(
        &self,
        context: &CallContext,
        destination: &Url,
    ) -> Result<Access, AccessError> {
        let (access, grant) = self.check(context, context.instance.guild, HTTP_SEND)?;
        if !matches!(destination.scheme(), "http" | "https")
            || !destination.username().is_empty()
            || destination.password().is_some()
            || !grant
                .origins
                .contains(&destination.origin().ascii_serialization())
        {
            return Err(AccessError::Denied);
        }
        Ok(access)
    }

    pub(crate) fn active_command_definitions(&self, guild: u64) -> Vec<(String, CommandSpec)> {
        self.installed
            .iter()
            .filter(|(id, installed)| {
                id.guild == guild
                    && installed
                        .generation
                        .as_ref()
                        .is_some_and(|generation| !generation.is_cancelled())
            })
            .filter_map(|(id, installed)| {
                installed
                    .package
                    .manifest()
                    .command
                    .as_ref()
                    .map(|definition| (id.plugin.id().to_owned(), definition.clone()))
            })
            .collect()
    }

    pub(crate) fn command_guilds(&self) -> BTreeSet<u64> {
        self.installed
            .iter()
            .filter(|(_, installed)| {
                installed
                    .generation
                    .as_ref()
                    .is_some_and(|generation| !generation.is_cancelled())
                    && installed.package.manifest().command.is_some()
            })
            .map(|(id, _)| id.guild)
            .chain(self.commands.keys().map(|(guild, _)| *guild))
            .collect()
    }

    pub(crate) fn guilds_for_command_sync(&self) -> BTreeSet<u64> {
        self.command_guilds()
            .union(&self.gateway_guilds)
            .copied()
            .collect()
    }

    pub(crate) fn set_gateway_guilds(&mut self, guilds: impl IntoIterator<Item = u64>) {
        self.gateway_guilds = guilds.into_iter().filter(|guild| *guild != 0).collect();
    }

    pub(crate) fn update_gateway_guild(&mut self, guild: u64, joined: bool) {
        if guild == 0 {
            return;
        }
        if joined {
            self.gateway_guilds.insert(guild);
        } else {
            self.gateway_guilds.remove(&guild);
        }
    }

    pub(crate) fn command_route(
        &self,
        guild: u64,
        root: &str,
        command_id: u64,
    ) -> Result<Route, AccessError> {
        let managed = self
            .commands
            .get(&(guild, root.to_owned()))
            .filter(|command| command.id == command_id)
            .ok_or(AccessError::NotFound)?;
        let mut matches = self.installed.iter().filter(|(id, installed)| {
            id.guild == guild
                && id.plugin.id() == root
                && installed
                    .generation
                    .as_ref()
                    .is_some_and(|generation| !generation.is_cancelled())
                && installed
                    .package
                    .manifest()
                    .command
                    .as_ref()
                    .is_some_and(|definition| definition == &managed.definition)
        });
        let (provider_id, installed) = matches.next().ok_or(AccessError::NotFound)?;
        if matches.next().is_some() {
            return Err(AccessError::Cycle);
        }
        let generation = installed.generation.as_ref().ok_or(AccessError::Expired)?;
        Ok(Route {
            access: Access {
                tokens: vec![generation.token.clone()],
                observed_channels: generation.observed_channels.clone(),
            },
            provider: CallContext {
                instance: provider_id.clone(),
                generation: generation.clone(),
                stack: Vec::new(),
                inherited: Vec::new(),
            },
            package: Arc::clone(&installed.package),
        })
    }

    pub(crate) fn save_command(
        &mut self,
        guild: u64,
        root: String,
        id: u64,
        definition: CommandSpec,
    ) -> Result<(), AccessError> {
        if id == 0 || !super::manifest::valid_command_name(&root) {
            return Err(AccessError::InvalidArgument);
        }
        definition
            .check()
            .map_err(|_| AccessError::InvalidArgument)?;
        let key = (guild, root.clone());
        self.db
            .apply(&[Change::Put {
                key: command_key(key.0, &key.1),
                value: encode(&StoredCommand {
                    guild: key.0,
                    root: key.1.clone(),
                    id,
                    definition: definition.clone(),
                })
                .map_err(|_| AccessError::Internal)?,
            }])
            .map_err(|_| AccessError::Internal)?;
        self.commands.insert(key, ManagedCommand { id, definition });
        Ok(())
    }

    pub(crate) fn remove_command(&mut self, guild: u64, root: &str) -> Result<(), AccessError> {
        let key = (guild, root.to_owned());
        if !self.commands.contains_key(&key) {
            return Ok(());
        }
        self.db
            .apply(&[Change::Delete {
                key: command_key(key.0, &key.1),
            }])
            .map_err(|_| AccessError::Internal)?;
        self.commands.remove(&key);
        Ok(())
    }

    pub(crate) fn command_sync_lock(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.command_sync.clone()
    }

    pub(crate) fn pending_role_cleanup(&self) -> Vec<(u64, u64)> {
        self.pending_role_cleanup.clone()
    }

    pub(crate) fn queue_role_cleanup(&mut self, guild: u64, role: u64) -> Result<()> {
        ensure!(guild != 0 && role != 0, "invalid Discord Role identity");
        self.db.apply(&[Change::Put {
            key: role_cleanup_key(guild, role),
            value: Vec::new(),
        }])?;
        self.pending_role_cleanup.push((guild, role));
        self.pending_role_cleanup.sort_unstable();
        self.pending_role_cleanup.dedup();
        Ok(())
    }

    pub(crate) fn finish_role_cleanup(&mut self, guild: u64, role: u64) -> Result<()> {
        self.db.apply(&[
            Change::Delete {
                key: role_cleanup_key(guild, role),
            },
            Change::Delete {
                key: legacy_role_cleanup_key(guild, role),
            },
        ])?;
        self.pending_role_cleanup
            .retain(|pending| *pending != (guild, role));
        Ok(())
    }

    pub fn route_typed(&self, context: &CallContext, scope: &str) -> Result<Route, AccessError> {
        if self.catalog.approval(scope).is_none() {
            return Err(AccessError::NotFound);
        }
        self.route(context, scope).map(|(route, _)| route)
    }

    pub(crate) fn tool_list_routes(
        &self,
        context: &CallContext,
    ) -> Result<Vec<(Route, BTreeSet<String>)>, AccessError> {
        let guild = context.instance.guild;
        let (mut access, _) = self.check(context, guild, LM_TOOL_LIST)?;
        let (invoke_access, grant) = self.check(context, guild, LM_TOOL_INVOKE)?;
        if !access.extend(&invoke_access) {
            return Err(AccessError::Limit);
        }

        let mut providers = BTreeMap::<String, (Route, BTreeSet<String>)>::new();
        for (plugin, name) in &grant.tools {
            let route = match self.tool_route_with_access(context, access.clone(), plugin, name) {
                Ok(route) => route,
                // A cyclic candidate is unavailable to this caller, but must not hide other tools.
                Err(AccessError::NotFound | AccessError::Cycle) => continue,
                Err(error) => return Err(error),
            };
            providers
                .entry(plugin.clone())
                .or_insert_with(|| (route, BTreeSet::new()))
                .1
                .insert(name.clone());
        }
        Ok(providers.into_values().collect())
    }

    pub(crate) fn tool_route(
        &self,
        context: &CallContext,
        plugin: &str,
        name: &str,
    ) -> Result<Route, AccessError> {
        let (access, grant) = self.check(context, context.instance.guild, LM_TOOL_INVOKE)?;
        if !grant.tools.contains(&(plugin.to_owned(), name.to_owned())) {
            return Err(AccessError::Denied);
        }
        self.tool_route_with_access(context, access, plugin, name)
    }

    fn tool_route_with_access(
        &self,
        caller: &CallContext,
        mut access: Access,
        plugin: &str,
        name: &str,
    ) -> Result<Route, AccessError> {
        let mut providers = self.installed.iter().filter(|(id, installed)| {
            id.guild == caller.instance.guild
                && id.plugin.id == plugin
                && installed
                    .generation
                    .as_ref()
                    .is_some_and(|generation| !generation.is_cancelled())
                && installed
                    .package
                    .manifest()
                    .tools
                    .iter()
                    .any(|tool| tool == name)
                && installed.package.manifest().provide.contains(LM_TOOL_LIST)
                && installed
                    .package
                    .manifest()
                    .provide
                    .contains(LM_TOOL_INVOKE)
        });
        let Some((provider_id, target)) = providers.next() else {
            return Err(AccessError::NotFound);
        };
        if providers.next().is_some() {
            return Err(AccessError::NotFound);
        }
        if caller.stack.len() >= MAX_CALL_DEPTH
            || caller.instance == *provider_id
            || caller.stack.contains(provider_id)
        {
            return Err(AccessError::Cycle);
        }

        let generation = target.generation.as_ref().ok_or(AccessError::NotFound)?;
        let mut stack = caller.stack.clone();
        stack.push(caller.instance.clone());
        let provider = CallContext {
            instance: provider_id.clone(),
            generation: generation.clone(),
            stack,
            inherited: access.tokens.clone(),
        };
        access.tokens.push(generation.token.clone());
        Ok(Route {
            access,
            provider,
            package: Arc::clone(&target.package),
        })
    }

    pub fn route_custom(
        &self,
        context: &CallContext,
        scope: &str,
        version: &Version,
        payload: &[u8],
    ) -> Result<CustomRoute, AccessError> {
        if custom_owner(scope).is_none() {
            return Err(AccessError::NotFound);
        }
        let (route, grant) = self.route(context, scope)?;
        let contract = &route.package.manifest().custom_contracts[scope];
        if &contract.version != version || grant.version.as_ref() != Some(version) {
            return Err(AccessError::SchemaVersion);
        }
        contract
            .request
            .validate(payload)
            .map_err(|_| AccessError::InvalidPayload)?;
        Ok(CustomRoute {
            route,
            scope: scope.to_owned(),
        })
    }

    fn route(&self, caller: &CallContext, scope: &str) -> Result<(Route, &Grant), AccessError> {
        let guild = caller.instance.guild;
        let (mut access, grant) = self.check(caller, guild, scope)?;
        let binding = Binding::for_scope(scope).ok_or(AccessError::NotFound)?;
        let selected = self
            .bindings
            .get(&(guild, binding))
            .ok_or(AccessError::NotFound)?;
        let target = &self.installed[&selected.provider];
        let generation = target.generation.as_ref().ok_or(AccessError::NotFound)?;
        if !target.package.manifest().provides().contains(scope) {
            return Err(AccessError::NotFound);
        }
        if caller.stack.len() >= MAX_CALL_DEPTH
            || caller.instance == selected.provider
            || caller.stack.contains(&selected.provider)
        {
            return Err(AccessError::Cycle);
        }
        let mut stack = caller.stack.clone();
        stack.push(caller.instance.clone());
        access.tokens.push(selected.token.clone());
        let provider = CallContext {
            instance: selected.provider.clone(),
            generation: generation.clone(),
            stack,
            inherited: access.tokens.clone(),
        };
        access.tokens.push(generation.token.clone());
        Ok((
            Route {
                access,
                provider,
                package: Arc::clone(&target.package),
            },
            grant,
        ))
    }

    fn set_enabled(&self, admin: Administrator, id: &InstanceId, enabled: bool) -> Result<()> {
        let installed = self.manage(admin, id)?;
        if installed.generation.is_some() != enabled {
            self.db.apply(&[Change::Put {
                key: enabled_key(id),
                value: encode(&enabled)?,
            }])?;
        }
        Ok(())
    }

    fn manage(&self, admin: Administrator, id: &InstanceId) -> Result<&Installed> {
        admin.check(id.guild)?;
        self.installed
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("plugin is not installed"))
    }

    fn running(&self, context: &CallContext) -> Result<&Installed, AccessError> {
        let installed = self
            .installed
            .get(&context.instance)
            .ok_or(AccessError::Expired)?;
        if !installed
            .generation
            .as_ref()
            .is_some_and(|generation| Arc::ptr_eq(generation, &context.generation))
            || context.generation.is_cancelled()
            || !live(&context.inherited)
        {
            return Err(AccessError::Expired);
        }
        Ok(installed)
    }

    fn check(
        &self,
        context: &CallContext,
        guild: u64,
        scope: &str,
    ) -> Result<(Access, &Grant), AccessError> {
        if context.instance.guild != guild {
            return Err(AccessError::Denied);
        }
        let installed = self.running(context)?;
        if !declares(&installed.package, scope) {
            return Err(AccessError::Undeclared);
        }
        let grant = installed.grants.get(scope).ok_or(AccessError::Denied)?;
        let mut tokens = context.inherited.clone();
        tokens.push(context.generation.token.clone());
        tokens.push(grant.token.clone());
        Ok((
            Access {
                tokens,
                observed_channels: context.generation.observed_channels.clone(),
            },
            grant,
        ))
    }
}

impl Drop for Registry {
    fn drop(&mut self) {
        for installed in self.installed.values() {
            if let Some(generation) = &installed.generation {
                generation.cancel();
            }
        }
    }
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(value, &mut bytes)?;
    Ok(bytes)
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(ciborium::de::from_reader(bytes)?)
}

fn migrate_legacy_state(db: &mut dyn Database) -> Result<Vec<(u64, u64)>> {
    let mut ids = BTreeSet::new();
    let mut roles = BTreeSet::new();
    let mut changes = Vec::new();
    for (key, value) in db.scan_prefix(b"legacy-role-cleanup/")? {
        ensure!(value.is_empty(), "legacy role cleanup record has a value");
        let role = parse_legacy_role_cleanup_key(&key)?;
        roles.insert(role);
        changes.extend([
            Change::Delete { key },
            Change::Put {
                key: role_cleanup_key(role.0, role.1),
                value: Vec::new(),
            },
        ]);
    }
    for (key, value) in db.scan_prefix(b"plugin-role-cleanup/")? {
        ensure!(value.is_empty(), "plugin role cleanup record has a value");
        roles.insert(parse_role_cleanup_key(&key)?);
    }
    for (key, value) in db.scan_prefix(b"plugin/")? {
        let stored: StoredPlugin = decode(&value).context("decode stored plugin")?;
        if stored.identity.id != "command-router"
            || !super::package::is_legacy_command_router(&stored.package)?
        {
            continue;
        }
        let id = InstanceId {
            guild: stored.guild,
            plugin: stored.identity,
        };
        ids.insert(id.clone());
        changes.extend([
            Change::Delete { key },
            Change::Delete {
                key: enabled_key(&id),
            },
        ]);
        for prefix in [grant_prefix(&id), config_prefix(&id), kv_prefix(&id)] {
            changes.extend(
                db.scan_prefix(&prefix)?
                    .into_iter()
                    .map(|(key, _)| Change::Delete { key }),
            );
        }
        if let Some(role) = stored.role_id.filter(|role| *role != 0) {
            roles.insert((id.guild, role));
            changes.push(Change::Put {
                key: role_cleanup_key(id.guild, role),
                value: Vec::new(),
            });
        }
    }
    if !ids.is_empty() {
        for (key, value) in db.scan_prefix(b"binding/")? {
            let provider: InstanceId = decode(&value).context("decode stored binding")?;
            if ids.contains(&provider) {
                changes.push(Change::Delete { key });
            }
        }
    }
    if !changes.is_empty() {
        db.apply(&changes)?;
    }
    Ok(roles.into_iter().collect())
}

fn role_cleanup_key(guild: u64, role: u64) -> Vec<u8> {
    format!("plugin-role-cleanup/{guild}/{role}").into_bytes()
}

fn parse_role_cleanup_key(key: &[u8]) -> Result<(u64, u64)> {
    let key = std::str::from_utf8(key)?;
    let mut parts = key.split('/');
    ensure!(
        parts.next() == Some("plugin-role-cleanup"),
        "invalid plugin role cleanup key"
    );
    let guild = parts
        .next()
        .context("missing guild in plugin role cleanup key")?
        .parse()?;
    let role = parts
        .next()
        .context("missing role in plugin role cleanup key")?
        .parse()?;
    ensure!(
        parts.next().is_none() && guild != 0 && role != 0,
        "invalid plugin role cleanup identity"
    );
    Ok((guild, role))
}

fn legacy_role_cleanup_key(guild: u64, role: u64) -> Vec<u8> {
    format!("legacy-role-cleanup/{guild}/{role}").into_bytes()
}

fn parse_legacy_role_cleanup_key(key: &[u8]) -> Result<(u64, u64)> {
    let key = std::str::from_utf8(key)?;
    let mut parts = key.split('/');
    ensure!(
        parts.next() == Some("legacy-role-cleanup"),
        "invalid legacy role cleanup key"
    );
    let guild = parts
        .next()
        .context("missing guild in legacy role cleanup key")?
        .parse()?;
    let role = parts
        .next()
        .context("missing role in legacy role cleanup key")?
        .parse()?;
    ensure!(
        parts.next().is_none() && guild != 0 && role != 0,
        "invalid legacy role cleanup identity"
    );
    Ok((guild, role))
}

pub(crate) fn instance_key(id: &InstanceId) -> String {
    format!(
        "{}/{}/{}/{}",
        id.guild,
        id.plugin.id(),
        id.plugin.version(),
        hex(id.plugin.sha256())
    )
}

fn plugin_key(id: &InstanceId) -> Vec<u8> {
    format!("plugin/{}", instance_key(id)).into_bytes()
}

fn enabled_key(id: &InstanceId) -> Vec<u8> {
    format!("enabled/{}", instance_key(id)).into_bytes()
}

fn grant_prefix(id: &InstanceId) -> Vec<u8> {
    format!("grant/{}/", instance_key(id)).into_bytes()
}

fn grant_key(id: &InstanceId, scope: &str) -> Vec<u8> {
    let mut key = grant_prefix(id);
    key.extend_from_slice(scope.as_bytes());
    key
}

fn config_prefix(id: &InstanceId) -> Vec<u8> {
    format!("config/{}/", instance_key(id)).into_bytes()
}

fn kv_prefix(id: &InstanceId) -> Vec<u8> {
    format!("kv/{}/", instance_key(id)).into_bytes()
}

fn command_key(guild: u64, root: &str) -> Vec<u8> {
    format!("command/{guild}/{}", hex(root.as_bytes())).into_bytes()
}

fn binding_key(guild: u64, binding: &Binding) -> Result<Vec<u8>> {
    Ok(format!("binding/{guild}/{}", hex(&serde_json::to_vec(binding)?)).into_bytes())
}

fn parse_binding_key(key: &[u8]) -> Result<(u64, Binding)> {
    let key = std::str::from_utf8(key)?;
    let mut parts = key.splitn(3, '/');
    ensure!(parts.next() == Some("binding"), "invalid binding key");
    let guild = parts.next().context("missing binding guild")?.parse()?;
    let encoded = parts.next().context("missing binding name")?;
    let binding = serde_json::from_slice(&unhex(encoded)?)?;
    Ok((guild, binding))
}

fn parse_scoped_key(key: &[u8], prefix: &[u8]) -> Result<(InstanceId, String)> {
    let key = std::str::from_utf8(key)?;
    let key = key
        .strip_prefix(std::str::from_utf8(prefix)?)
        .context("invalid scoped record key")?;
    let (instance, scope) = key.rsplit_once('/').context("missing scope in key")?;
    ensure!(!scope.is_empty(), "empty scope in key");
    Ok((parse_instance_key(instance)?, scope.to_owned()))
}

fn parse_instance_from_key(key: &[u8], prefix: &[u8]) -> Result<InstanceId> {
    let key = std::str::from_utf8(key)?;
    let key = key
        .strip_prefix(std::str::from_utf8(prefix)?)
        .context("invalid plugin data key")?;
    let mut parts = key.split('/');
    let guild = parts.next().context("missing plugin guild")?.parse()?;
    let id = parts.next().context("missing plugin id")?.to_owned();
    let version = parts.next().context("missing plugin version")?.parse()?;
    let sha256: [u8; 32] = unhex(parts.next().context("missing plugin hash")?)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid plugin hash"))?;
    Ok(InstanceId {
        guild,
        plugin: Identity {
            id,
            version,
            sha256,
        },
    })
}

fn parse_instance_key(key: &str) -> Result<InstanceId> {
    parse_instance_from_key(key.as_bytes(), b"")
}

fn unhex(text: &str) -> Result<Vec<u8>> {
    ensure!(text.len().is_multiple_of(2), "odd hex key length");
    text.as_bytes()
        .chunks_exact(2)
        .map(|pair| {
            let digit = |byte| match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                _ => None,
            };
            let high = digit(pair[0]).context("invalid hex key")?;
            let low = digit(pair[1]).context("invalid hex key")?;
            Ok(high * 16 + low)
        })
        .collect()
}

fn provides_binding(package: &Package, binding: &Binding) -> bool {
    package
        .manifest()
        .provides()
        .iter()
        .any(|scope| Binding::for_scope(scope).as_ref() == Some(binding))
}

fn declares(package: &Package, scope: &str) -> bool {
    package
        .manifest()
        .uses()
        .iter()
        .any(|pattern| scope_matches(pattern, scope))
}

fn valid_stored_grant(
    catalog: &Catalog,
    package: &Package,
    scope: &str,
    stored: &StoredGrant,
) -> bool {
    validate_stored_grant(catalog, package, scope, stored).is_ok()
}

fn validate_stored_grant(
    catalog: &Catalog,
    package: &Package,
    scope: &str,
    stored: &StoredGrant,
) -> Result<()> {
    ensure!(declares(package, scope), "stored grant was not declared");
    ensure!(
        match catalog.approval(scope) {
            Some(Approval::BotAdmin) => stored.version.is_none() && !stored.origins.is_empty(),
            Some(_) => stored.version.is_none() && stored.origins.is_empty(),
            None => {
                custom_owner(scope).is_some()
                    && stored.version.is_some()
                    && stored.origins.is_empty()
            }
        },
        "invalid stored grant"
    );
    ensure!(
        scope == "extension.lm.tool.invoke" || stored.tools.is_empty(),
        "tool constraints are only valid for the LM Tool invoke grant"
    );
    ensure!(
        stored
            .tools
            .iter()
            .all(|(plugin, name)| valid_slug(plugin) && valid_slug(name)),
        "invalid stored tool constraint"
    );
    Ok(())
}

fn grant(version: Option<Version>, origins: BTreeSet<String>) -> Grant {
    Grant {
        version,
        origins,
        tools: BTreeSet::new(),
        token: CancellationToken::new(),
    }
}

fn replace_grant(installed: &mut Installed, scope: &str, grant: Grant) {
    if let Some(old) = installed.grants.insert(scope.to_owned(), grant) {
        old.token.cancel();
    }
}

fn parse_origin(input: &str) -> Result<String> {
    let url = Url::parse(input)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none(),
        "allow a single HTTP or HTTPS origin"
    );
    Ok(url.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

    use futures_util::future::BoxFuture;
    use sha2::Digest as _;
    use tempfile::tempdir;
    use tokio::sync::{broadcast, mpsc, oneshot};
    use tokio_util::sync::CancellationToken;
    use wasm_encoder::{ComponentSection, CustomSection};

    use super::*;
    use crate::plugin::database::Change;
    use crate::plugin::discord_api::{
        AttachmentDownload, ChannelAccess, GatewayEventEnvelope, GatewayEventSource, GuildMessage,
        InteractionAction, InteractionDownload, MessageEdit, MessageReaction, OutboundMessage,
        ProfileImageDownload, ProfileImageSource, ReactionEmoji,
    };
    use crate::plugin::discord_permissions::{
        EffectivePermissions, ModerationContext, RolePermissions,
    };
    use crate::plugin::discord_voice::{
        VoiceAudioFrame, VoiceAudioReceive, VoiceBackend, VoiceConnectionInfo, VoiceOwner,
        VoiceSendPipe,
    };
    use crate::plugin::execution::wit::nelfie::api::common::CallError;
    use crate::plugin::execution::wit::nelfie::api::discord_types::{
        Attachment, ButtonTarget, Channel, ChannelKind, CommandChoiceValue,
        CommandDefinition as ApiCommandDefinition, DiscordError, Embed, Guild, Member,
        MemberProfileImageKind, Message, MessageBody, ProfileImageKind, ThreadKind, UpstreamError,
        User, UserProfile, VoiceState,
    };
    use twilight_gateway::Event as GatewayEvent;
    use twilight_model::application::interaction::Interaction as GatewayInteraction;
    use twilight_model::gateway::Intents;
    use twilight_model::gateway::payload::incoming::InteractionCreate;
    use twilight_model::gateway::payload::incoming::{
        MessageCreate, MessageDelete, ThreadDelete, VoiceStateUpdate,
    };
    use twilight_model::guild::Permissions;
    use twilight_model::id::Id;

    fn visible_interaction_text(text: Option<String>, embeds: Option<&[Embed]>) -> Option<String> {
        text.filter(|text| !text.is_empty()).or_else(|| {
            let descriptions = embeds?
                .iter()
                .filter_map(|embed| embed.description.as_deref())
                .collect::<Vec<_>>();
            (!descriptions.is_empty()).then(|| descriptions.join("\n"))
        })
    }

    async fn read_voicevox_request(
        stream: &mut tokio::net::TcpStream,
    ) -> Result<(String, String, Vec<u8>)> {
        use tokio::io::AsyncReadExt;

        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            bytes.push(
                stream
                    .read_u8()
                    .await
                    .context("reading VOICEVOX request headers")?,
            );
            anyhow::ensure!(bytes.len() < 16 * 1024, "HTTP headers exceed fixture limit");
        }
        let header_len = bytes.len();
        let headers = String::from_utf8_lossy(&bytes);
        let request_line = headers.lines().next().unwrap_or_default().to_owned();
        let content_type = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-type")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while bytes.len() < header_len + content_length {
            bytes.push(
                stream
                    .read_u8()
                    .await
                    .context("reading VOICEVOX request body")?,
            );
            anyhow::ensure!(bytes.len() < 64 * 1024, "HTTP body exceeds fixture limit");
        }
        Ok((request_line, content_type, bytes[header_len..].to_vec()))
    }

    async fn read_voicevox_query(
        stream: &mut tokio::net::TcpStream,
        origin: &str,
    ) -> Result<String> {
        let (request_line, _, body) = read_voicevox_request(stream).await?;
        anyhow::ensure!(request_line.starts_with("POST /audio_query?"));
        anyhow::ensure!(body.is_empty());
        let target = request_line
            .split_whitespace()
            .nth(1)
            .context("missing audio_query target")?;
        Url::parse(&format!("{origin}{target}"))?
            .query_pairs()
            .find(|(key, _)| key == "text")
            .map(|(_, value)| value.into_owned())
            .context("missing synthesized text")
    }

    async fn respond_voicevox(
        stream: &mut tokio::net::TcpStream,
        content_type: &str,
        body: &[u8],
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt;

        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        stream.write_all(body).await?;
        Ok(())
    }

    fn probe_wav_48khz_stereo(pcm: &[i16]) -> Vec<u8> {
        let data = pcm
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<_>>();
        let mut wav = Vec::with_capacity(44 + data.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&192_000u32.to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data);
        wav
    }
    use twilight_model::voice::VoiceState as GatewayVoiceState;

    mod test_support {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/support/mod.rs"));
    }

    fn build_workspace_component(package: &str, artifact: &str) -> Result<Vec<u8>> {
        static BUILD_LOCK: Mutex<()> = Mutex::new(());
        let _guard = BUILD_LOCK
            .lock()
            .map_err(|_| anyhow::anyhow!("workspace Component build lock poisoned"))?;
        let target = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
            .join("plugin-command-fixture");
        let output = Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "build",
                "--locked",
                "--package",
                package,
                "--target",
                "wasm32-unknown-unknown",
                "--target-dir",
            ])
            .arg(&target)
            .output()
            .context("build the plugin Component fixture")?;
        ensure!(
            output.status.success(),
            "workspace WASM build failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let wasm = target
            .join("wasm32-unknown-unknown/debug")
            .join(format!("{artifact}.wasm"));
        wit_component::ComponentEncoder::default()
            .merge_imports_based_on_semver(false)
            .module(&std::fs::read(&wasm).with_context(|| {
                format!("read workspace WASM artifact for {package}: {wasm:?}")
            })?)?
            .encode()
            .context("encode the plugin Component fixture")
    }

    async fn sync_test_commands(registry: &Arc<Mutex<Registry>>, guild: u64) -> Result<()> {
        super::super::discord_api::sync_guild_commands(Arc::clone(registry), guild)
            .await
            .map_err(|error| anyhow::anyhow!("sync Guild {guild} commands: {error:?}"))
    }

    const ROLE_ID: u64 = 1234;
    const PROBE_ROLE_ID: u64 = 5678;
    const PROBE_BOT_ID: u64 = 999;
    const PROBE_SCOPES: &[&str] = &[
        "core.discord.guild.get",
        "core.discord.current-user.get",
        "core.discord.guild.channels.list",
        "core.discord.guild.member.search",
        "core.discord.channel.get",
        "core.discord.message.get",
        "core.discord.message.list",
        "core.discord.message.send",
        "core.discord.message.edit",
        "core.discord.message.delete",
        "core.discord.attachment.read",
        "core.discord.reaction.add",
        "core.discord.reaction.remove-own",
        "core.discord.thread.create",
        "core.discord.user.profile.get",
        "core.discord.user.profile.image.read",
        "core.discord.member.get",
        "core.discord.member.profile.image.read",
        "core.discord.member.kick",
        "core.discord.ban.create",
        "core.discord.ban.delete",
        "core.discord.event.subscribe",
    ];
    const VOICE_PROBE_SCOPES: &[&str] = &[
        "core.discord.voice.join",
        "core.discord.voice.leave",
        "core.discord.voice.state.get",
        "core.discord.voice.state.list",
        "core.discord.voice.audio.send-i16",
        "core.discord.voice.audio.send-f32",
        "core.discord.voice.audio.receive-i16",
        "core.discord.voice.audio.receive-f32",
    ];

    #[derive(Default)]
    struct TestDiscord {
        create_fails: bool,
        created: Mutex<Vec<(u64, String)>>,
        deleted: Mutex<Vec<(u64, u64)>>,
    }

    impl DiscordBackend for TestDiscord {
        fn create_plugin_role<'a>(
            &'a self,
            guild: u64,
            plugin_id: &'a str,
        ) -> BoxFuture<'a, std::result::Result<u64, DiscordError>> {
            Box::pin(async move {
                let mut created = self.created.lock().unwrap();
                let role = ROLE_ID + created.len() as u64;
                created.push((guild, plugin_id.to_owned()));
                if self.create_fails {
                    Err(DiscordError::Call(CallError::Unavailable))
                } else {
                    Ok(role)
                }
            })
        }

        fn delete_plugin_role<'a>(
            &'a self,
            guild: u64,
            role: u64,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.deleted.lock().unwrap().push((guild, role));
                Ok(())
            })
        }

        fn current_user_id<'a>(&'a self) -> BoxFuture<'a, std::result::Result<u64, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn guild<'a>(&'a self, _: u64) -> BoxFuture<'a, std::result::Result<Guild, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn guild_channels<'a>(
            &'a self,
            _: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<Vec<Channel>, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn has_external_stickers<'a>(
            &'a self,
            _: u64,
            _: &'a [u64],
        ) -> BoxFuture<'a, std::result::Result<bool, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn has_external_emoji<'a>(
            &'a self,
            _: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<bool, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn channel_access<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<ChannelAccess, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn message<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<GuildMessage, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn read_attachment<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<AttachmentDownload, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn messages<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: Option<u64>,
            _: u16,
        ) -> BoxFuture<'a, std::result::Result<Vec<GuildMessage>, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn delete_message<'a>(
            &'a self,
            _: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn send_message<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: OutboundMessage,
        ) -> BoxFuture<'a, std::result::Result<GuildMessage, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn edit_message<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: u64,
            _: MessageEdit,
        ) -> BoxFuture<'a, std::result::Result<GuildMessage, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn add_reaction<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: crate::plugin::execution::wit::nelfie::api::discord_types::Emoji,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn remove_own_reaction<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: crate::plugin::execution::wit::nelfie::api::discord_types::Emoji,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn create_thread<'a>(
            &'a self,
            _: u64,
            _: u64,
            _: Option<u64>,
            _: &'a str,
            _: ThreadKind,
            _: ChannelKind,
        ) -> BoxFuture<'a, std::result::Result<Channel, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn user_profile<'a>(
            &'a self,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<UserProfile, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }

        fn profile_image<'a>(
            &'a self,
            _: u64,
            _: ProfileImageKind,
        ) -> BoxFuture<'a, std::result::Result<ProfileImageDownload, DiscordError>> {
            Box::pin(async { Err(DiscordError::Call(CallError::Unavailable)) })
        }
    }

    struct ProbeDiscord {
        permissions: EffectivePermissions,
        body_available: bool,
        fail_send: bool,
        calls: Arc<Mutex<Vec<&'static str>>>,
        message_bodies: Mutex<HashMap<u64, String>>,
        sent_messages: Arc<Mutex<Vec<(u64, u64, String)>>>,
        sent_attachments: Arc<Mutex<Vec<(u64, u64, Vec<(String, Vec<u8>)>)>>>,
        sent_reply_metadata: Arc<Mutex<Vec<(Option<u64>, Vec<u64>)>>>,
        sent_button_ids: Arc<Mutex<Vec<String>>>,
        events: broadcast::Sender<Arc<GatewayEventEnvelope>>,
        interaction_calls: Arc<Mutex<Vec<(u64, &'static str)>>>,
        interaction_details: Arc<Mutex<Vec<(u64, &'static str, Option<String>, Option<bool>)>>>,
        autocomplete_choices: Arc<Mutex<Vec<(u64, Vec<(String, String)>)>>>,
        modal_forms: Arc<
            Mutex<
                Vec<(
                    u64,
                    String,
                    String,
                    Vec<(String, String, bool, bool, Option<u16>)>,
                )>,
            >,
        >,
        guild_commands: Arc<Mutex<BTreeMap<u64, BTreeMap<String, u64>>>>,
        command_definitions: Arc<Mutex<BTreeMap<(u64, String), ApiCommandDefinition>>>,
        command_calls: Arc<Mutex<Vec<(u64, &'static str)>>>,
        deleted_plugin_roles: Arc<Mutex<Vec<(u64, u64)>>>,
        fail_delete_plugin_role: AtomicBool,
        event_sources: AtomicUsize,
        _intent_sender: watch::Sender<Option<Intents>>,
        confirmed_intents: watch::Receiver<Option<Intents>>,
        voice: Mutex<Option<Arc<dyn VoiceBackend>>>,
        voice_channel: AtomicBool,
        voice_channel_id: AtomicU64,
        private_thread_deleted: AtomicBool,
    }

    struct ProbeVoiceSession {
        guild: u64,
        channel: u64,
        owner: VoiceOwner,
        receivers: Vec<CancellationToken>,
    }

    struct ProbeVoiceBackend {
        next_id: AtomicU64,
        sessions: Arc<Mutex<HashMap<String, ProbeVoiceSession>>>,
        sent_frames: Arc<Mutex<Vec<Vec<f32>>>>,
        send_finished: Arc<Mutex<Vec<bool>>>,
        join_count: AtomicUsize,
        leave_count: AtomicUsize,
        send_count: AtomicUsize,
        receive_started: Arc<AtomicBool>,
        receive_cancelled: Arc<AtomicBool>,
        block_receive: bool,
        state_channel: AtomicU64,
        state_list_override: Mutex<Option<Vec<VoiceState>>>,
    }

    impl ProbeVoiceBackend {
        fn new(block_receive: bool) -> Arc<Self> {
            Arc::new(Self {
                next_id: AtomicU64::new(1),
                sessions: Arc::new(Mutex::new(HashMap::new())),
                sent_frames: Arc::new(Mutex::new(Vec::new())),
                send_finished: Arc::new(Mutex::new(Vec::new())),
                join_count: AtomicUsize::new(0),
                leave_count: AtomicUsize::new(0),
                send_count: AtomicUsize::new(0),
                receive_started: Arc::new(AtomicBool::new(false)),
                receive_cancelled: Arc::new(AtomicBool::new(false)),
                block_receive,
                state_channel: AtomicU64::new(10),
                state_list_override: Mutex::new(None),
            })
        }

        fn set_state_channel(&self, channel: u64) {
            self.state_channel.store(channel, Ordering::Relaxed);
        }

        fn set_voice_states(&self, states: Vec<VoiceState>) {
            *self.state_list_override.lock().unwrap() = Some(states);
        }

        fn session(&self, id: &str, owner: &VoiceOwner) -> Result<(u64, u64), DiscordError> {
            self.sessions
                .lock()
                .unwrap()
                .get(id)
                .filter(|session| &session.owner == owner)
                .map(|session| (session.guild, session.channel))
                .ok_or(DiscordError::Call(CallError::NotFound))
        }

        fn active_count(&self) -> usize {
            self.sessions.lock().unwrap().len()
        }

        fn remove_session(&self, id: &str, owner: &VoiceOwner) -> Result<(), DiscordError> {
            let session = {
                let mut sessions = self.sessions.lock().unwrap();
                if !sessions
                    .get(id)
                    .is_some_and(|session| &session.owner == owner)
                {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                sessions.remove(id).unwrap()
            };
            for receiver in session.receivers {
                receiver.cancel();
            }
            Ok(())
        }
    }

    impl VoiceBackend for ProbeVoiceBackend {
        fn state_get(&self, guild: u64, user: u64) -> Result<VoiceState, DiscordError> {
            if guild != 7 || user != 100 {
                return Err(DiscordError::Call(CallError::NotFound));
            }
            Ok(VoiceState {
                user,
                channel: Some(self.state_channel.load(Ordering::Relaxed)),
                muted: true,
                deafened: false,
            })
        }

        fn state_list(&self, guild: u64, channel: u64) -> Result<Vec<VoiceState>, DiscordError> {
            if guild != 7 || channel != self.state_channel.load(Ordering::Relaxed) {
                return Err(DiscordError::Call(CallError::NotFound));
            }
            if let Some(states) = self.state_list_override.lock().unwrap().clone() {
                return Ok(states
                    .into_iter()
                    .filter(|state| state.channel == Some(channel))
                    .collect());
            }
            Ok(vec![self.state_get(guild, 100)?])
        }

        fn join<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            owner: VoiceOwner,
            access: Access,
            session_access: Access,
        ) -> BoxFuture<'a, Result<VoiceConnectionInfo, DiscordError>> {
            Box::pin(async move {
                if !access.is_live() {
                    return Err(DiscordError::Call(CallError::Cancelled));
                }
                self.join_count.fetch_add(1, Ordering::Relaxed);
                let mut sessions = self.sessions.lock().unwrap();
                if sessions.values().any(|session| session.guild == guild) {
                    return Err(DiscordError::Call(CallError::Busy));
                }
                let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
                sessions.insert(
                    id.clone(),
                    ProbeVoiceSession {
                        guild,
                        channel,
                        owner,
                        receivers: Vec::new(),
                    },
                );
                drop(sessions);

                let sessions = Arc::clone(&self.sessions);
                let active_id = id.clone();
                tokio::spawn(async move {
                    session_access.cancelled().await;
                    if let Some(session) = sessions.lock().unwrap().remove(&active_id) {
                        for receiver in session.receivers {
                            receiver.cancel();
                        }
                    }
                });
                Ok(VoiceConnectionInfo { id, channel })
            })
        }

        fn leave<'a>(
            &'a self,
            id: &'a str,
            owner: &'a VoiceOwner,
        ) -> BoxFuture<'a, Result<(), DiscordError>> {
            Box::pin(async move {
                self.leave_count.fetch_add(1, Ordering::Relaxed);
                self.remove_session(id, owner)
            })
        }

        fn channel(&self, id: &str, owner: &VoiceOwner) -> Result<u64, DiscordError> {
            self.session(id, owner).map(|(_, channel)| channel)
        }

        fn audio_send_start(
            &self,
            id: &str,
            owner: &VoiceOwner,
        ) -> Result<VoiceSendPipe, DiscordError> {
            self.session(id, owner)?;
            self.send_count.fetch_add(1, Ordering::Relaxed);
            let (sender, mut receiver) = mpsc::channel(2);
            let sent_frames = Arc::clone(&self.sent_frames);
            tokio::spawn(async move {
                while let Some(frame) = receiver.recv().await {
                    sent_frames.lock().unwrap().push(frame);
                }
            });
            let finished = Arc::clone(&self.send_finished);
            Ok(VoiceSendPipe::new(sender, move |completed| {
                finished.lock().unwrap().push(completed);
            }))
        }

        fn audio_receive_start(
            &self,
            id: &str,
            owner: &VoiceOwner,
        ) -> Result<VoiceAudioReceive, DiscordError> {
            self.session(id, owner)?;
            let (sender, receiver) = mpsc::channel(2);
            let (completed_sender, completed) = oneshot::channel();
            let cancel = CancellationToken::new();
            if self.block_receive {
                self.receive_started.store(true, Ordering::Release);
                if let Some(session) = self.sessions.lock().unwrap().get_mut(id) {
                    session.receivers.push(cancel.clone());
                }
                let worker_cancel = cancel.clone();
                let cancelled = Arc::clone(&self.receive_cancelled);
                tokio::spawn(async move {
                    worker_cancel.cancelled().await;
                    cancelled.store(true, Ordering::Release);
                    let _ = completed_sender.send(Err(CallError::Cancelled));
                    drop(sender);
                });
            } else {
                sender
                    .try_send(Ok(VoiceAudioFrame {
                        speaker: 100,
                        samples: vec![11, -11],
                    }))
                    .unwrap();
                drop(sender);
                let _ = completed_sender.send(Ok(()));
            }
            Ok(VoiceAudioReceive {
                receiver,
                completed,
                cancel,
            })
        }
    }

    impl ProbeDiscord {
        fn new(
            permissions: EffectivePermissions,
            body_available: bool,
            fail_send: bool,
            calls: Arc<Mutex<Vec<&'static str>>>,
        ) -> Arc<Self> {
            let (events, _) = broadcast::channel(32);
            let (intent_sender, confirmed_intents) = watch::channel(Some(
                Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::GUILD_VOICE_STATES,
            ));
            Arc::new(Self {
                permissions,
                body_available,
                fail_send,
                calls,
                message_bodies: Mutex::new(HashMap::new()),
                sent_messages: Arc::new(Mutex::new(Vec::new())),
                sent_attachments: Arc::new(Mutex::new(Vec::new())),
                sent_reply_metadata: Arc::new(Mutex::new(Vec::new())),
                sent_button_ids: Arc::new(Mutex::new(Vec::new())),
                events,
                interaction_calls: Arc::new(Mutex::new(Vec::new())),
                interaction_details: Arc::new(Mutex::new(Vec::new())),
                autocomplete_choices: Arc::new(Mutex::new(Vec::new())),
                modal_forms: Arc::new(Mutex::new(Vec::new())),
                guild_commands: Arc::new(Mutex::new(BTreeMap::new())),
                command_definitions: Arc::new(Mutex::new(BTreeMap::new())),
                command_calls: Arc::new(Mutex::new(Vec::new())),
                deleted_plugin_roles: Arc::new(Mutex::new(Vec::new())),
                fail_delete_plugin_role: AtomicBool::new(false),
                event_sources: AtomicUsize::new(0),
                _intent_sender: intent_sender,
                confirmed_intents,
                voice: Mutex::new(None),
                voice_channel: AtomicBool::new(false),
                voice_channel_id: AtomicU64::new(0),
                private_thread_deleted: AtomicBool::new(false),
            })
        }

        fn record(&self, call: &'static str) {
            self.calls.lock().unwrap().push(call);
        }

        fn check_channel(&self, guild: u64, role: u64, channel: u64) -> Result<(), DiscordError> {
            if guild != 7 || role != PROBE_ROLE_ID || !matches!(channel, 10 | 30) {
                return Err(DiscordError::Call(CallError::NotFound));
            }
            Ok(())
        }

        fn message(&self, id: u64) -> GuildMessage {
            GuildMessage {
                guild: 7,
                message: Message {
                    id,
                    channel: 10,
                    author: User {
                        id: if id == 21 { PROBE_BOT_ID } else { 100 },
                        name: "author".to_owned(),
                        global_name: Some("Author".to_owned()),
                        bot: id == 21,
                    },
                    created_at_ms: if id >= 24 {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64
                    } else {
                        id
                    },
                    body: self.body_available.then(|| MessageBody {
                        text: self
                            .message_bodies
                            .lock()
                            .unwrap()
                            .get(&id)
                            .cloned()
                            .unwrap_or_else(|| format!("message-{id}")),
                        embeds: Vec::new(),
                        attachments: match id {
                            21 => vec![Attachment {
                                id: 501,
                                name: "existing.txt".to_owned(),
                                length: 3,
                                mime: Some("text/plain".to_owned()),
                            }],
                            22 => vec![Attachment {
                                id: 502,
                                name: "large.pdf".to_owned(),
                                length: 16 * 1024 * 1024 + 1,
                                mime: Some("application/pdf".to_owned()),
                            }],
                            _ => Vec::new(),
                        },
                        buttons: Vec::new(),
                        poll: None,
                    }),
                },
                reactions: if id == 21 {
                    vec![
                        MessageReaction {
                            emoji: ReactionEmoji::Unicode("✅".to_owned()),
                            count: 2,
                            me: true,
                        },
                        MessageReaction {
                            emoji: ReactionEmoji::Custom(900),
                            count: 2,
                            me: true,
                        },
                    ]
                } else {
                    Vec::new()
                },
            }
        }
    }

    impl DiscordBackend for ProbeDiscord {
        fn voice_backend(&self) -> Option<Arc<dyn VoiceBackend>> {
            self.voice.lock().unwrap().clone()
        }

        fn gateway_event_source(&self) -> Option<GatewayEventSource> {
            self.event_sources.fetch_add(1, Ordering::Relaxed);
            Some(GatewayEventSource {
                events: self.events.subscribe(),
                confirmed_intents: self.confirmed_intents.clone(),
            })
        }

        fn interaction_action<'a>(
            &'a self,
            interaction: &'a GatewayInteraction,
            action: InteractionAction,
        ) -> BoxFuture<'a, std::result::Result<Option<Message>, DiscordError>> {
            Box::pin(async move {
                if let InteractionAction::ModalOpen(form) = &action {
                    self.modal_forms.lock().unwrap().push((
                        interaction.id.get(),
                        form.id.clone(),
                        form.title.clone(),
                        form.fields
                            .iter()
                            .map(|field| {
                                (
                                    field.id.clone(),
                                    field.label.clone(),
                                    field.required,
                                    field.paragraph,
                                    field.max_length,
                                )
                            })
                            .collect(),
                    ));
                }
                if let InteractionAction::Autocomplete { choices } = &action {
                    self.autocomplete_choices.lock().unwrap().push((
                        interaction.id.get(),
                        choices
                            .iter()
                            .map(|choice| {
                                (
                                    choice.name.clone(),
                                    match &choice.value {
                                        CommandChoiceValue::Text(value) => value.clone(),
                                        CommandChoiceValue::Integer(value) => value.to_string(),
                                        CommandChoiceValue::Number(value) => value.to_string(),
                                    },
                                )
                            })
                            .collect(),
                    ));
                }
                let (name, returns_message, text, ephemeral) = match &action {
                    InteractionAction::Autocomplete { .. } => ("autocomplete", false, None, None),
                    InteractionAction::Respond {
                        draft, ephemeral, ..
                    } => (
                        "respond",
                        false,
                        visible_interaction_text(Some(draft.text.clone()), Some(&draft.embeds)),
                        Some(*ephemeral),
                    ),
                    InteractionAction::Defer { ephemeral } => {
                        ("defer", false, None, Some(*ephemeral))
                    }
                    InteractionAction::DeferUpdate => ("defer-update", false, None, None),
                    InteractionAction::Update { patch, .. } => (
                        "update",
                        false,
                        visible_interaction_text(patch.text.clone(), patch.embeds.as_deref()),
                        None,
                    ),
                    InteractionAction::ModalOpen(_) => ("modal-open", false, None, None),
                    InteractionAction::OriginalEdit { patch, .. } => (
                        "original-edit",
                        true,
                        visible_interaction_text(patch.text.clone(), patch.embeds.as_deref()),
                        None,
                    ),
                    InteractionAction::FollowupSend {
                        draft, ephemeral, ..
                    } => (
                        "followup-send",
                        true,
                        visible_interaction_text(Some(draft.text.clone()), Some(&draft.embeds)),
                        Some(*ephemeral),
                    ),
                };
                self.interaction_calls
                    .lock()
                    .unwrap()
                    .push((interaction.id.get(), name));
                self.interaction_details.lock().unwrap().push((
                    interaction.id.get(),
                    name,
                    text,
                    ephemeral,
                ));
                let mut message = self.message(21).message;
                message.channel = interaction
                    .channel
                    .as_ref()
                    .map_or(10, |channel| channel.id.get());
                Ok(returns_message.then_some(message))
            })
        }

        fn interaction_attachment<'a>(
            &'a self,
            interaction: &'a GatewayInteraction,
            attachment: u64,
        ) -> BoxFuture<'a, std::result::Result<InteractionDownload, DiscordError>> {
            Box::pin(async move {
                self.interaction_calls
                    .lock()
                    .unwrap()
                    .push((interaction.id.get(), "attachment-read"));
                let (length, bytes) = match attachment {
                    777 => (8, b"attached".to_vec()),
                    779 => (15, b"tool-input-data".to_vec()),
                    _ => return Err(DiscordError::Call(CallError::NotFound)),
                };
                Ok(InteractionDownload {
                    length,
                    mime: Some("text/plain".to_owned()),
                    bytes,
                })
            })
        }

        fn guild_commands<'a>(
            &'a self,
            guild: u64,
        ) -> BoxFuture<
            'a,
            std::result::Result<
                Vec<(
                    u64,
                    String,
                    twilight_model::application::command::CommandType,
                )>,
                DiscordError,
            >,
        > {
            Box::pin(async move {
                Ok(self
                    .guild_commands
                    .lock()
                    .unwrap()
                    .get(&guild)
                    .into_iter()
                    .flat_map(|commands| {
                        commands.iter().map(|(root, id)| {
                            (
                                *id,
                                root.clone(),
                                twilight_model::application::command::CommandType::ChatInput,
                            )
                        })
                    })
                    .collect())
            })
        }

        fn upsert_guild_command<'a>(
            &'a self,
            guild: u64,
            command_id: Option<u64>,
            root: &'a str,
            definition: &'a ApiCommandDefinition,
        ) -> BoxFuture<'a, std::result::Result<u64, DiscordError>> {
            Box::pin(async move {
                self.command_calls.lock().unwrap().push((guild, "upsert"));
                self.command_definitions
                    .lock()
                    .unwrap()
                    .insert((guild, root.to_owned()), definition.clone());
                let mut commands = self.guild_commands.lock().unwrap();
                let commands = commands.entry(guild).or_default();
                let id = command_id
                    .or_else(|| commands.get(root).copied())
                    .unwrap_or(guild * 1000 + commands.len() as u64 + 1);
                commands.insert(root.to_owned(), id);
                Ok(id)
            })
        }

        fn delete_guild_command<'a>(
            &'a self,
            guild: u64,
            command_id: u64,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.command_calls.lock().unwrap().push((guild, "delete"));
                let mut commands = self.guild_commands.lock().unwrap();
                let Some(commands) = commands.get_mut(&guild) else {
                    return Err(DiscordError::Call(CallError::NotFound));
                };
                let root = commands
                    .iter()
                    .find_map(|(root, id)| (*id == command_id).then(|| root.clone()))
                    .ok_or(DiscordError::Call(CallError::NotFound))?;
                commands.remove(&root);
                Ok(())
            })
        }

        fn create_plugin_role<'a>(
            &'a self,
            _: u64,
            _: &'a str,
        ) -> BoxFuture<'a, std::result::Result<u64, DiscordError>> {
            Box::pin(async { Ok(PROBE_ROLE_ID) })
        }

        fn delete_plugin_role<'a>(
            &'a self,
            guild: u64,
            role: u64,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                if self.fail_delete_plugin_role.load(Ordering::SeqCst) {
                    return Err(DiscordError::Call(CallError::Unavailable));
                }
                self.deleted_plugin_roles
                    .lock()
                    .unwrap()
                    .push((guild, role));
                Ok(())
            })
        }

        fn current_user_id<'a>(&'a self) -> BoxFuture<'a, std::result::Result<u64, DiscordError>> {
            Box::pin(async move {
                self.record("current_user");
                Ok(PROBE_BOT_ID)
            })
        }

        fn guild<'a>(
            &'a self,
            guild: u64,
        ) -> BoxFuture<'a, std::result::Result<Guild, DiscordError>> {
            Box::pin(async move {
                self.record("guild");
                if guild != 7 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(Guild {
                    id: guild,
                    name: "guild-7".to_owned(),
                })
            })
        }

        fn guild_member<'a>(
            &'a self,
            guild: u64,
            user: u64,
        ) -> BoxFuture<'a, std::result::Result<Member, DiscordError>> {
            Box::pin(async move {
                self.record("guild_member");
                if guild != 7 || user == 101 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let roles = match user {
                    100 => vec![30],
                    200 => vec![80],
                    201 => vec![60],
                    _ => Vec::new(),
                };
                Ok(Member {
                    guild,
                    user: User {
                        id: user,
                        name: format!("member-{user}"),
                        global_name: (user != 101).then(|| format!("Profile {user}")),
                        bot: false,
                    },
                    nick: (user == 100).then(|| "probe-member".to_owned()),
                    roles,
                    joined_at_ms: Some(1_600_000_000_000),
                    avatar_hash: Some("guild-avatar-hash".to_owned()),
                    banner_hash: Some("guild-banner-hash".to_owned()),
                    avatar_decoration_hash: Some("guild-decoration-hash".to_owned()),
                })
            })
        }

        fn search_guild_members<'a>(
            &'a self,
            guild: u64,
            query: &'a str,
            limit: u16,
        ) -> BoxFuture<'a, std::result::Result<Vec<Member>, DiscordError>> {
            Box::pin(async move {
                self.record("search_guild_members");
                if guild != 7 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let members = vec![Member {
                    guild,
                    user: User {
                        id: 100,
                        name: "member-100".to_owned(),
                        global_name: Some("Profile 100".to_owned()),
                        bot: false,
                    },
                    nick: Some("probe-member".to_owned()),
                    roles: vec![30],
                    joined_at_ms: Some(1_600_000_000_000),
                    avatar_hash: Some("guild-avatar-hash".to_owned()),
                    banner_hash: Some("guild-banner-hash".to_owned()),
                    avatar_decoration_hash: Some("guild-decoration-hash".to_owned()),
                }];
                Ok(members
                    .into_iter()
                    .filter(|member| {
                        member.user.name.starts_with(query)
                            || member
                                .nick
                                .as_deref()
                                .is_some_and(|nickname| nickname.starts_with(query))
                    })
                    .take(usize::from(limit))
                    .collect())
            })
        }

        fn moderation_context<'a>(
            &'a self,
            guild: u64,
            plugin_role: u64,
        ) -> BoxFuture<'a, std::result::Result<ModerationContext, DiscordError>> {
            Box::pin(async move {
                self.record("moderation_context");
                if guild != 7 || plugin_role != PROBE_ROLE_ID {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(ModerationContext {
                    guild_id: guild,
                    owner_id: 888,
                    plugin_role_id: plugin_role,
                    bot_id: PROBE_BOT_ID,
                    bot_role_ids: vec![40],
                    permissions: self.permissions,
                    roles: vec![
                        RolePermissions {
                            id: guild,
                            permissions: Permissions::empty(),
                            position: 0,
                        },
                        RolePermissions {
                            id: plugin_role,
                            permissions: Permissions::empty(),
                            position: 2,
                        },
                        RolePermissions {
                            id: 30,
                            permissions: Permissions::empty(),
                            position: 1,
                        },
                        RolePermissions {
                            id: 40,
                            permissions: Permissions::empty(),
                            position: 5,
                        },
                        RolePermissions {
                            id: 60,
                            permissions: Permissions::empty(),
                            position: 3,
                        },
                        RolePermissions {
                            id: 80,
                            permissions: Permissions::empty(),
                            position: 6,
                        },
                    ],
                })
            })
        }

        fn kick_member<'a>(
            &'a self,
            guild: u64,
            user: u64,
            _: Option<&'a str>,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.record("kick_member");
                if guild == 7 && user == 100 {
                    Ok(())
                } else {
                    Err(DiscordError::Call(CallError::NotFound))
                }
            })
        }

        fn create_ban<'a>(
            &'a self,
            guild: u64,
            user: u64,
            _: Option<&'a str>,
            _: u32,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.record("create_ban");
                if guild == 7 && matches!(user, 100 | 101) {
                    Ok(())
                } else {
                    Err(DiscordError::Call(CallError::NotFound))
                }
            })
        }

        fn delete_ban<'a>(
            &'a self,
            guild: u64,
            user: u64,
            _: Option<&'a str>,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.record("delete_ban");
                if guild == 7 && user == 101 {
                    Ok(())
                } else {
                    Err(DiscordError::Call(CallError::NotFound))
                }
            })
        }

        fn guild_channels<'a>(
            &'a self,
            guild: u64,
            plugin_role: u64,
        ) -> BoxFuture<'a, std::result::Result<Vec<Channel>, DiscordError>> {
            Box::pin(async move {
                self.record("guild_channels");
                self.check_channel(guild, plugin_role, 10)?;
                Ok(if self.permissions.can_view_channel() {
                    vec![probe_channel()]
                } else {
                    Vec::new()
                })
            })
        }

        fn has_external_stickers<'a>(
            &'a self,
            guild: u64,
            stickers: &'a [u64],
        ) -> BoxFuture<'a, std::result::Result<bool, DiscordError>> {
            Box::pin(async move {
                self.record("has_external_stickers");
                self.check_channel(guild, PROBE_ROLE_ID, 10)?;
                Ok(stickers.iter().any(|sticker| *sticker != 1))
            })
        }

        fn has_external_emoji<'a>(
            &'a self,
            guild: u64,
            _: u64,
        ) -> BoxFuture<'a, std::result::Result<bool, DiscordError>> {
            Box::pin(async move {
                self.record("has_external_emoji");
                self.check_channel(guild, PROBE_ROLE_ID, 10)?;
                Ok(true)
            })
        }

        fn channel_access<'a>(
            &'a self,
            guild: u64,
            plugin_role: u64,
            channel: u64,
        ) -> BoxFuture<'a, std::result::Result<ChannelAccess, DiscordError>> {
            Box::pin(async move {
                self.record("channel_access");
                self.check_channel(guild, plugin_role, channel)?;
                let channel_id = channel;
                if channel_id == 30 && self.private_thread_deleted.load(Ordering::Relaxed) {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let mut channel = probe_channel();
                channel.id = channel_id;
                if channel_id == 30 {
                    channel.kind = ChannelKind::PrivateThread;
                    channel.parent = Some(10);
                }
                let voice_channel_id = self.voice_channel_id.load(Ordering::Relaxed);
                if self.voice_channel.load(Ordering::Relaxed)
                    && (voice_channel_id == 0 || voice_channel_id == channel_id)
                {
                    channel.kind = ChannelKind::Voice;
                }
                Ok(ChannelAccess {
                    channel,
                    permissions: self.permissions,
                })
            })
        }

        fn message<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            message: u64,
        ) -> BoxFuture<'a, std::result::Result<GuildMessage, DiscordError>> {
            Box::pin(async move {
                self.record("message");
                if guild != 7 || channel != 10 || !(19..=25).contains(&message) {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(self.message(message))
            })
        }

        fn read_attachment<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            message: u64,
            attachment: u64,
        ) -> BoxFuture<'a, std::result::Result<AttachmentDownload, DiscordError>> {
            Box::pin(async move {
                self.record("read_attachment");
                if !self.body_available {
                    return Err(DiscordError::ContentUnavailable);
                }
                if guild != 7 || channel != 10 || message != 21 || attachment != 501 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(AttachmentDownload {
                    guild,
                    channel,
                    message,
                    attachment,
                    length: 3,
                    mime: Some("text/plain".to_owned()),
                    bytes: b"abc".to_vec(),
                })
            })
        }

        fn messages<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            before: Option<u64>,
            limit: u16,
        ) -> BoxFuture<'a, std::result::Result<Vec<GuildMessage>, DiscordError>> {
            Box::pin(async move {
                self.record("messages");
                if guild != 7 || channel != 10 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let ids = match before {
                    None => vec![21, 20],
                    Some(20) => vec![19],
                    Some(_) => Vec::new(),
                };
                Ok(ids
                    .into_iter()
                    .take(usize::from(limit))
                    .map(|id| self.message(id))
                    .collect())
            })
        }

        fn delete_message<'a>(
            &'a self,
            channel: u64,
            message: u64,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.record("delete_message");
                if channel != 10 || !(19..=21).contains(&message) {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(())
            })
        }

        fn send_message<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            request: OutboundMessage,
        ) -> BoxFuture<'a, std::result::Result<GuildMessage, DiscordError>> {
            Box::pin(async move {
                self.record("send_message");
                self.sent_messages
                    .lock()
                    .unwrap()
                    .push((guild, channel, request.text.clone()));
                self.sent_attachments.lock().unwrap().push((
                    guild,
                    channel,
                    request
                        .attachments
                        .iter()
                        .map(|file| (file.name.clone(), file.bytes.clone()))
                        .collect(),
                ));
                self.sent_reply_metadata.lock().unwrap().push((
                    request.reply,
                    request
                        .mentions
                        .as_ref()
                        .map(|mentions| mentions.users.clone())
                        .unwrap_or_default(),
                ));
                if self.fail_send {
                    return Err(DiscordError::Upstream(UpstreamError {
                        status: 503,
                        code: None,
                        retry_after_ms: None,
                    }));
                }
                if guild != 7 || channel != 10 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                self.sent_button_ids.lock().unwrap().extend(
                    request
                        .buttons
                        .iter()
                        .flatten()
                        .filter_map(|button| match &button.target {
                            ButtonTarget::CustomId(id) => Some(id.clone()),
                            ButtonTarget::Url(_) => None,
                        }),
                );
                let mut message = self.message(21);
                if let Some(body) = message.message.body.as_mut() {
                    body.text = request.text;
                }
                Ok(message)
            })
        }

        fn edit_message<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            message: u64,
            patch: MessageEdit,
        ) -> BoxFuture<'a, std::result::Result<GuildMessage, DiscordError>> {
            Box::pin(async move {
                self.record("edit_message");
                if !patch.add_attachments.is_empty() {
                    self.record(if patch.keep_attachments.as_deref() == Some(&[501]) {
                        "edit_message_preserved_attachments"
                    } else {
                        "edit_message_missing_preserved_attachments"
                    });
                }
                if guild != 7 || channel != 10 || !(19..=21).contains(&message) {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(self.message(message))
            })
        }

        fn add_reaction<'a>(
            &'a self,
            channel: u64,
            message: u64,
            emoji: crate::plugin::execution::wit::nelfie::api::discord_types::Emoji,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.record("add_reaction");
                if channel != 10
                    || message != 21
                    || !matches!(emoji, crate::plugin::execution::wit::nelfie::api::discord_types::Emoji::Unicode(value) if value == "✅")
                {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(())
            })
        }

        fn remove_own_reaction<'a>(
            &'a self,
            channel: u64,
            message: u64,
            emoji: crate::plugin::execution::wit::nelfie::api::discord_types::Emoji,
        ) -> BoxFuture<'a, std::result::Result<(), DiscordError>> {
            Box::pin(async move {
                self.record("remove_own_reaction");
                if channel != 10
                    || message != 21
                    || !matches!(emoji, crate::plugin::execution::wit::nelfie::api::discord_types::Emoji::Unicode(value) if value == "✅")
                {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(())
            })
        }

        fn create_thread<'a>(
            &'a self,
            guild: u64,
            channel: u64,
            message: Option<u64>,
            name: &'a str,
            kind: ThreadKind,
            result_kind: ChannelKind,
        ) -> BoxFuture<'a, std::result::Result<Channel, DiscordError>> {
            Box::pin(async move {
                self.record("create_thread");
                if guild != 7 || channel != 10 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let (id, expected_kind) = match (message, kind) {
                    (Some(21), ThreadKind::PublicThread) => (21, ChannelKind::PublicThread),
                    (None, ThreadKind::PublicThread) => (22, ChannelKind::PublicThread),
                    (None, ThreadKind::PrivateThread) => (23, ChannelKind::PrivateThread),
                    _ => return Err(DiscordError::Call(CallError::NotFound)),
                };
                if !matches!(
                    (&expected_kind, &result_kind),
                    (ChannelKind::PublicThread, ChannelKind::PublicThread)
                        | (ChannelKind::PrivateThread, ChannelKind::PrivateThread)
                ) {
                    return Err(DiscordError::Call(CallError::InvalidResult));
                }
                Ok(Channel {
                    id,
                    guild,
                    name: name.to_owned(),
                    kind: expected_kind,
                    position: Some(0),
                    parent: Some(channel),
                    topic: None,
                })
            })
        }

        fn user_profile<'a>(
            &'a self,
            user: u64,
        ) -> BoxFuture<'a, std::result::Result<UserProfile, DiscordError>> {
            Box::pin(async move {
                self.record("user_profile");
                if !matches!(user, 100 | 200) {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                Ok(UserProfile {
                    user: User {
                        id: user,
                        name: format!("member-{user}"),
                        global_name: Some(format!("Profile {user}")),
                        bot: false,
                    },
                    discriminator: 0,
                    system: Some(false),
                    created_at_ms: 1_500_000_000_000,
                    avatar_hash: Some("avatar-hash".to_owned()),
                    banner_hash: Some("banner-hash".to_owned()),
                    avatar_decoration_hash: Some("decoration-hash".to_owned()),
                    accent_color: Some(0x123456),
                })
            })
        }

        fn profile_image<'a>(
            &'a self,
            user: u64,
            kind: ProfileImageKind,
        ) -> BoxFuture<'a, std::result::Result<ProfileImageDownload, DiscordError>> {
            Box::pin(async move {
                self.record("profile_image");
                if !matches!(user, 100 | 200) {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let (mime, bytes) = match kind {
                    ProfileImageKind::Avatar => ("image/png", vec![0x89, b'P', b'N', b'G']),
                    ProfileImageKind::Banner if user == 100 => {
                        ("image/svg+xml", b"<svg/>".to_vec())
                    }
                    ProfileImageKind::Banner => ("image/png", vec![0x89, b'P', b'N', b'G']),
                    ProfileImageKind::AvatarDecoration => {
                        ("image/png", vec![0x89, b'P', b'N', b'G'])
                    }
                };
                Ok(ProfileImageDownload {
                    guild: None,
                    user,
                    source: ProfileImageSource::User(kind),
                    mime: mime.to_owned(),
                    length: bytes.len() as u64,
                    bytes,
                })
            })
        }

        fn member_profile_image<'a>(
            &'a self,
            guild: u64,
            user: u64,
            kind: MemberProfileImageKind,
        ) -> BoxFuture<'a, std::result::Result<ProfileImageDownload, DiscordError>> {
            Box::pin(async move {
                self.record("member_profile_image");
                if guild != 7 || user == 101 {
                    return Err(DiscordError::Call(CallError::NotFound));
                }
                let bytes = vec![0x89, b'P', b'N', b'G'];
                Ok(ProfileImageDownload {
                    guild: Some(guild),
                    user,
                    source: ProfileImageSource::Member(kind),
                    mime: "image/png".to_owned(),
                    length: bytes.len() as u64,
                    bytes,
                })
            })
        }
    }

    fn probe_channel() -> Channel {
        Channel {
            id: 10,
            guild: 7,
            name: "general".to_owned(),
            kind: ChannelKind::Text,
            position: Some(0),
            parent: None,
            topic: None,
        }
    }

    fn probe_permissions(plugin_history: bool, bot_history: bool) -> EffectivePermissions {
        let view = Permissions::VIEW_CHANNEL;
        EffectivePermissions {
            plugin: if plugin_history {
                view | Permissions::READ_MESSAGE_HISTORY
            } else {
                view
            },
            bot: if bot_history {
                view | Permissions::READ_MESSAGE_HISTORY
            } else {
                view
            },
        }
    }

    fn permissions_with_manage_messages() -> EffectivePermissions {
        let mut permissions = probe_permissions(true, true);
        permissions.plugin |= Permissions::MANAGE_MESSAGES;
        permissions.bot |= Permissions::MANAGE_MESSAGES;
        permissions
    }

    fn probe_send_permissions() -> EffectivePermissions {
        let mut permissions = probe_permissions(true, true);
        let send = Permissions::SEND_MESSAGES
            | Permissions::EMBED_LINKS
            | Permissions::ATTACH_FILES
            | Permissions::SEND_TTS_MESSAGES
            | Permissions::SEND_POLLS;
        permissions.plugin |= send;
        permissions.bot |= send;
        permissions
    }

    fn probe_discord_tool_permissions() -> EffectivePermissions {
        let mut permissions = probe_send_permissions();
        let extra = Permissions::ADD_REACTIONS | Permissions::CREATE_PUBLIC_THREADS;
        permissions.plugin |= extra;
        permissions.bot |= extra;
        permissions
    }

    fn voice_permissions(plugin: Permissions, bot: Permissions) -> EffectivePermissions {
        let mut permissions = probe_permissions(true, true);
        permissions.plugin |= plugin;
        permissions.bot |= bot;
        permissions
    }

    fn register_discord_voice_probe(
        registry: &mut Registry,
        guest: &[u8],
        case: &str,
        approve_voice: bool,
        denied_scope: Option<&str>,
    ) -> Result<InstanceId> {
        let admin = Administrator::Guild(7);
        let mut package = guest.to_vec();
        let manifest = format!(
            "manifest_version: 1\nplugin: {{id: discord-voice-probe-{case}, version: '1.0.0', name: Discord Voice Probe}}\nuse:\n  - core.plugin.config.get\n{}",
            VOICE_PROBE_SCOPES
                .iter()
                .map(|scope| format!("  - {scope}\n"))
                .collect::<String>()
        );
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Owned(manifest.into_bytes()),
        }
        .append_to_component(&mut package);

        let id = registry.register(admin, 7, package)?;
        registry.set_config(admin, &id, &serde_json::json!({ "case": case }))?;
        if approve_voice {
            for scope in VOICE_PROBE_SCOPES {
                if !denied_scope
                    .is_some_and(|scopes| scopes.split(',').any(|denied| denied.trim() == *scope))
                {
                    registry.approve(admin, &id, scope, None)?;
                }
            }
        }
        registry.installed.get_mut(&id).unwrap().role_id = Some(PROBE_ROLE_ID);
        Ok(id)
    }

    async fn launch_discord_voice_probe(
        engine: &Engine,
        guest: &[u8],
        case: &str,
        permissions: EffectivePermissions,
        approve_voice: bool,
        denied_scope: Option<&str>,
        voice: Arc<ProbeVoiceBackend>,
    ) -> Result<(
        Arc<Mutex<Registry>>,
        InstanceId,
        Arc<ProbeDiscord>,
        Arc<ProbeVoiceBackend>,
        super::super::RunningPlugin,
    )> {
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let id =
            register_discord_voice_probe(&mut registry, guest, case, approve_voice, denied_scope)?;
        let backend = ProbeDiscord::new(permissions, true, false, Arc::new(Mutex::new(Vec::new())));
        *backend.voice.lock().unwrap() = Some(voice.clone());
        backend.voice_channel.store(true, Ordering::Relaxed);
        registry.discord = Some(backend.clone());
        let context = registry.start(Administrator::Guild(7), &id)?;
        let registry = Arc::new(Mutex::new(registry));
        let plugin = super::super::RunningPlugin::launch(Arc::clone(&registry), context)
            .await
            .map_err(|error| anyhow::anyhow!("voice probe `{case}` failed to start: {error:#}"))?;
        Ok((registry, id, backend, voice, plugin))
    }

    async fn launch_discord_probe(
        engine: &Engine,
        guest: &[u8],
        case: &str,
        grant_all: bool,
        permissions: EffectivePermissions,
        body_available: bool,
    ) -> Result<Vec<&'static str>> {
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let admin = Administrator::Guild(7);
        let id_name = format!("discord-probe-{case}");
        let mut package = guest.to_vec();
        let manifest = format!(
            "manifest_version: 1\nplugin: {{id: {id_name}, version: '1.0.0', name: Discord Probe}}\nuse:\n  - core.plugin.config.get\n{}",
            PROBE_SCOPES
                .iter()
                .map(|scope| format!("  - {scope}\n"))
                .collect::<String>()
        );
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Owned(manifest.into_bytes()),
        }
        .append_to_component(&mut package);

        let id = registry.register(admin, 7, package)?;
        registry.set_config(admin, &id, &serde_json::json!({ "case": case }))?;
        if grant_all {
            for scope in PROBE_SCOPES {
                registry.approve(admin, &id, scope, None)?;
            }
        } else {
            registry.approve(admin, &id, "core.discord.guild.get", None)?;
        }
        registry.installed.get_mut(&id).unwrap().role_id = Some(PROBE_ROLE_ID);
        let calls = Arc::new(Mutex::new(Vec::new()));
        registry.discord = Some(ProbeDiscord::new(
            permissions,
            body_available,
            case == "write-upstream",
            Arc::clone(&calls),
        ));
        let context = registry.start(admin, &id)?;
        let registry = Arc::new(Mutex::new(registry));
        super::super::RunningPlugin::launch(registry, context).await?;
        let calls = calls.lock().unwrap().clone();
        Ok(calls)
    }

    async fn launch_discord_event_probe(
        engine: &Engine,
        guest: &[u8],
        case: &str,
        grant_event: bool,
        seed_voice_state: bool,
    ) -> Result<(
        Arc<Mutex<Registry>>,
        InstanceId,
        Arc<ProbeDiscord>,
        super::super::RunningPlugin,
    )> {
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let admin = Administrator::Guild(7);
        let mut package = guest.to_vec();
        let manifest = format!(
            "manifest_version: 1\nplugin: {{id: discord-event-probe-{case}, version: '1.0.0', name: Discord Event Probe}}\nuse:\n  - core.plugin.config.get\n{}",
            ["core.discord.event.subscribe", "core.discord.guild.get"]
                .iter()
                .map(|scope| format!("  - {scope}\n"))
                .collect::<String>()
        );
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Owned(manifest.into_bytes()),
        }
        .append_to_component(&mut package);

        let id = registry.register(admin, 7, package)?;
        registry.set_config(admin, &id, &serde_json::json!({ "case": case }))?;
        registry.approve(admin, &id, "core.discord.guild.get", None)?;
        if grant_event {
            registry.approve(admin, &id, "core.discord.event.subscribe", None)?;
        }
        registry.installed.get_mut(&id).unwrap().role_id = Some(PROBE_ROLE_ID);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let backend = ProbeDiscord::new(probe_permissions(true, true), true, false, calls);
        if seed_voice_state {
            *backend.voice.lock().unwrap() = Some(ProbeVoiceBackend::new(false));
        }
        registry.discord = Some(backend.clone());
        let context = registry.start(admin, &id)?;
        let registry = Arc::new(Mutex::new(registry));
        let plugin = super::super::RunningPlugin::launch(Arc::clone(&registry), context).await?;
        Ok((registry, id, backend, plugin))
    }

    async fn launch_discord_interaction_probe(
        engine: &Engine,
        guest: &[u8],
    ) -> Result<(
        Arc<Mutex<Registry>>,
        InstanceId,
        Arc<ProbeDiscord>,
        super::super::RunningPlugin,
    )> {
        const SCOPES: [&str; 8] = [
            "core.discord.event.subscribe",
            "core.discord.interaction.respond",
            "core.discord.interaction.defer",
            "core.discord.interaction.update",
            "core.discord.interaction.modal.open",
            "core.discord.interaction.original.edit",
            "core.discord.interaction.followup.send",
            "core.discord.interaction.attachment.read",
        ];

        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let admin = Administrator::Guild(7);
        let mut package = guest.to_vec();
        let manifest = format!(
            "manifest_version: 1\nplugin: {{id: discord-interaction-probe, version: '1.0.0', name: Discord Interaction Probe}}\nuse:\n{}",
            SCOPES
                .iter()
                .map(|scope| format!("  - {scope}\n"))
                .collect::<String>()
        );
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Owned(manifest.into_bytes()),
        }
        .append_to_component(&mut package);

        let id = registry.register(admin, 7, package)?;
        for scope in SCOPES {
            registry.approve(admin, &id, scope, None)?;
        }
        registry.installed.get_mut(&id).unwrap().role_id = Some(PROBE_ROLE_ID);
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        registry.discord = Some(backend.clone());
        let context = registry.start(admin, &id)?;
        let registry = Arc::new(Mutex::new(registry));
        let plugin = super::super::RunningPlugin::launch(Arc::clone(&registry), context).await?;
        Ok((registry, id, backend, plugin))
    }

    #[allow(deprecated)]
    fn probe_gateway_interaction(id: u64, modal_submit: bool) -> GatewayInteraction {
        use twilight_model::application::interaction::{
            InteractionData, InteractionDataResolved, InteractionType,
            message_component::MessageComponentInteractionData, modal::ModalInteractionData,
        };
        use twilight_model::channel::message::component::ComponentType;
        use twilight_model::channel::{
            Attachment as TwilightAttachment, Channel as TwilightChannel,
        };
        use twilight_model::id::marker::AttachmentMarker;
        use twilight_model::user::User as TwilightUser;

        let channel: TwilightChannel =
            serde_json::from_value(serde_json::json!({"id":"10","type":0})).unwrap();
        let user: TwilightUser = serde_json::from_value(serde_json::json!({
            "id":"100", "username":"invoker", "discriminator":"0"
        }))
        .unwrap();
        let message: twilight_model::channel::Message = serde_json::from_value(serde_json::json!({
            "id":"200",
            "channel_id":"10",
            "author":{"id":"100","username":"invoker","discriminator":"0"},
            "content":"",
            "timestamp":"2026-11-22T00:00:00.000000+00:00",
            "type":0,
            "attachments":[],
            "embeds":[],
            "mentions":[],
            "mention_roles":[],
            "mention_everyone":false,
            "pinned":false,
            "tts":false
        }))
        .unwrap();
        let data = if modal_submit {
            let attachment_id = if id == 9006 { 778 } else { 777 };
            let attachment: TwilightAttachment = serde_json::from_value(serde_json::json!({
                "content_type":"text/plain",
                "filename":"attached.txt",
                "id":attachment_id.to_string(),
                "proxy_url":"https://cdn.discordapp.com/attachments/10/20/attached.txt",
                "size":8,
                "url":"https://cdn.discordapp.com/attachments/10/20/attached.txt"
            }))
            .unwrap();
            let resolved = InteractionDataResolved {
                attachments: [(Id::<AttachmentMarker>::new(attachment_id), attachment)]
                    .into_iter()
                    .collect(),
                channels: Default::default(),
                members: Default::default(),
                messages: Default::default(),
                roles: Default::default(),
                users: Default::default(),
            };
            InteractionData::ModalSubmit(Box::new(ModalInteractionData {
                components: Vec::new(),
                custom_id: "probe-modal".to_owned(),
                resolved: Some(resolved),
            }))
        } else {
            InteractionData::MessageComponent(Box::new(MessageComponentInteractionData {
                component_type: ComponentType::Button,
                custom_id: "probe-button".to_owned(),
                resolved: None,
                values: Vec::new(),
            }))
        };

        GatewayInteraction {
            app_permissions: None,
            application_id: Id::new(99),
            attachment_size_limit: 8_388_608,
            authorizing_integration_owners: twilight_model::oauth::ApplicationIntegrationMap {
                guild: None,
                user: None,
            },
            channel: Some(channel),
            channel_id: Some(Id::new(10)),
            context: None,
            data: Some(data),
            entitlements: Vec::new(),
            guild: None,
            guild_id: Some(Id::new(7)),
            guild_locale: None,
            id: Id::new(id),
            kind: if modal_submit {
                InteractionType::ModalSubmit
            } else {
                InteractionType::MessageComponent
            },
            locale: None,
            member: None,
            message: Some(message),
            token: format!("interaction-token-{id}"),
            user: Some(user),
        }
    }

    fn probe_gateway_interaction_event(
        id: u64,
        modal_submit: bool,
        received_at: tokio::time::Instant,
    ) -> Arc<GatewayEventEnvelope> {
        let interaction = probe_gateway_interaction(id, modal_submit);
        Arc::new(GatewayEventEnvelope {
            event: Arc::new(GatewayEvent::InteractionCreate(Box::new(
                InteractionCreate(interaction),
            ))),
            received_at,
        })
    }

    fn probe_application_command_interaction(
        id: u64,
        guild: u64,
        command_id: u64,
    ) -> GatewayInteraction {
        use twilight_model::application::command::CommandType;
        use twilight_model::application::interaction::{
            InteractionData, InteractionType,
            application_command::{CommandData, CommandDataOption, CommandOptionValue},
        };

        let mut interaction = probe_gateway_interaction(id, false);
        interaction.guild_id = Some(Id::new(guild));
        interaction.kind = InteractionType::ApplicationCommand;
        interaction.data = Some(InteractionData::ApplicationCommand(Box::new(CommandData {
            guild_id: Some(Id::new(guild)),
            id: Id::new(command_id),
            kind: CommandType::ChatInput,
            name: "test-command".to_owned(),
            options: vec![CommandDataOption {
                name: "inspect".to_owned(),
                value: CommandOptionValue::SubCommand(vec![CommandDataOption {
                    name: "text".to_owned(),
                    value: CommandOptionValue::String("hello".to_owned()),
                }]),
            }],
            resolved: None,
            target_id: None,
        })));
        interaction
    }

    #[tokio::test]
    async fn discord_event_subscription_filters_events_and_cancels_after_drop_or_grant_revocation_in_a_component()
    -> Result<()> {
        let engine = crate::runtime::engine()?;
        let guest = test_support::build_component(Some("discord_read_probe"))?;

        let (_, _, delivery_backend, _delivery_plugin) =
            launch_discord_event_probe(&engine, &guest, "event-deliver", true, true).await?;
        assert_eq!(delivery_backend.events.receiver_count(), 1);
        assert!(delivery_backend.calls.lock().unwrap().contains(&"guild"));
        for event in [
            GatewayEvent::MessageDelete(MessageDelete {
                channel_id: Id::new(11),
                guild_id: Some(Id::new(7)),
                id: Id::new(41),
            }),
            GatewayEvent::MessageDelete(MessageDelete {
                channel_id: Id::new(10),
                guild_id: Some(Id::new(7)),
                id: Id::new(42),
            }),
            GatewayEvent::VoiceStateUpdate(Box::new(VoiceStateUpdate(GatewayVoiceState {
                channel_id: Some(Id::new(10)),
                deaf: false,
                guild_id: Some(Id::new(7)),
                member: None,
                mute: true,
                self_deaf: false,
                self_mute: false,
                self_stream: false,
                self_video: false,
                session_id: "probe-session".to_owned(),
                suppress: false,
                user_id: Id::new(100),
                request_to_speak_timestamp: None,
            }))),
            GatewayEvent::VoiceStateUpdate(Box::new(VoiceStateUpdate(GatewayVoiceState {
                channel_id: Some(Id::new(11)),
                deaf: false,
                guild_id: Some(Id::new(7)),
                member: None,
                mute: false,
                self_deaf: false,
                self_mute: false,
                self_stream: false,
                self_video: false,
                session_id: "probe-session".to_owned(),
                suppress: false,
                user_id: Id::new(100),
                request_to_speak_timestamp: None,
            }))),
        ] {
            assert!(
                delivery_backend
                    .events
                    .send(Arc::new(GatewayEventEnvelope {
                        event: Arc::new(event),
                        received_at: tokio::time::Instant::now(),
                    }))
                    .is_ok()
            );
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if delivery_backend.events.receiver_count() == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;

        let (_, _, denied_backend, _denied_plugin) =
            launch_discord_event_probe(&engine, &guest, "event-denied", false, false).await?;
        assert_eq!(denied_backend.events.receiver_count(), 0);
        assert!(denied_backend.calls.lock().unwrap().is_empty());

        let (registry, id, revoked_backend, _revoked_plugin) =
            launch_discord_event_probe(&engine, &guest, "event-revoke", true, false).await?;
        registry.lock().unwrap().revoke(
            Administrator::Guild(7),
            &id,
            "core.discord.event.subscribe",
        )?;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let resumed = revoked_backend.calls.lock().unwrap().contains(&"guild");
                if resumed && revoked_backend.events.receiver_count() == 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn discord_message_event_runs_builtin_lm_chat_and_sends_the_reply() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let admin = Administrator::Guild(7);
        let backend = ProbeDiscord::new(
            probe_send_permissions(),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        backend._intent_sender.send_replace(Some(
            Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::GUILD_MESSAGE_REACTIONS,
        ));
        registry.discord = Some(backend.clone());

        let attach_manifest = |mut package: Vec<u8>, manifest: &str| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Owned(manifest.as_bytes().to_vec()),
            }
            .append_to_component(&mut package);
            package
        };
        let provider_package = attach_manifest(
            test_support::build_component(Some("provider_probe"))?,
            "manifest_version: 1\nplugin: {id: fixture-provider, version: '1.0.0', name: Fixture Provider}\nuse: [core.plugin.config.get]\nprovide: [extension.custom.fixture-provider.probe, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate, extension.lm.tool.list, extension.lm.tool.invoke]\ntools: [lookup]\ncustom_contracts:\n  extension.custom.fixture-provider.probe: {version: '1.0.0', request: 'request = uint', response: 'response = bool'}\n",
        );
        let chat_package = attach_manifest(
            build_workspace_component("nelfie-lm-chat", "nelfie_lm_chat")?,
            "manifest_version: 1\nplugin: {id: lm-chat, version: '0.2.0', name: Nelfie LM Chat}\nuse: [core.wasi.clocks.monotonic-clock.now, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.tool.list, extension.lm.tool.invoke]\nprovide: [extension.lm.chat.session.create, extension.lm.chat.session.fork, extension.lm.chat.session.run-turn, extension.lm.chat.session.cancel-turn, extension.lm.chat.session.close]\n",
        );
        let consumer_package = attach_manifest(
            test_support::build_component(Some("discord_event_lm_chat_probe"))?,
            "manifest_version: 1\nplugin: {id: event-chat, version: '1.0.0', name: Event Chat}\nuse: [core.discord.event.subscribe, core.discord.message.get, core.discord.message.send, extension.lm.chat.session.create, extension.lm.chat.session.run-turn, extension.lm.chat.session.close, extension.custom.fixture-provider.probe]\n",
        );
        let provider = registry.register(admin, 7, provider_package)?;
        let chat = registry.register(admin, 7, chat_package)?;
        let consumer = registry.register(admin, 7, consumer_package)?;
        for id in [&provider, &chat, &consumer] {
            registry.installed.get_mut(id).unwrap().role_id = Some(PROBE_ROLE_ID);
        }
        registry.select(admin, &provider, Binding::LmProvider)?;
        registry.select(
            admin,
            &provider,
            Binding::Custom("fixture-provider".to_owned()),
        )?;
        registry.select(admin, &chat, Binding::LmChat)?;
        let custom_scope = "extension.custom.fixture-provider.probe";
        let pending_custom = registry.plugin_status(7, "event-chat")?;
        let pending_custom = pending_custom
            .scopes
            .iter()
            .find(|scope| scope.scope == custom_scope)
            .context("custom API scope should appear in plugin status")?;
        assert_eq!(pending_custom.approval, Approval::GuildAdmin);
        assert!(!pending_custom.granted);
        registry.approve(admin, &consumer, custom_scope, None)?;
        let approved_custom = registry.plugin_status(7, "event-chat")?;
        let approved_custom = approved_custom
            .scopes
            .iter()
            .find(|scope| scope.scope == custom_scope)
            .context("approved custom API should appear in plugin status")?;
        assert!(approved_custom.granted);
        for scope in [
            "core.discord.event.subscribe",
            "core.discord.message.get",
            "core.discord.message.send",
            "extension.lm.chat.session.create",
            "extension.lm.chat.session.run-turn",
            "extension.lm.chat.session.close",
        ] {
            registry.approve(admin, &consumer, scope, None)?;
        }

        let provider_context = registry.start(admin, &provider)?;
        let chat_context = registry.start(admin, &chat)?;
        let consumer_context = registry.start(admin, &consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let _provider =
            super::super::RunningPlugin::launch(Arc::clone(&registry), provider_context).await?;
        let _chat =
            super::super::RunningPlugin::launch(Arc::clone(&registry), chat_context).await?;
        let _consumer =
            super::super::RunningPlugin::launch(Arc::clone(&registry), consumer_context).await?;
        assert_eq!(backend.events.receiver_count(), 1);

        assert!(
            backend
                .events
                .send(Arc::new(GatewayEventEnvelope {
                    event: Arc::new(GatewayEvent::GatewayReconnect),
                    received_at: tokio::time::Instant::now(),
                }))
                .is_ok()
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let channel_checks = backend
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| **call == "guild_channels")
                    .count();
                if backend.event_sources.load(Ordering::Relaxed) >= 2 && channel_checks >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;

        let message = serde_json::from_value::<MessageCreate>(serde_json::json!({
            "id": "20",
            "channel_id": "10",
            "guild_id": "7",
            "author": {
                "id": "100",
                "username": "author",
                "discriminator": "0",
                "bot": false
            },
            "content": "ignored gateway content",
            "timestamp": "2026-11-22T00:00:00+00:00",
            "type": 0,
            "tts": false,
            "pinned": false,
            "mention_everyone": false,
            "attachments": [],
            "embeds": [],
            "mention_roles": [],
            "mentions": []
        }))?;
        assert!(
            backend
                .events
                .send(Arc::new(GatewayEventEnvelope {
                    event: Arc::new(GatewayEvent::MessageCreate(Box::new(message))),
                    received_at: tokio::time::Instant::now(),
                }))
                .is_ok()
        );
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if backend.calls.lock().unwrap().contains(&"send_message") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "waiting for the composed reply timed out: {error}; backend calls: {:?}",
                backend.calls.lock().unwrap()
            )
        })?;
        assert_eq!(
            backend
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "send_message")
                .count(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn wasi_http_audio_is_sent_to_voice_only_after_http_grant() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let engine = crate::runtime::engine()?;
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let admin = Administrator::Guild(7);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let authority = listener.local_addr()?.to_string();
        let origin = format!("http://{authority}");
        let granted_voice_permissions = Permissions::CONNECT | Permissions::SPEAK;
        let backend = ProbeDiscord::new(
            voice_permissions(granted_voice_permissions, granted_voice_permissions),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        backend.voice_channel.store(true, Ordering::Relaxed);
        let voice = ProbeVoiceBackend::new(false);
        *backend.voice.lock().unwrap() = Some(voice.clone());
        registry.discord = Some(backend.clone());

        let mut package = test_support::build_component(Some("http_voice_probe"))?;
        let manifest = "manifest_version: 1\nplugin: {id: http-voice, version: '1.0.0', name: HTTP Voice}\nuse: [core.plugin.config.get, core.wasi.http.client.send, core.wasi.http.types.*, core.discord.voice.join, core.discord.voice.audio.send-i16, core.discord.voice.leave]\n";
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Owned(manifest.as_bytes().to_vec()),
        }
        .append_to_component(&mut package);
        let id = registry.register(admin, 7, package)?;
        registry.installed.get_mut(&id).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.discord.voice.join",
            "core.discord.voice.audio.send-i16",
            "core.discord.voice.leave",
        ] {
            registry
                .approve(admin, &id, scope, None)
                .with_context(|| format!("approve Voice scope {scope}"))?;
        }
        registry.set_config(
            admin,
            &id,
            &serde_json::json!({"authority": authority, "expect_denied": true}),
        )?;
        let denied_context = registry.start(admin, &id)?;
        let registry = Arc::new(Mutex::new(registry));

        let denied_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), denied_context).await?;
        drop(denied_plugin);
        assert_eq!(voice.join_count.load(Ordering::Relaxed), 0);
        assert_eq!(voice.send_count.load(Ordering::Relaxed), 0);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );

        {
            let mut registry = registry.lock().unwrap();
            registry.approve_http(Administrator::Bot, &id, &[&origin])?;
            registry.set_config(
                admin,
                &id,
                &serde_json::json!({"authority": authority, "expect_denied": false}),
            )?;
        }
        let context = registry.lock().unwrap().start(admin, &id)?;
        let guest = tokio::spawn(super::super::RunningPlugin::launch(
            Arc::clone(&registry),
            context,
        ));
        let (mut stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept()).await??;
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await?);
            anyhow::ensure!(
                request.len() < 4096,
                "voice HTTP request headers exceed fixture limit"
            );
        }
        assert!(request.starts_with(b"GET /voice HTTP/1.1\r\n"));
        let mut pcm = Vec::with_capacity(3_840);
        for _ in 0..1_920 {
            pcm.extend([7, 0]);
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3840\r\n\r\n")
            .await?;
        stream.write_all(&pcm).await?;
        let plugin = tokio::time::timeout(std::time::Duration::from_secs(5), guest).await??;
        let _plugin = plugin.context("HTTP-to-Voice Component failed")?;

        assert_eq!(voice.join_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.leave_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.active_count(), 0);
        assert_eq!(
            voice.sent_frames.lock().unwrap().as_slice(),
            &[vec![7.0_f32 / 32_768.0; 1_920]]
        );
        Ok(())
    }

    async fn wait_for_voice_condition(mut condition: impl FnMut() -> bool) -> Result<()> {
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if condition() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn discord_voice_apis_enforce_permissions_pcm_ownership_and_stream_cancellation_in_a_component()
    -> Result<()> {
        let engine = crate::runtime::engine()?;
        let guest = test_support::build_component(Some("discord_voice_probe"))?;

        let full_permissions = voice_permissions(
            Permissions::CONNECT | Permissions::SPEAK,
            Permissions::CONNECT | Permissions::SPEAK,
        );
        let voice = ProbeVoiceBackend::new(false);
        let (_registry, _id, _backend, voice, _plugin) = launch_discord_voice_probe(
            &engine,
            &guest,
            "success",
            full_permissions,
            true,
            None,
            Arc::clone(&voice),
        )
        .await?;
        wait_for_voice_condition(|| {
            voice.join_count.load(Ordering::Relaxed) == 1
                && voice.send_finished.lock().unwrap().len() == 2
                && voice.sent_frames.lock().unwrap().len() == 1
                && voice.active_count() == 0
        })
        .await?;
        assert_eq!(*voice.sent_frames.lock().unwrap(), vec![vec![0.25; 1_920]]);
        assert_eq!(*voice.send_finished.lock().unwrap(), [false, true]);

        let voice = ProbeVoiceBackend::new(false);
        let (_registry, _id, _backend, voice, _plugin) = launch_discord_voice_probe(
            &engine,
            &guest,
            "scope-denied",
            full_permissions,
            true,
            Some("core.discord.voice.state.get,core.discord.voice.state.list"),
            Arc::clone(&voice),
        )
        .await?;
        wait_for_voice_condition(|| {
            voice.join_count.load(Ordering::Relaxed) == 1
                && voice.leave_count.load(Ordering::Relaxed) == 1
                && voice.active_count() == 0
        })
        .await?;

        let voice = ProbeVoiceBackend::new(false);
        let (_registry, _id, backend, voice, _plugin) = launch_discord_voice_probe(
            &engine,
            &guest,
            "join-denied",
            voice_permissions(
                Permissions::empty(),
                Permissions::CONNECT | Permissions::SPEAK,
            ),
            true,
            None,
            Arc::clone(&voice),
        )
        .await?;
        wait_for_voice_condition(|| backend.calls.lock().unwrap().contains(&"channel_access"))
            .await?;
        assert_eq!(voice.join_count.load(Ordering::Relaxed), 0);

        let voice = ProbeVoiceBackend::new(false);
        let (registry, id, backend, voice, _plugin) = launch_discord_voice_probe(
            &engine,
            &guest,
            "send-denied",
            voice_permissions(
                Permissions::CONNECT | Permissions::SPEAK,
                Permissions::CONNECT,
            ),
            true,
            None,
            Arc::clone(&voice),
        )
        .await?;
        wait_for_voice_condition(|| {
            backend
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "channel_access")
                .count()
                >= 2
                && voice.active_count() == 1
        })
        .await?;
        assert_eq!(voice.send_count.load(Ordering::Relaxed), 0);
        registry
            .lock()
            .unwrap()
            .stop(Administrator::Guild(7), &id)?;
        wait_for_voice_condition(|| voice.active_count() == 0).await?;

        let voice = ProbeVoiceBackend::new(false);
        let (registry, id, _backend, voice, _plugin) = launch_discord_voice_probe(
            &engine,
            &guest,
            "send-revoke",
            full_permissions,
            true,
            None,
            Arc::clone(&voice),
        )
        .await?;
        wait_for_voice_condition(|| {
            voice.send_count.load(Ordering::Relaxed) == 1
                && voice.sent_frames.lock().unwrap().len() == 1
        })
        .await?;
        registry.lock().unwrap().revoke(
            Administrator::Guild(7),
            &id,
            "core.discord.voice.audio.send-i16",
        )?;
        wait_for_voice_condition(|| voice.send_finished.lock().unwrap().as_slice() == [false])
            .await?;
        registry
            .lock()
            .unwrap()
            .stop(Administrator::Guild(7), &id)?;
        wait_for_voice_condition(|| voice.active_count() == 0).await?;

        let owner_voice = ProbeVoiceBackend::new(false);
        let mut owner_registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let owner_backend = ProbeDiscord::new(
            full_permissions,
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        *owner_backend.voice.lock().unwrap() = Some(owner_voice.clone());
        owner_backend.voice_channel.store(true, Ordering::Relaxed);
        owner_registry.discord = Some(owner_backend);
        let owner_id =
            register_discord_voice_probe(&mut owner_registry, &guest, "owner-create", true, None)?;
        let owner_context = owner_registry.start(Administrator::Guild(7), &owner_id)?;
        let owner_registry = Arc::new(Mutex::new(owner_registry));
        let _owner_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&owner_registry), owner_context).await?;
        wait_for_voice_condition(|| owner_voice.active_count() == 1).await?;
        let other_context = {
            let mut registry = owner_registry.lock().unwrap();
            let other_id =
                register_discord_voice_probe(&mut registry, &guest, "owner-denied", true, None)?;
            registry.start(Administrator::Guild(7), &other_id)?
        };
        let _other_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&owner_registry), other_context).await?;
        wait_for_voice_condition(|| owner_voice.leave_count.load(Ordering::Relaxed) == 1).await?;
        assert_eq!(owner_voice.active_count(), 1);
        owner_registry
            .lock()
            .unwrap()
            .stop(Administrator::Guild(7), &owner_id)?;
        wait_for_voice_condition(|| owner_voice.active_count() == 0).await?;

        let voice = ProbeVoiceBackend::new(true);
        let (registry, id, _backend, voice, _plugin) = launch_discord_voice_probe(
            &engine,
            &guest,
            "receive-block",
            full_permissions,
            true,
            None,
            Arc::clone(&voice),
        )
        .await?;
        wait_for_voice_condition(|| voice.receive_started.load(Ordering::Acquire)).await?;
        registry.lock().unwrap().revoke(
            Administrator::Guild(7),
            &id,
            "core.discord.voice.audio.receive-i16",
        )?;
        wait_for_voice_condition(|| voice.receive_cancelled.load(Ordering::Acquire)).await?;
        registry
            .lock()
            .unwrap()
            .stop(Administrator::Guild(7), &id)?;
        wait_for_voice_condition(|| voice.active_count() == 0).await?;
        Ok(())
    }

    #[tokio::test]
    async fn discord_interaction_context_enforces_acknowledgement_expiry_and_instance_attachment_ownership_in_a_component()
    -> Result<()> {
        let engine = crate::runtime::engine()?;
        let guest = test_support::build_component(Some("discord_interaction_probe"))?;
        let (registry, _id, backend, _plugin) =
            launch_discord_interaction_probe(&engine, &guest).await?;

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if backend.events.receiver_count() == 1 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;

        assert!(
            backend
                .events
                .send(probe_gateway_interaction_event(
                    9001,
                    false,
                    tokio::time::Instant::now(),
                ))
                .is_ok()
        );
        let expected_first = vec![
            (9001, "respond"),
            (9001, "original-edit"),
            (9001, "followup-send"),
        ];
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if *backend.interaction_calls.lock().unwrap() == expected_first {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;

        let owner_guest = test_support::build_component(Some("discord_interaction_owner_probe"))?;
        let mut owner_package = owner_guest;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: discord-interaction-owner-probe, version: '1.0.0', name: Interaction Owner Probe}\nuse:\n  - core.discord.interaction.respond\n",
            ),
        }
        .append_to_component(&mut owner_package);
        let owner_context = {
            let mut registry = registry.lock().unwrap();
            let admin = Administrator::Guild(7);
            let owner_id = registry.register(admin, 7, owner_package)?;
            registry.approve(admin, &owner_id, "core.discord.interaction.respond", None)?;
            registry.installed.get_mut(&owner_id).unwrap().role_id = Some(PROBE_ROLE_ID);
            registry.start(admin, &owner_id)?
        };
        let _owner_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), owner_context).await?;
        assert_eq!(*backend.interaction_calls.lock().unwrap(), expected_first);

        for id in [9002, 9003] {
            assert!(
                backend
                    .events
                    .send(probe_gateway_interaction_event(
                        id,
                        false,
                        tokio::time::Instant::now(),
                    ))
                    .is_ok()
            );
        }
        assert!(
            backend
                .events
                .send(probe_gateway_interaction_event(
                    9004,
                    false,
                    tokio::time::Instant::now() - std::time::Duration::from_secs(4),
                ))
                .is_ok()
        );
        assert!(
            backend
                .events
                .send(probe_gateway_interaction_event(
                    9006,
                    true,
                    tokio::time::Instant::now(),
                ))
                .is_ok()
        );
        assert!(
            backend
                .events
                .send(probe_gateway_interaction_event(
                    9005,
                    true,
                    tokio::time::Instant::now(),
                ))
                .is_ok()
        );

        let mut expected = expected_first;
        expected.extend([
            (9002, "defer"),
            (9002, "original-edit"),
            (9002, "followup-send"),
            (9003, "modal-open"),
            (9005, "defer-update"),
            (9005, "original-edit"),
            (9005, "attachment-read"),
        ]);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if *backend.interaction_calls.lock().unwrap() == expected {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn discord_commands_sync_per_guild_and_route_through_wasm_plugins() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let command_guest = test_support::build_component(Some("discord_command_probe"))?;
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        for guild in [7, 8] {
            backend.guild_commands.lock().unwrap().insert(
                guild,
                BTreeMap::from([("test-command".to_owned(), guild * 1000 + 1)]),
            );
        }
        registry.discord = Some(backend.clone());

        let command_manifest = "manifest_version: 1\nplugin: {id: test-command, version: '1.0.0', name: Test Command}\nuse:\n  - core.discord.interaction.defer\n  - core.discord.interaction.original.edit\n  - core.discord.interaction.followup.send\ncommand:\n  description: Test command\n  subcommands:\n    - path: [inspect]\n      description: Inspect a value\n      arguments:\n        - name: text\n          description: Text to inspect\n          kind: text\n          required: true\n";
        let duplicate_command_manifest = command_manifest.replace("'1.0.0'", "'2.0.0'");
        let attach_manifest = |guest: &[u8], manifest: &str| {
            let mut package = guest.to_vec();
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Owned(manifest.as_bytes().to_vec()),
            }
            .append_to_component(&mut package);
            package
        };
        let command_package = attach_manifest(&command_guest, command_manifest);
        let duplicate_package = attach_manifest(&command_guest, &duplicate_command_manifest);
        let secure_scopes = [
            "core.discord.interaction.defer",
            "core.discord.interaction.original.edit",
            "core.discord.interaction.followup.send",
        ];
        let mut command_instances = Vec::new();
        let mut command_ids = BTreeMap::new();
        let mut contexts = Vec::new();

        for guild in [7, 8] {
            let admin = Administrator::Guild(guild);
            let command_id = registry.register(admin, guild, command_package.clone())?;
            registry.installed.get_mut(&command_id).unwrap().role_id = Some(PROBE_ROLE_ID);
            for scope in secure_scopes {
                registry.approve(admin, &command_id, scope, None)?;
            }
            let context = registry.start(admin, &command_id)?;
            if guild == 7 {
                let duplicate_id = registry.register(admin, guild, duplicate_package.clone())?;
                assert!(registry.start(admin, &duplicate_id).is_err());
            }
            command_ids.insert(guild, guild * 1000 + 1);
            command_instances.push((admin, command_id));
            contexts.push(context);
        }

        let registry = Arc::new(Mutex::new(registry));
        let mut plugins = Vec::new();
        for context in contexts {
            plugins.push(
                super::super::RunningPlugin::launch(Arc::clone(&registry), context)
                    .await
                    .context("launch Command component")?,
            );
        }
        for guild in [7, 8] {
            sync_test_commands(&registry, guild).await?;
        }
        assert_eq!(
            backend.guild_commands.lock().unwrap()[&7]["test-command"],
            command_ids[&7]
        );
        assert_eq!(
            backend.guild_commands.lock().unwrap()[&8]["test-command"],
            command_ids[&8]
        );
        for guild in [7, 8] {
            assert!(
                registry
                    .lock()
                    .unwrap()
                    .command_route(guild, "test-command", command_ids[&guild])
                    .is_ok()
            );
        }
        assert!(matches!(
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                probe_application_command_interaction(9100, 7, command_ids[&8]),
                tokio::time::Instant::now(),
            )
            .await,
            Err(CallError::NotFound)
        ));

        for (guild, interaction_id) in [(7, 9101), (8, 9102)] {
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                probe_application_command_interaction(interaction_id, guild, command_ids[&guild]),
                tokio::time::Instant::now(),
            )
            .await
            .map_err(|error| anyhow::anyhow!("dispatch Guild {guild}: {error:?}"))?;
        }
        assert_eq!(
            *backend.interaction_calls.lock().unwrap(),
            vec![
                (9100, "respond"),
                (9101, "defer"),
                (9101, "original-edit"),
                (9101, "followup-send"),
                (9102, "defer"),
                (9102, "original-edit"),
                (9102, "followup-send"),
            ]
        );
        assert_eq!(
            *backend.command_calls.lock().unwrap(),
            vec![(7, "upsert"), (8, "upsert")]
        );

        drop(plugins);
        for (admin, id) in &command_instances {
            registry.lock().unwrap().stop(*admin, id)?;
        }
        for guild in [7, 8] {
            sync_test_commands(&registry, guild).await?;
        }
        assert_eq!(
            *backend.command_calls.lock().unwrap(),
            vec![(7, "upsert"), (8, "upsert"), (7, "delete"), (8, "delete"),]
        );
        assert!(
            backend
                .guild_commands
                .lock()
                .unwrap()
                .values()
                .all(BTreeMap::is_empty)
        );
        assert!(registry.lock().unwrap().commands.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn startup_restores_enabled_command_plugins_and_syncs_saved_command_ids() -> Result<()> {
        let directory = tempdir()?;
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::open(directory.path(), engine.clone(), Catalog::new()?)?;
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        registry.discord = Some(backend.clone());

        let mut package = test_support::build_component(Some("discord_command_probe"))?;
        let manifest = "manifest_version: 1\nplugin: {id: test-command, version: '1.0.0', name: Test Command}\nuse:\n  - core.discord.interaction.defer\n  - core.discord.interaction.original.edit\n  - core.discord.interaction.followup.send\ncommand:\n  description: Test command\n  subcommands:\n    - path: [inspect]\n      description: Inspect a value\n      arguments:\n        - name: text\n          description: Text to inspect\n          kind: text\n          required: true\n";
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(manifest.as_bytes()),
        }
        .append_to_component(&mut package);
        let id = registry.register_with_discord(admin, 7, package).await?;
        for scope in [
            "core.discord.interaction.defer",
            "core.discord.interaction.original.edit",
            "core.discord.interaction.followup.send",
        ] {
            registry.approve(admin, &id, scope, None)?;
        }
        let context = registry.start(admin, &id)?;
        let registry = Arc::new(Mutex::new(registry));
        let plugin = super::super::RunningPlugin::launch(Arc::clone(&registry), context).await?;
        sync_test_commands(&registry, 7).await?;
        let command_id = backend.guild_commands.lock().unwrap()[&7]["test-command"];
        assert_eq!(command_id, 7001);
        drop(plugin);
        drop(registry);

        let mut restored = Registry::open(directory.path(), engine, Catalog::new()?)?;
        restored.discord = Some(backend.clone());
        assert_eq!(restored.installed[&id].role_id, Some(PROBE_ROLE_ID));
        assert_eq!(
            restored.managed_commands(7),
            vec![(command_id, "test-command".into())]
        );
        let context = restored
            .active_context(&id)
            .context("restore enabled command")?;
        let registry = Arc::new(Mutex::new(restored));
        sync_test_commands(&registry, 7).await?;
        assert_eq!(
            backend.guild_commands.lock().unwrap()[&7]["test-command"],
            command_id
        );
        let plugin = super::super::RunningPlugin::launch(Arc::clone(&registry), context).await?;
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            probe_application_command_interaction(9601, 7, command_id),
            tokio::time::Instant::now(),
        )
        .await?;
        assert_eq!(
            *backend.interaction_calls.lock().unwrap(),
            vec![
                (9601, "defer"),
                (9601, "original-edit"),
                (9601, "followup-send"),
            ]
        );
        drop(plugin);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn builtin_chat_keeps_private_sessions_and_uses_configured_tools() -> Result<()> {
        use twilight_model::application::command::CommandOptionType;
        use twilight_model::application::interaction::{
            InteractionData, InteractionDataResolved,
            application_command::{CommandDataOption, CommandOptionValue},
        };
        use twilight_model::channel::Attachment as TwilightAttachment;
        use twilight_model::guild::{MemberFlags, PartialMember, Permissions};
        use twilight_model::id::marker::{AttachmentMarker, UserMarker};

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        registry.set_bot_admins(BTreeSet::from([100]));
        let backend = ProbeDiscord::new(
            probe_send_permissions(),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        backend._intent_sender.send_replace(Some(
            Intents::GUILDS
                | Intents::GUILD_MESSAGES
                | Intents::GUILD_MESSAGE_REACTIONS
                | Intents::GUILD_VOICE_STATES
                | Intents::MESSAGE_CONTENT,
        ));
        registry.discord = Some(backend.clone());

        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let provider = registry.register(
            admin,
            7,
            attach_manifest(
                test_support::build_component(Some("provider_probe"))?,
                b"manifest_version: 1\nplugin: {id: fixture, version: '1.0.0', name: Fixture}\nuse: [core.plugin.config.get, extension.lm.tool.invoke]\nprovide: [extension.custom.fixture.probe, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate, extension.lm.tool.list, extension.lm.tool.invoke]\ntools: [lookup]\ncustom_contracts:\n  extension.custom.fixture.probe: {version: '1.0.0', request: 'request = uint', response: 'response = bool'}\n",
            ),
        )?;
        let lm_chat = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-lm-chat", "nelfie_lm_chat")?,
                include_bytes!("../../plugins/lm-chat/manifest.yaml"),
            ),
        )?;
        let chat = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-chat", "nelfie_chat")?,
                include_bytes!("../../plugins/chat/manifest.yaml"),
            ),
        )?;
        registry.installed.get_mut(&chat).unwrap().role_id = Some(PROBE_ROLE_ID);
        registry.set_config(
            admin,
            &provider,
            &serde_json::json!({"tool_attachments": true, "image_models": true}),
        )?;
        registry.set_config(
            admin,
            &chat,
            &serde_json::json!({
                "system_prompt": "guild prompt fixture",
                "rate_limit_window_seconds": 21_600,
                "rate_seconds_per_cost": 300
            }),
        )?;

        for scope in [
            "core.storage.kv.get",
            "core.storage.kv.set",
            "core.storage.kv.compare-exchange",
            "core.storage.kv.delete",
            "core.discord.current-user.get",
            "core.discord.event.subscribe",
            "core.discord.message.get",
            "core.discord.message.list",
            "core.discord.message.send",
            "core.discord.interaction.defer",
            "core.discord.interaction.attachment.read",
            "core.discord.interaction.original.edit",
            "extension.lm.chat.session.create",
            "extension.lm.chat.session.fork",
            "extension.lm.chat.session.run-turn",
            "extension.lm.chat.session.close",
        ] {
            registry.approve(admin, &chat, scope, None)?;
        }
        registry.set_tool_grants(
            admin,
            &lm_chat,
            &[("fixture".to_owned(), "lookup".to_owned())],
        )?;
        registry.select(admin, &provider, Binding::LmProvider)?;
        registry.select(admin, &lm_chat, Binding::LmChat)?;

        let provider_context = registry.start(admin, &provider)?;
        let lm_chat_context = registry.start(admin, &lm_chat)?;
        let chat_context = registry.start(admin, &chat)?;
        let registry = Arc::new(Mutex::new(registry));
        let mut plugins = Vec::new();
        for (plugin_name, context) in [
            ("provider", provider_context),
            ("lm-chat", lm_chat_context),
            ("chat", chat_context),
        ] {
            plugins.push(
                super::super::RunningPlugin::launch(Arc::clone(&registry), context)
                    .await
                    .with_context(|| format!("launch {plugin_name} integration component"))?,
            );
        }
        sync_test_commands(&registry, 7).await?;

        let command_id = backend.guild_commands.lock().unwrap()[&7]["chat"];
        {
            let definitions = backend.command_definitions.lock().unwrap();
            let definition = &definitions[&(7, "chat".to_owned())];
            assert_eq!(
                definition.description,
                "会話とチャンネルごとの応答設定を管理します。"
            );
            assert_eq!(
                definition
                    .groups
                    .iter()
                    .map(|group| group.name.as_str())
                    .collect::<Vec<_>>(),
                ["model", "image-model", "rate"]
            );
            assert_eq!(
                definition.groups[0].description,
                "会話モデルを確認・変更します。"
            );
            let model_set = definition
                .subcommands
                .iter()
                .find(|subcommand| subcommand.path == ["model", "set"])
                .context("registered model set command")?;
            assert_eq!(model_set.description, "自分のモデルを変更します。");
            assert_eq!(model_set.arguments[0].description, "利用するモデルID");
            assert!(model_set.arguments[0].autocomplete);
            let enable = definition
                .subcommands
                .iter()
                .find(|subcommand| subcommand.path == ["enable"])
                .context("registered enable command")?;
            assert_eq!(enable.arguments[0].choices.len(), 2);
            assert_eq!(
                enable.arguments[0]
                    .choices
                    .iter()
                    .map(|choice| choice.name.as_str())
                    .collect::<Vec<_>>(),
                ["mention", "auto-reply"]
            );
            assert!(matches!(
                &enable.arguments[0].choices[0].value,
                CommandChoiceValue::Text(value) if value == "mention"
            ));
            assert!(matches!(
                &enable.arguments[0].choices[1].value,
                CommandChoiceValue::Text(value) if value == "auto-reply"
            ));
        }
        let command_option = |path: &[&str], arguments: Vec<CommandDataOption>| {
            let leaf = CommandDataOption {
                name: path[path.len() - 1].to_owned(),
                value: CommandOptionValue::SubCommand(arguments),
            };
            if path.len() == 1 {
                leaf
            } else {
                CommandDataOption {
                    name: path[0].to_owned(),
                    value: CommandOptionValue::SubCommandGroup(vec![leaf]),
                }
            }
        };
        let string_argument = |name: &str, value: &str| CommandDataOption {
            name: name.to_owned(),
            value: CommandOptionValue::String(value.to_owned()),
        };
        let make_interaction = |interaction_id: u64,
                                user_id: u64,
                                path: &[&str],
                                mut arguments: Vec<CommandDataOption>,
                                guild_admin: bool,
                                with_attachment: bool|
         -> Result<GatewayInteraction> {
            let mut interaction =
                probe_application_command_interaction(interaction_id, 7, command_id);
            interaction.user.as_mut().unwrap().id = Id::new(user_id);
            if guild_admin {
                interaction.member = Some(PartialMember {
                    avatar: None,
                    avatar_decoration_data: None,
                    banner: None,
                    communication_disabled_until: None,
                    deaf: false,
                    flags: MemberFlags::empty(),
                    joined_at: None,
                    mute: false,
                    nick: None,
                    permissions: Some(Permissions::ADMINISTRATOR),
                    premium_since: None,
                    roles: Vec::new(),
                    user: None,
                });
            }
            let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut()
            else {
                unreachable!();
            };
            command.name = "chat".to_owned();
            if with_attachment {
                let attachment_id = Id::<AttachmentMarker>::new(779);
                arguments.push(CommandDataOption {
                    name: "attachment".to_owned(),
                    value: CommandOptionValue::Attachment(attachment_id),
                });
                let attachment: TwilightAttachment = serde_json::from_value(serde_json::json!({
                    "content_type": "text/plain",
                    "filename": "input.txt",
                    "id": "779",
                    "proxy_url": "https://cdn.discordapp.com/attachments/10/20/input.txt",
                    "size": 15,
                    "url": "https://cdn.discordapp.com/attachments/10/20/input.txt"
                }))?;
                command.resolved = Some(InteractionDataResolved {
                    attachments: [(attachment_id, attachment)].into_iter().collect(),
                    channels: Default::default(),
                    members: Default::default(),
                    messages: Default::default(),
                    roles: Default::default(),
                    users: Default::default(),
                });
            }
            command.options = vec![command_option(path, arguments)];
            Ok(interaction)
        };

        let mut autocomplete = make_interaction(
            9430,
            100,
            &["model", "set"],
            vec![string_argument("model_id", "fixture-model")],
            false,
            false,
        )?;
        autocomplete.kind = twilight_model::application::interaction::InteractionType::
            ApplicationCommandAutocomplete;
        let Some(InteractionData::ApplicationCommand(command)) = autocomplete.data.as_mut() else {
            anyhow::bail!("probe autocomplete interaction is missing command data");
        };
        let CommandOptionValue::SubCommandGroup(group) = &mut command.options[0].value else {
            anyhow::bail!("probe autocomplete interaction is missing its command group");
        };
        let CommandOptionValue::SubCommand(options) = &mut group[0].value else {
            anyhow::bail!("probe autocomplete interaction is missing its subcommand");
        };
        options[0].value =
            CommandOptionValue::Focused("fixture-model".to_owned(), CommandOptionType::String);
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            autocomplete,
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch /chat model set autocomplete")?;
        let mut image_autocomplete = make_interaction(
            9436,
            100,
            &["image-model", "set"],
            vec![string_argument("model_id", "fixture-image")],
            false,
            false,
        )?;
        image_autocomplete.kind =
            twilight_model::application::interaction::InteractionType::ApplicationCommandAutocomplete;
        let Some(InteractionData::ApplicationCommand(command)) = image_autocomplete.data.as_mut()
        else {
            anyhow::bail!("probe image autocomplete interaction is missing command data");
        };
        let CommandOptionValue::SubCommandGroup(group) = &mut command.options[0].value else {
            anyhow::bail!("probe image autocomplete interaction is missing its group");
        };
        let CommandOptionValue::SubCommand(options) = &mut group[0].value else {
            anyhow::bail!("probe image autocomplete interaction is missing its subcommand");
        };
        options[0].value =
            CommandOptionValue::Focused("fixture-image".to_owned(), CommandOptionType::String);
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            image_autocomplete,
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch /chat image-model set autocomplete")?;
        assert_eq!(
            backend.autocomplete_choices.lock().unwrap().as_slice(),
            &[
                (
                    9430,
                    vec![
                        ("fixture-model".to_owned(), "fixture-model".to_owned()),
                        (
                            "fixture-model-alt".to_owned(),
                            "fixture-model-alt".to_owned()
                        ),
                    ],
                ),
                (
                    9436,
                    vec![
                        (
                            "fixture-image-model".to_owned(),
                            "fixture-image-model".to_owned()
                        ),
                        (
                            "fixture-image-model-alt".to_owned(),
                            "fixture-image-model-alt".to_owned()
                        ),
                    ],
                ),
            ]
        );

        let interactions = vec![
            (
                9401,
                make_interaction(
                    9401,
                    100,
                    &["ask"],
                    vec![string_argument("message", "seed")],
                    false,
                    false,
                )?,
            ),
            (
                9402,
                make_interaction(
                    9402,
                    100,
                    &["ask"],
                    vec![string_argument("message", "chat-history-check")],
                    false,
                    false,
                )?,
            ),
            (
                9403,
                make_interaction(
                    9403,
                    101,
                    &["ask"],
                    vec![string_argument("message", "chat-isolation-check")],
                    false,
                    false,
                )?,
            ),
            (
                9404,
                make_interaction(
                    9404,
                    100,
                    &["ask"],
                    vec![string_argument("message", "tool-loop")],
                    false,
                    true,
                )?,
            ),
            (
                9405,
                make_interaction(
                    9405,
                    100,
                    &["model", "set"],
                    vec![string_argument("model_id", "fixture-model-alt")],
                    false,
                    false,
                )?,
            ),
            (
                9406,
                make_interaction(9406, 100, &["model", "get"], Vec::new(), false, false)?,
            ),
            (
                9407,
                make_interaction(
                    9407,
                    100,
                    &["ask"],
                    vec![string_argument("message", "model-selection-check")],
                    false,
                    false,
                )?,
            ),
            (
                9408,
                make_interaction(
                    9408,
                    101,
                    &["ask"],
                    vec![string_argument("message", "model-isolation-check")],
                    false,
                    false,
                )?,
            ),
            (
                9409,
                make_interaction(
                    9409,
                    100,
                    &["prompt"],
                    vec![string_argument("text", "channel prompt fixture")],
                    false,
                    false,
                )?,
            ),
            (
                9410,
                make_interaction(
                    9410,
                    100,
                    &["ask"],
                    vec![string_argument("message", "prompt-selection-check")],
                    false,
                    false,
                )?,
            ),
            (
                9411,
                make_interaction(
                    9411,
                    100,
                    &["rate", "config"],
                    vec![
                        CommandDataOption {
                            name: "user".to_owned(),
                            value: CommandOptionValue::User(Id::<UserMarker>::new(100)),
                        },
                        string_argument("limit", "unlimit"),
                    ],
                    false,
                    false,
                )?,
            ),
            (
                9412,
                make_interaction(9412, 100, &["rate", "status"], Vec::new(), false, false)?,
            ),
            (
                9413,
                make_interaction(9413, 100, &["enable"], Vec::new(), false, false)?,
            ),
        ];
        for (interaction_id, interaction) in interactions {
            let dispatch = super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                interaction,
                tokio::time::Instant::now(),
            )
            .await;
            if let Err(error) = dispatch {
                anyhow::bail!(
                    "dispatch /chat interaction {interaction_id}: {error:#}; Discord interactions: {:?}; calls: {:?}",
                    backend.interaction_details.lock().unwrap(),
                    backend.calls.lock().unwrap(),
                );
            }
        }

        let image_commands = vec![
            (
                9431,
                100,
                &["image-model", "set"][..],
                vec![string_argument("model_id", "fixture-image-model-alt")],
            ),
            (9432, 100, &["image-model", "get"][..], Vec::new()),
            (9433, 101, &["image-model", "get"][..], Vec::new()),
            (9437, 101, &["rate", "status"][..], Vec::new()),
            (
                9434,
                101,
                &["image-model", "generate"][..],
                vec![string_argument("prompt", "fixture image prompt")],
            ),
            (9435, 101, &["rate", "status"][..], Vec::new()),
        ];
        for (id, user, path, arguments) in image_commands {
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                make_interaction(id, user, path, arguments, false, false)?,
                tokio::time::Instant::now(),
            )
            .await
            .with_context(|| format!("dispatch /chat {}", path.join(" ")))?;
        }
        let configured_rate = backend
            .interaction_details
            .lock()
            .unwrap()
            .iter()
            .find(|(id, operation, _, _)| *id == 9437 && *operation == "original-edit")
            .and_then(|(_, _, body, _)| body.clone())
            .context("configured Chat Rate status response")?;
        ensure!(
            configured_rate.contains(" / 72 単位"),
            "Chat Rate should use the Guild Plugin config: {configured_rate}"
        );

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9414,
                101,
                &["enable"],
                vec![string_argument("mode", "auto-reply")],
                true,
                false,
            )?,
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch Guild Admin attempt to enable Auto-reply")?;

        let make_message_event = |message_id: u64| -> Result<Arc<GatewayEventEnvelope>> {
            let message = serde_json::from_value::<MessageCreate>(serde_json::json!({
                "id": message_id.to_string(),
                "channel_id": "10",
                "guild_id": "7",
                "author": {
                    "id": "100",
                    "username": "author",
                    "discriminator": "0",
                    "bot": false
                },
                "content": "event message content is read through the granted API",
                "timestamp": "2026-11-22T00:00:00+00:00",
                "type": 0,
                "tts": false,
                "pinned": false,
                "mention_everyone": false,
                "attachments": [],
                "embeds": [],
                "mention_roles": [],
                "mentions": []
            }))?;
            Ok(Arc::new(GatewayEventEnvelope {
                event: Arc::new(GatewayEvent::MessageCreate(Box::new(message))),
                received_at: tokio::time::Instant::now(),
            }))
        };
        backend
            .message_bodies
            .lock()
            .unwrap()
            .insert(22, format!("hello <@{PROBE_BOT_ID}>"));
        let sends_before_mention = backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == "send_message")
            .count();
        backend
            .events
            .send(make_message_event(22)?)
            .map_err(|_| anyhow::anyhow!("send Mention-mode chat event"))?;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                let sends = backend
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| **call == "send_message")
                    .count();
                if sends > sends_before_mention {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for Mention-mode chat response")?;

        let auto_reply = super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9415,
                100,
                &["enable"],
                vec![string_argument("mode", "auto-reply")],
                false,
                false,
            )?,
            tokio::time::Instant::now(),
        )
        .await;
        if let Err(error) = auto_reply {
            anyhow::bail!("enable Auto-reply mode: {error:#}");
        }
        let sends_before_prefix = backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == "send_message")
            .count();
        let message_fetches_before_prefix = backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == "message")
            .count();
        backend.message_bodies.lock().unwrap().insert(
            23,
            "!chat ask prefix commands are not auto-replied to".to_owned(),
        );
        backend
            .events
            .send(make_message_event(23)?)
            .map_err(|_| anyhow::anyhow!("send Prefix-command chat event"))?;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                let fetched = backend
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| **call == "message")
                    .count();
                if fetched > message_fetches_before_prefix {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for Prefix-command message processing")?;
        assert_eq!(
            backend
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "send_message")
                .count(),
            sends_before_prefix,
            "Auto-reply should ignore messages beginning with `!`"
        );

        backend
            .message_bodies
            .lock()
            .unwrap()
            .insert(25, "ordinary channel conversation".to_owned());
        backend
            .events
            .send(make_message_event(25)?)
            .map_err(|_| anyhow::anyhow!("send Auto-reply chat event"))?;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if backend
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| **call == "send_message")
                    .count()
                    >= 3
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for Auto-reply chat response")?;

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(9421, 100, &["enable"], Vec::new(), false, false)?,
            tokio::time::Instant::now(),
        )
        .await
        .context("restore Mention mode for reaction context check")?;
        let reaction = serde_json::from_value::<
            twilight_model::gateway::payload::incoming::ReactionAdd,
        >(serde_json::json!({
            "burst": false,
            "channel_id": "10",
            "emoji": {"name": "🔥"},
            "guild_id": "7",
            "message_id": "22",
            "user_id": "100"
        }))?;
        backend
            .events
            .send(Arc::new(GatewayEventEnvelope {
                event: Arc::new(GatewayEvent::ReactionAdd(Box::new(reaction))),
                received_at: tokio::time::Instant::now(),
            }))
            .map_err(|_| anyhow::anyhow!("send ReactionAdd event to Chat"))?;
        let reaction_key = format!(
            "kv/{}/{}",
            instance_key(&chat),
            hex(b"channel/10/reaction-history")
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if registry
                    .lock()
                    .unwrap()
                    .db
                    .get(reaction_key.as_bytes())?
                    .is_some()
                {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for Reaction event to update Channel KV")??;
        backend
            .message_bodies
            .lock()
            .unwrap()
            .insert(24, format!("reaction-context-check <@{PROBE_BOT_ID}>"));
        backend
            .events
            .send(make_message_event(24)?)
            .map_err(|_| anyhow::anyhow!("send reaction-context chat event"))?;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if backend
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| **call == "send_message")
                    .count()
                    >= 4
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|error| {
            let state = registry.lock().unwrap();
            let storage = |key: &str| {
                state.db.get(
                    format!("kv/{}/{}", instance_key(&chat), hex(key.as_bytes())).as_bytes(),
                )
            };
            let stored = state.db.get(reaction_key.as_bytes());
            let enabled = storage("channel/10/enabled");
            let mode = storage("channel/10/mode");
            let rate = storage("user/100/rate-line");
            anyhow::anyhow!(
                "wait for Chat response with Reaction context: {error}; stored={stored:?}; enabled={enabled:?}; mode={mode:?}; rate={rate:?}; calls={:?}; sent={:?}",
                backend.calls.lock().unwrap(),
                backend.sent_messages.lock().unwrap()
            )
        })?;
        let sent = backend.sent_messages.lock().unwrap();
        ensure!(
            sent.contains(&(7, 10, "reaction context used".to_owned())),
            "Reaction context wasn't passed to generation: {sent:?}"
        );
        drop(sent);

        let mut modal_interaction = probe_gateway_interaction(9420, true);
        let Some(InteractionData::ModalSubmit(data)) = modal_interaction.data.as_mut() else {
            anyhow::bail!("probe interaction is not a modal submission");
        };
        data.custom_id = "modal_builder:submit:feedback".to_owned();
        data.components = serde_json::from_value(serde_json::json!([{
            "type": 1,
            "id": 1,
            "components": [{
                "type": 4,
                "id": 2,
                "custom_id": "answer",
                "label": "回答",
                "style": 2,
                "required": true,
                "value": "modal response fixture"
            }]
        }]))?;
        backend
            .events
            .send(Arc::new(GatewayEventEnvelope {
                event: Arc::new(GatewayEvent::InteractionCreate(Box::new(
                    InteractionCreate(modal_interaction),
                ))),
                received_at: tokio::time::Instant::now(),
            }))
            .map_err(|_| anyhow::anyhow!("send modal submission to Chat"))?;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if backend.interaction_details.lock().unwrap().iter().any(
                    |(id, operation, body, _)| {
                        *id == 9420
                            && *operation == "original-edit"
                            && body.as_deref() == Some("fixture response")
                    },
                ) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for the Chat response to a modal submission")?;
        assert!(backend.interaction_details.lock().unwrap().iter().any(
            |(id, operation, _, ephemeral)| {
                *id == 9420 && *operation == "defer" && *ephemeral == Some(true)
            }
        ));

        for (interaction_id, path, arguments, guild_admin) in [
            (9416, &["disable"][..], Vec::new(), false),
            (9417, &["status"][..], Vec::new(), false),
            (9418, &["clear"][..], Vec::new(), false),
        ] {
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                make_interaction(interaction_id, 100, path, arguments, guild_admin, false)?,
                tokio::time::Instant::now(),
            )
            .await
            .with_context(|| format!("dispatch /chat {}", path.join(" ")))?;
        }
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(9422, 100, &["enable"], Vec::new(), false, false)?,
            tokio::time::Instant::now(),
        )
        .await
        .context("re-enable Chat after clearing Reaction history")?;
        backend.message_bodies.lock().unwrap().insert(
            25,
            format!("reaction-context-after-clear <@{PROBE_BOT_ID}>"),
        );
        backend
            .events
            .send(make_message_event(25)?)
            .map_err(|_| anyhow::anyhow!("send post-clear chat event"))?;
        tokio::time::timeout(std::time::Duration::from_secs(8), async {
            loop {
                if backend.sent_messages.lock().unwrap().contains(&(
                    7,
                    10,
                    "reaction cleared".to_owned(),
                )) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "wait for post-clear Chat response: {error}; sent={:?}",
                backend.sent_messages.lock().unwrap()
            )
        })?;
        let sent = backend.sent_messages.lock().unwrap();
        ensure!(
            sent.contains(&(7, 10, "reaction cleared".to_owned())),
            "Reaction context survived /chat clear: {sent:?}"
        );
        drop(sent);
        let after_clear = super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9419,
                100,
                &["ask"],
                vec![string_argument("message", "chat-reset-check")],
                false,
                false,
            )?,
            tokio::time::Instant::now(),
        )
        .await;
        if let Err(error) = after_clear {
            anyhow::bail!("dispatch /chat ask after clear: {error:#}");
        }

        let responses = backend
            .interaction_details
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(id, operation, body, _)| {
                (*operation == "original-edit" && ![9435, 9437].contains(id))
                    .then_some((*id, body.clone().unwrap_or_default()))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            responses,
            vec![
                (9401, "reply:seed".to_owned()),
                (9402, "conversation retained".to_owned()),
                (9403, "user isolated".to_owned()),
                (9404, "tool loop completed".to_owned()),
                (
                    9405,
                    "モデルを `fixture-model-alt`（Rate x2）に変更しました。".to_owned()
                ),
                (
                    9406,
                    "選択中のモデル: `fixture-model-alt`（Rate x2）".to_owned()
                ),
                (9407, "selected model used".to_owned()),
                (9408, "user isolated model".to_owned()),
                (
                    9409,
                    "このチャンネルのシステムプロンプトを更新しました。".to_owned()
                ),
                (9410, "channel prompt applied".to_owned()),
                (
                    9411,
                    "<@100> のUser Rateを `unlimited` に設定しました。".to_owned()
                ),
                (9412, "User Rate: **unlimited**".to_owned()),
                (
                    9413,
                    "このチャンネルの会話を有効にしました。モード: `mention`".to_owned()
                ),
                (
                    9431,
                    "画像生成モデルを `fixture-image-model-alt`（Rate x3）に変更しました。"
                        .to_owned()
                ),
                (
                    9432,
                    "選択中の画像生成モデル: `fixture-image-model-alt`（Rate x3）".to_owned()
                ),
                (
                    9433,
                    "選択中の画像生成モデル: `fixture-image-model`（Rate x2）".to_owned()
                ),
                (9434, "生成画像をこのチャンネルに投稿しました。".to_owned()),
                (
                    9414,
                    "この操作にはBot管理者権限またはScope承認が必要です。".to_owned()
                ),
                (
                    9415,
                    "このチャンネルの会話を有効にしました。モード: `auto-reply`".to_owned()
                ),
                (
                    9421,
                    "このチャンネルの会話を有効にしました。モード: `mention`".to_owned()
                ),
                (9420, "fixture response".to_owned()),
                (
                    9416,
                    "このチャンネルの自動応答を無効にしました。".to_owned()
                ),
                (9417, "状態: **無効**\nモード: `mention`".to_owned()),
                (9418, "このチャンネルの会話履歴を消去しました。".to_owned()),
                (
                    9422,
                    "このチャンネルの会話を有効にしました。モード: `mention`".to_owned()
                ),
                (9419, "history reset".to_owned()),
            ]
        );
        assert_eq!(
            backend
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "send_message")
                .count(),
            5
        );
        assert!(backend.sent_messages.lock().unwrap().contains(&(
            7,
            10,
            "画像生成結果".to_owned()
        )));
        assert!(backend.sent_attachments.lock().unwrap().iter().any(
            |(guild, channel, attachments)| {
                *guild == 7
                    && *channel == 10
                    && attachments
                        == &[("nelfie-image.png".to_owned(), b"\x89PNG\r\n\x1a\n".to_vec())]
            }
        ));
        let rate_units = |interaction_id| -> Result<u64> {
            let body = backend
                .interaction_details
                .lock()
                .unwrap()
                .iter()
                .find(|(id, operation, _, _)| {
                    *id == interaction_id && *operation == "original-edit"
                })
                .and_then(|(_, _, body, _)| body.clone())
                .context("image generation rate status response")?;
            body.split("残り: **")
                .nth(1)
                .and_then(|remaining| remaining.split(" / ").next())
                .context("rate response has remaining units")?
                .parse()
                .context("parse remaining rate units")
        };
        assert_eq!(rate_units(9437)? - rate_units(9435)?, 2);

        let thread_command = |id, path: &[&str], arguments| -> Result<GatewayInteraction> {
            let mut interaction = make_interaction(id, 100, path, arguments, false, false)?;
            interaction.channel = Some(serde_json::from_value(serde_json::json!({
                "id": "30",
                "type": 12
            }))?);
            Ok(interaction)
        };
        let thread_accesses_before_commands = backend
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == "channel_access")
            .count();
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            thread_command(9440, &["enable"], Vec::new())?,
            tokio::time::Instant::now(),
        )
        .await
        .context("enable Chat in the tracked Private Thread")?;
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            thread_command(
                9441,
                &["ask"],
                vec![string_argument("message", "thread-session-seed")],
            )?,
            tokio::time::Instant::now(),
        )
        .await
        .context("create a Chat session in the tracked Private Thread")?;

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let channel_accesses = backend
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| **call == "channel_access")
                    .count();
                if channel_accesses > thread_accesses_before_commands {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for command channel authorization tracking")?;
        let thread_reaction_key = format!(
            "kv/{}/{}",
            instance_key(&chat),
            hex(b"channel/30/reaction-history")
        );
        assert!(
            registry
                .lock()
                .unwrap()
                .db
                .get(thread_reaction_key.as_bytes())?
                .is_none()
        );

        let thread_deleted = serde_json::from_value::<ThreadDelete>(serde_json::json!({
            "guild_id": "7",
            "id": "30",
            "type": 12,
            "parent_id": "10"
        }))?;
        backend
            .events
            .send(Arc::new(GatewayEventEnvelope {
                event: Arc::new(GatewayEvent::ThreadDelete(thread_deleted)),
                received_at: tokio::time::Instant::now(),
            }))
            .map_err(|_| anyhow::anyhow!("send Private Thread deletion event"))?;
        let thread_state_keys = [
            "channel/30/enabled",
            "channel/30/mode",
            "channel/30/reaction-history",
        ]
        .map(|key| format!("kv/{}/{}", instance_key(&chat), hex(key.as_bytes())));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let state = registry.lock().unwrap();
                let absent =
                    thread_state_keys
                        .iter()
                        .try_fold(true, |absent, key| -> Result<bool> {
                            Ok(absent && state.db.get(key.as_bytes())?.is_none())
                        })?;
                if absent {
                    break Ok::<_, anyhow::Error>(());
                }
                drop(state);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for command-only Private Thread Chat state cleanup")??;

        backend
            .private_thread_deleted
            .store(true, Ordering::Relaxed);
        let reaction_event =
            |channel: u64, message: u64, emoji: &str| -> Result<Arc<GatewayEventEnvelope>> {
                let reaction = serde_json::from_value::<
                    twilight_model::gateway::payload::incoming::ReactionAdd,
                >(serde_json::json!({
                    "burst": false,
                    "channel_id": channel.to_string(),
                    "emoji": {"name": emoji},
                    "guild_id": "7",
                    "message_id": message.to_string(),
                    "user_id": "100"
                }))?;
                Ok(Arc::new(GatewayEventEnvelope {
                    event: Arc::new(GatewayEvent::ReactionAdd(Box::new(reaction))),
                    received_at: tokio::time::Instant::now(),
                }))
            };
        backend
            .events
            .send(reaction_event(30, 27, "🔥")?)
            .map_err(|_| anyhow::anyhow!("send Reaction after Private Thread deletion"))?;
        backend
            .events
            .send(reaction_event(10, 28, "💡")?)
            .map_err(|_| anyhow::anyhow!("send authorized Reaction after Thread deletion"))?;
        let channel_reaction_key = format!(
            "kv/{}/{}",
            instance_key(&chat),
            hex(b"channel/10/reaction-history")
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let state = registry.lock().unwrap();
                let contains_control = state
                    .db
                    .get(channel_reaction_key.as_bytes())?
                    .is_some_and(|value| String::from_utf8_lossy(&value).contains("💡"));
                if contains_control {
                    ensure!(
                        state.db.get(thread_reaction_key.as_bytes())?.is_none(),
                        "Reaction was delivered to a Private Thread after deletion"
                    );
                    break Ok::<_, anyhow::Error>(());
                }
                drop(state);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for post-deletion Event authorization check")??;

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            thread_command(
                9442,
                &["ask"],
                vec![string_argument("message", "thread-delete-reset-check")],
            )?,
            tokio::time::Instant::now(),
        )
        .await
        .context("verify Chat starts a new session after Private Thread deletion")?;
        assert!(backend.interaction_details.lock().unwrap().iter().any(
            |(id, operation, body, _)| {
                *id == 9442
                    && *operation == "original-edit"
                    && body.as_deref() == Some("thread session reset")
            }
        ));
        drop(plugins);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn lm_provider_tool_path_enforces_grants_guilds_and_returns_attachment_and_reply_results()
    -> Result<()> {
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let backend = ProbeDiscord::new(probe_send_permissions(), true, false, Arc::clone(&calls));
        registry.discord = Some(backend.clone());

        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let provider = registry.register(
            admin,
            7,
            attach_manifest(
                test_support::build_component(Some("provider_probe"))?,
                b"manifest_version: 1\nplugin: {id: fixture, version: '1.0.0', name: Fixture}\nuse: [core.plugin.config.get, extension.lm.tool.invoke]\nprovide: [extension.custom.fixture.probe, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate, extension.lm.tool.list, extension.lm.tool.invoke]\ntools: [lookup]\ncustom_contracts:\n  extension.custom.fixture.probe: {version: '1.0.0', request: 'request = uint', response: 'response = bool'}\n",
            ),
        )?;
        let lm_chat = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-lm-chat", "nelfie_lm_chat")?,
                include_bytes!("../../plugins/lm-chat/manifest.yaml"),
            ),
        )?;
        let discord_tools = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-discord-tools", "nelfie_discord_tools")?,
                include_bytes!("../../plugins/discord-tools/manifest.yaml"),
            ),
        )?;
        let attachment_tools = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-attachment-tools", "nelfie_attachment_tools")?,
                include_bytes!("../../plugins/attachment-tools/manifest.yaml"),
            ),
        )?;
        let discord_reply = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-discord-reply", "nelfie_discord_reply")?,
                include_bytes!("../../plugins/discord-reply/manifest.yaml"),
            ),
        )?;
        let mut consumer_guest =
            test_support::build_component(Some("lm_tool_path_consumer_probe"))?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: lm-tool-path-consumer, version: '1.0.0', name: LM Tool Path Consumer}\nuse: [extension.lm.chat.session.create, extension.lm.chat.session.run-turn, extension.lm.chat.session.close]\n",
            ),
        }
        .append_to_component(&mut consumer_guest);
        let consumer = registry.register(admin, 7, consumer_guest)?;

        for id in [&discord_tools, &attachment_tools, &discord_reply] {
            registry.installed.get_mut(id).unwrap().role_id = Some(PROBE_ROLE_ID);
        }
        registry.set_config(
            admin,
            &provider,
            &serde_json::json!({
                "tool_attachments": true,
                "verify_tool_context": true,
                "tool_path": true
            }),
        )?;
        registry.select(admin, &provider, Binding::LmProvider)?;
        registry.select(admin, &lm_chat, Binding::LmChat)?;
        registry.set_tool_grants(
            admin,
            &lm_chat,
            &[("fixture".to_owned(), "lookup".to_owned())],
        )?;
        registry.set_tool_grants(
            admin,
            &provider,
            &[
                ("discord-tools".to_owned(), "discord".to_owned()),
                ("discord-tools".to_owned(), "recent-messages".to_owned()),
                ("attachment-tools".to_owned(), "file".to_owned()),
                ("discord-reply".to_owned(), "send".to_owned()),
            ],
        )?;
        for (id, scope) in [
            (&discord_tools, "core.discord.channel.get"),
            (&discord_tools, "core.discord.message.get"),
            (&attachment_tools, "core.discord.message.get"),
            (&attachment_tools, "core.discord.message.list"),
            (&attachment_tools, "core.discord.attachment.read"),
            (&discord_reply, "core.discord.message.send"),
            (&consumer, "extension.lm.chat.session.create"),
            (&consumer, "extension.lm.chat.session.run-turn"),
            (&consumer, "extension.lm.chat.session.close"),
        ] {
            registry.approve(admin, id, scope, None)?;
        }
        ensure!(
            !registry.installed[&discord_tools]
                .grants
                .contains_key("core.discord.message.list"),
            "Discord Tools intentionally lacks the Message List Grant used by recent-messages"
        );

        let contexts = [
            ("provider", registry.start(admin, &provider)?),
            ("lm-chat", registry.start(admin, &lm_chat)?),
            ("discord-tools", registry.start(admin, &discord_tools)?),
            (
                "attachment-tools",
                registry.start(admin, &attachment_tools)?,
            ),
            ("discord-reply", registry.start(admin, &discord_reply)?),
            ("consumer", registry.start(admin, &consumer)?),
        ];
        let registry = Arc::new(Mutex::new(registry));
        let mut plugins = Vec::new();
        for (name, context) in contexts {
            plugins.push(
                super::super::RunningPlugin::launch(Arc::clone(&registry), context)
                    .await
                    .with_context(|| {
                        format!(
                            "launch {name} in the LM Tool path; calls={:?}; sent={:?}",
                            calls.lock().unwrap(),
                            backend.sent_messages.lock().unwrap()
                        )
                    })?,
            );
        }

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [
                "channel_access",
                "channel_access",
                "message",
                "channel_access",
                "message",
                "channel_access",
                "message",
                "channel_access",
                "read_attachment",
                "channel_access",
                "message",
                "send_message",
            ]
        );
        assert_eq!(
            backend.sent_messages.lock().unwrap().as_slice(),
            &[(7, 10, "<@12> File reviewed.".to_owned())]
        );
        assert_eq!(
            backend.sent_reply_metadata.lock().unwrap().as_slice(),
            &[(Some(21), vec![12])]
        );
        assert_eq!(
            backend.sent_attachments.lock().unwrap().as_slice(),
            &[(7, 10, Vec::new())]
        );
        drop(plugins);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn builtin_cron_persists_jobs_runs_due_work_and_routes_its_tool() -> Result<()> {
        use std::time::{SystemTime, UNIX_EPOCH};
        use twilight_model::application::interaction::{
            InteractionData,
            application_command::{CommandDataOption, CommandOptionValue},
        };

        fn approve_guild_scopes(
            registry: &mut Registry,
            admin: Administrator,
            id: &InstanceId,
        ) -> Result<()> {
            let scopes = registry.installed[id]
                .package
                .manifest()
                .uses
                .iter()
                .filter(|scope| registry.catalog.approval(scope) == Some(Approval::GuildAdmin))
                .cloned()
                .collect::<Vec<_>>();
            for scope in scopes {
                registry.approve(admin, id, &scope, None)?;
            }
            Ok(())
        }

        fn read_cron_state(
            registry: &Arc<Mutex<Registry>>,
            key: &[u8],
        ) -> Result<serde_json::Value> {
            let registry = registry.lock().unwrap();
            let bytes = registry
                .db
                .get(key)?
                .context("Cron state was not persisted")?;
            Ok(serde_json::from_slice(&bytes)?)
        }

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let backend = ProbeDiscord::new(
            probe_send_permissions(),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        backend._intent_sender.send_replace(Some(
            Intents::GUILDS | Intents::GUILD_MESSAGES | Intents::GUILD_MESSAGE_REACTIONS,
        ));
        registry.discord = Some(backend.clone());

        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let provider = registry.register(
            admin,
            7,
            attach_manifest(
                test_support::build_component(Some("provider_probe"))?,
                b"manifest_version: 1\nplugin: {id: fixture, version: '1.0.0', name: Fixture}\nuse: [core.plugin.config.get]\nprovide: [extension.custom.fixture.probe, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate, extension.lm.tool.list, extension.lm.tool.invoke]\ntools: [lookup]\ncustom_contracts:\n  extension.custom.fixture.probe: {version: '1.0.0', request: 'request = uint', response: 'response = bool'}\n",
            ),
        )?;
        let lm_chat = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-lm-chat", "nelfie_lm_chat")?,
                include_bytes!("../../plugins/lm-chat/manifest.yaml"),
            ),
        )?;
        let chat = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-chat", "nelfie_chat")?,
                include_bytes!("../../plugins/chat/manifest.yaml"),
            ),
        )?;
        let cron = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-cron", "nelfie_cron")?,
                include_bytes!("../../plugins/cron/manifest.yaml"),
            ),
        )?;
        registry.set_config(
            admin,
            &cron,
            &serde_json::json!({
                "timezone": "Asia/Tokyo",
                "rate_limit_window_seconds": 3600,
                "rate_limit_seconds_per_run": 1
            }),
        )?;
        for id in [&chat, &cron] {
            registry.installed.get_mut(id).unwrap().role_id = Some(PROBE_ROLE_ID);
            approve_guild_scopes(&mut registry, admin, id)?;
        }
        registry.set_tool_grants(
            admin,
            &lm_chat,
            &[
                ("fixture".to_owned(), "lookup".to_owned()),
                ("cron".to_owned(), "cron-tool".to_owned()),
            ],
        )?;
        registry.select(admin, &provider, Binding::LmProvider)?;
        registry.select(admin, &lm_chat, Binding::LmChat)?;

        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut state_key = kv_prefix(&cron);
        state_key.extend_from_slice(crate::plugin::database::hex(b"cron/state").as_bytes());
        registry.db.apply(&[Change::Put {
            key: state_key.clone(),
            value: serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "rate_line": 1,
                "jobs": [
                    {
                        "id": "cron-failing-job",
                        "channel_id": 10,
                        "schedule": "0 0 1 1 *",
                        "prompt": "fail-turn",
                        "created_by": 100,
                        "created_at": now.saturating_sub(300),
                        "last_run_at": null,
                        "next_run_at": now.saturating_sub(60)
                    },
                    {
                        "id": "cron-following-job",
                        "channel_id": 10,
                        "schedule": "0 0 1 1 *",
                        "prompt": "after-failure",
                        "created_by": 100,
                        "created_at": now.saturating_sub(300),
                        "last_run_at": null,
                        "next_run_at": now.saturating_sub(60)
                    }
                ]
            }))?,
        }])?;

        let provider_context = registry.start(admin, &provider)?;
        let lm_chat_context = registry.start(admin, &lm_chat)?;
        let chat_context = registry.start(admin, &chat)?;
        let cron_context = registry.start(admin, &cron)?;
        let registry = Arc::new(Mutex::new(registry));
        let _provider_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), provider_context).await?;
        let _lm_chat_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), lm_chat_context).await?;
        let _chat_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), chat_context).await?;
        let mut cron_plugin = Some(
            super::super::RunningPlugin::launch(Arc::clone(&registry), cron_context)
                .await
                .context("launch built-in Cron")?,
        );
        sync_test_commands(&registry, 7).await?;

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if backend.sent_messages.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .context("wait for due Cron jobs")?;
        let sent = backend.sent_messages.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "each due job should be attempted once");
        assert!(sent.iter().any(|(_, _, body)| {
            body.contains("scheduled cron task failed") && body.contains("cron-failing-job")
        }));
        assert!(
            sent.iter()
                .any(|(_, _, body)| body == "failed turn was not committed")
        );
        let state = read_cron_state(&registry, &state_key)?;
        let jobs = state["jobs"]
            .as_array()
            .context("Cron jobs must be an array")?;
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|job| {
            job["last_run_at"].as_u64().is_some()
                && job["next_run_at"].as_u64().is_some_and(|next| next > now)
        }));

        let make_interaction = |interaction_id: u64,
                                command_name: &str,
                                command_id: u64,
                                subcommand: &str,
                                arguments: Vec<CommandDataOption>| {
            let mut interaction =
                probe_application_command_interaction(interaction_id, 7, command_id);
            let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut()
            else {
                unreachable!();
            };
            command.name = command_name.to_owned();
            command.options = vec![CommandDataOption {
                name: subcommand.to_owned(),
                value: CommandOptionValue::SubCommand(arguments),
            }];
            interaction
        };
        let string_argument = |name: &str, value: &str| CommandDataOption {
            name: name.to_owned(),
            value: CommandOptionValue::String(value.to_owned()),
        };
        let cron_command_id = backend.guild_commands.lock().unwrap()[&7]["cron"];
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9701,
                "cron",
                cron_command_id,
                "add",
                vec![
                    string_argument("schedule", "0 0 1 1 *"),
                    string_argument("prompt", "command-created"),
                ],
            ),
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch /cron add")?;
        let state = read_cron_state(&registry, &state_key)?;
        let command_job = state["jobs"]
            .as_array()
            .context("Cron jobs must be an array")?
            .iter()
            .find(|job| job["prompt"] == "command-created")
            .context("/cron add did not persist its job")?;
        let command_job_id = command_job["id"]
            .as_str()
            .context("Cron job ID must be text")?
            .to_owned();
        let command_job_next_run = command_job["next_run_at"]
            .as_u64()
            .context("Cron next run must be an epoch timestamp")?;

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9702,
                "cron",
                cron_command_id,
                "test",
                vec![string_argument("id", &command_job_id)],
            ),
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch /cron test")?;
        let state = read_cron_state(&registry, &state_key)?;
        let tested_job = state["jobs"]
            .as_array()
            .context("Cron jobs must be an array")?
            .iter()
            .find(|job| job["id"] == command_job_id)
            .context("/cron test removed its job")?;
        assert!(tested_job["last_run_at"].as_u64().is_some());
        assert_eq!(
            tested_job["next_run_at"].as_u64(),
            Some(command_job_next_run)
        );
        assert_eq!(backend.sent_messages.lock().unwrap().len(), 3);

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9703,
                "cron",
                cron_command_id,
                "delete",
                vec![string_argument("id", &command_job_id)],
            ),
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch /cron delete")?;
        let state = read_cron_state(&registry, &state_key)?;
        assert!(
            state["jobs"]
                .as_array()
                .context("Cron jobs must be an array")?
                .iter()
                .all(|job| job["id"] != command_job_id)
        );

        let mut rate_status = probe_application_command_interaction(9705, 7, cron_command_id);
        let Some(InteractionData::ApplicationCommand(command)) = rate_status.data.as_mut() else {
            anyhow::bail!("Cron Rate status Interaction has no command data");
        };
        command.name = "cron".to_owned();
        command.options = vec![CommandDataOption {
            name: "rate".to_owned(),
            value: CommandOptionValue::SubCommandGroup(vec![CommandDataOption {
                name: "status".to_owned(),
                value: CommandOptionValue::SubCommand(Vec::new()),
            }]),
        }];
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            rate_status,
            tokio::time::Instant::now(),
        )
        .await
        .context("dispatch /cron rate status")?;
        let rate_status = backend
            .interaction_details
            .lock()
            .unwrap()
            .iter()
            .find(|(id, operation, _, _)| *id == 9705 && *operation == "original-edit")
            .and_then(|(_, _, body, _)| body.clone())
            .context("Cron Rate status response")?;
        assert!(rate_status.contains("このGuild共通のCron Rate状態"));
        assert!(rate_status.contains("毎時回復: **x3600 / 時間**"));
        assert!(rate_status.contains("全回復:"));
        let remaining: u64 = rate_status
            .split("残り: **x")
            .nth(1)
            .and_then(|value| value.split(" / x3600**").next())
            .context("Cron Rate status remaining capacity")?
            .parse()?;
        assert!(
            remaining < 3600,
            "rate status should reflect consumed Guild Rate"
        );

        let chat_command_id = backend.guild_commands.lock().unwrap()[&7]["chat"];
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(
                9704,
                "chat",
                chat_command_id,
                "ask",
                vec![string_argument("message", "cron-tool-create")],
            ),
            tokio::time::Instant::now(),
        )
        .await
        .context("invoke Cron Tool through /chat")?;
        let state = read_cron_state(&registry, &state_key)?;
        assert!(
            state["jobs"]
                .as_array()
                .context("Cron jobs must be an array")?
                .iter()
                .any(|job| job["prompt"] == "from cron tool")
        );
        assert!(
            backend
                .interaction_details
                .lock()
                .unwrap()
                .iter()
                .any(|(id, action, text, _)| *id == 9704
                    && *action == "original-edit"
                    && text
                        .as_deref()
                        .is_some_and(|text| text.starts_with("cron tool completed")))
        );

        drop(cron_plugin.take());
        let cron_context = registry.lock().unwrap().start(admin, &cron)?;
        cron_plugin = Some(
            super::super::RunningPlugin::launch(Arc::clone(&registry), cron_context)
                .await
                .context("restart built-in Cron")?,
        );
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert_eq!(backend.sent_messages.lock().unwrap().len(), 3);
        drop(cron_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_ping_and_status_commands_report_runtime_information() -> Result<()> {
        use twilight_model::application::interaction::InteractionData;

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        registry.discord = Some(backend.clone());
        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let ping = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-ping", "nelfie_ping")?,
                include_bytes!("../../plugins/ping/manifest.yaml"),
            ),
        )?;
        let status = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-status", "nelfie_status")?,
                include_bytes!("../../plugins/status/manifest.yaml"),
            ),
        )?;
        for id in [&ping, &status] {
            registry.installed.get_mut(id).unwrap().role_id = Some(PROBE_ROLE_ID);
        }
        for (id, scopes) in [
            (
                &ping,
                &[
                    "core.discord.interaction.respond",
                    "core.discord.interaction.original.edit",
                ][..],
            ),
            (
                &status,
                &[
                    "core.discord.current-user.get",
                    "core.discord.interaction.respond",
                ][..],
            ),
        ] {
            for scope in scopes {
                registry.approve(admin, id, scope, None)?;
            }
        }
        let contexts = [
            registry.start(admin, &ping)?,
            registry.start(admin, &status)?,
        ];
        let registry = Arc::new(Mutex::new(registry));
        let mut plugins = Vec::new();
        for context in contexts {
            plugins
                .push(super::super::RunningPlugin::launch(Arc::clone(&registry), context).await?);
        }
        sync_test_commands(&registry, 7).await?;

        for (id, root) in [(9351, "ping"), (9352, "status")] {
            let mut interaction = probe_application_command_interaction(
                id,
                7,
                backend.guild_commands.lock().unwrap()[&7][root],
            );
            let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut()
            else {
                anyhow::bail!("probe did not produce a chat input interaction");
            };
            command.name = root.to_owned();
            command.options.clear();
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                interaction,
                tokio::time::Instant::now(),
            )
            .await
            .with_context(|| format!("dispatch /{root}"))?;
        }

        let details = backend.interaction_details.lock().unwrap();
        let pong = details
            .iter()
            .find(|(id, operation, _, _)| *id == 9351 && *operation == "original-edit")
            .and_then(|(_, _, text, _)| text.as_deref())
            .with_context(|| format!("ping edited its initial response: {details:?}"))?;
        let elapsed = pong
            .split_whitespace()
            .find_map(|word| word.strip_suffix("ms"))
            .with_context(|| format!("ping returned latency in milliseconds: {pong:?}"))?;
        elapsed.parse::<u64>()?;
        drop(details);
        let details = backend.interaction_details.lock().unwrap();
        let status = details
            .iter()
            .find(|(id, operation, _, _)| *id == 9352 && *operation == "respond")
            .and_then(|(_, _, text, _)| text.as_deref())
            .context("status command response embeds")?;
        assert!(status.contains("v0.2.0"));
        assert!(status.contains(&format!(
            "{} / {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )));
        assert!(status.contains(&PROBE_BOT_ID.to_string()));
        drop(plugins);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_bot_health_command_reports_discord_and_guild_plugin_status() -> Result<()> {
        use twilight_model::application::interaction::InteractionData;

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        registry.discord = Some(backend.clone());

        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let health = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-bot-health", "nelfie_bot_health")?,
                include_bytes!("../../plugins/bot-health/manifest.yaml"),
            ),
        )?;
        let mut disabled_component = wasm_encoder::Component::new().finish();
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: disabled-probe, version: '1.0.0', name: Disabled Probe}\n",
            ),
        }
        .append_to_component(&mut disabled_component);
        let _disabled = registry.register(admin, 7, disabled_component)?;
        registry.installed.get_mut(&health).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.bot-control.guild.plugin.list",
            "core.discord.guild.get",
            "core.discord.interaction.defer",
            "core.discord.interaction.original.edit",
        ] {
            registry.approve(admin, &health, scope, None)?;
        }
        let health_context = registry.start(admin, &health)?;
        let registry = Arc::new(Mutex::new(registry));
        let health_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), health_context)
                .await
                .context("launch built-in Bot Health")?;
        sync_test_commands(&registry, 7).await?;

        let command_id = backend.guild_commands.lock().unwrap()[&7]["bot-health"];
        let mut interaction = probe_application_command_interaction(9301, 7, command_id);
        let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut() else {
            anyhow::bail!("probe did not produce a chat input interaction");
        };
        command.name = "bot-health".to_owned();
        command.options.clear();
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            interaction,
            tokio::time::Instant::now(),
        )
        .await?;

        assert!(backend.calls.lock().unwrap().contains(&"guild"));
        let details = backend.interaction_details.lock().unwrap();
        assert_eq!(details[0], (9301, "defer", None, Some(true)));
        let health = details
            .iter()
            .find(|(id, action, _, _)| *id == 9301 && *action == "original-edit")
            .and_then(|(_, _, text, _)| text.as_deref())
            .context("Bot Health edited its response")?;
        assert!(health.contains("Discord REST: OK (guild-7)"));
        assert!(health.contains("Plugins: 1 enabled / 2 installed"));

        drop(health_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_discord_tool_returns_message_history_pages_through_core() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let mut discord_guest =
            build_workspace_component("nelfie-discord-tools", "nelfie_discord_tools")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/discord-tools/manifest.yaml")),
        }
        .append_to_component(&mut discord_guest);

        let mut consumer_guest =
            test_support::build_component(Some("discord_tools_consumer_probe"))?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: discord-tool-consumer, version: '1.0.0', name: Discord Tool Consumer}\nuse:\n  - extension.lm.tool.list\n  - extension.lm.tool.invoke\n",
            ),
        }
        .append_to_component(&mut consumer_guest);

        let discord_tool = registry.register(admin, 7, discord_guest)?;
        let consumer = registry.register(admin, 7, consumer_guest)?;
        registry.installed.get_mut(&discord_tool).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.discord.guild.channels.list",
            "core.discord.channel.get",
            "core.discord.message.get",
            "core.discord.message.list",
            "core.discord.message.edit",
            "core.discord.reaction.add",
            "core.discord.reaction.remove-own",
            "core.discord.thread.create",
            "core.discord.guild.member.search",
            "core.discord.member.get",
            "core.discord.member.profile.image.read",
            "core.discord.user.profile.get",
            "core.discord.user.profile.image.read",
            "core.discord.voice.state.list",
        ] {
            registry.approve(admin, &discord_tool, scope, None)?;
        }
        registry.set_tool_grants(
            admin,
            &consumer,
            &[
                ("discord-tools".to_owned(), "recent-messages".to_owned()),
                ("discord-tools".to_owned(), "discord".to_owned()),
            ],
        )?;
        let calls = Arc::new(Mutex::new(Vec::new()));
        let backend = ProbeDiscord::new(
            probe_discord_tool_permissions(),
            true,
            false,
            Arc::clone(&calls),
        );
        backend._intent_sender.send_replace(Some(
            Intents::GUILDS
                | Intents::GUILD_MESSAGES
                | Intents::GUILD_VOICE_STATES
                | Intents::GUILD_MEMBERS,
        ));
        registry.discord = Some(backend);
        let discord_context = registry.start(admin, &discord_tool)?;
        let consumer_context = registry.start(admin, &consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let discord_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), discord_context)
                .await
                .context("launch built-in Discord Tools")?;
        let consumer_plugin = super::super::RunningPlugin::launch(registry, consumer_context)
            .await
            .map_err(|error| {
                anyhow::Error::msg(format!(
                    "{error:#}; Discord calls={:?}",
                    calls.lock().unwrap()
                ))
            })?;

        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "messages")
                .count(),
            3
        );
        assert!(calls.lock().unwrap().contains(&"user_profile"));
        assert!(calls.lock().unwrap().contains(&"guild_member"));
        drop(consumer_plugin);
        drop(discord_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_discord_tool_returns_global_profile_without_member_scope() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;

        let mut discord_guest =
            build_workspace_component("nelfie-discord-tools", "nelfie_discord_tools")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/discord-tools/manifest.yaml")),
        }
        .append_to_component(&mut discord_guest);
        let mut consumer_guest =
            test_support::build_component(Some("discord_tools_profile_fallback_probe"))?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: profile-fallback-consumer, version: '1.0.0', name: Profile Fallback Consumer}\nuse:\n  - extension.lm.tool.list\n  - extension.lm.tool.invoke\n",
            ),
        }
        .append_to_component(&mut consumer_guest);

        let discord_tool = registry.register(admin, 7, discord_guest)?;
        let consumer = registry.register(admin, 7, consumer_guest)?;
        registry.installed.get_mut(&discord_tool).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.discord.user.profile.get",
            "core.discord.user.profile.image.read",
        ] {
            registry.approve(admin, &discord_tool, scope, None)?;
        }
        registry.set_tool_grants(
            admin,
            &consumer,
            &[("discord-tools".to_owned(), "discord".to_owned())],
        )?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        registry.discord = Some(ProbeDiscord::new(
            probe_discord_tool_permissions(),
            true,
            false,
            Arc::clone(&calls),
        ));
        let discord_context = registry.start(admin, &discord_tool)?;
        let consumer_context = registry.start(admin, &consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let discord_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), discord_context)
                .await
                .context("launch built-in Discord Tools without Guild Member grant")?;
        let consumer_plugin = super::super::RunningPlugin::launch(registry, consumer_context)
            .await
            .context("run global profile fallback consumer")?;

        assert!(calls.lock().unwrap().contains(&"user_profile"));
        assert!(!calls.lock().unwrap().contains(&"guild_member"));
        drop(consumer_plugin);
        drop(discord_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_discord_reply_posts_once_to_the_request_context() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;

        let mut reply_guest =
            build_workspace_component("nelfie-discord-reply", "nelfie_discord_reply")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/discord-reply/manifest.yaml")),
        }
        .append_to_component(&mut reply_guest);
        let mut consumer_guest =
            test_support::build_component(Some("discord_reply_consumer_probe"))?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: discord-reply-consumer, version: '1.0.0', name: Discord Reply Consumer}\nuse:\n  - extension.lm.tool.list\n  - extension.lm.tool.invoke\n",
            ),
        }
        .append_to_component(&mut consumer_guest);

        let reply = registry.register(admin, 7, reply_guest)?;
        let consumer = registry.register(admin, 7, consumer_guest)?;
        registry.installed.get_mut(&reply).unwrap().role_id = Some(PROBE_ROLE_ID);
        registry.approve(admin, &reply, "core.discord.message.send", None)?;
        registry.set_tool_grants(
            admin,
            &consumer,
            &[("discord-reply".to_owned(), "send".to_owned())],
        )?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let backend = ProbeDiscord::new(probe_send_permissions(), true, false, Arc::clone(&calls));
        registry.discord = Some(backend.clone());
        let reply_context = registry.start(admin, &reply)?;
        let consumer_context = registry.start(admin, &consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let reply_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), reply_context)
                .await
                .context("launch built-in Discord Reply")?;
        let consumer_plugin = super::super::RunningPlugin::launch(registry, consumer_context)
            .await
            .context("run reply-context consumer")?;

        assert_eq!(
            *backend.sent_messages.lock().unwrap(),
            vec![
                (7, 10, "<@100> Ready when you are.".to_owned()),
                (7, 10, "Posted to a selected channel.".to_owned()),
            ]
        );
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .iter()
                .filter(|call| **call == "send_message")
                .count(),
            2
        );
        drop(consumer_plugin);
        drop(reply_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_modal_builder_posts_a_stateless_trigger_and_opens_its_form() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let backend = ProbeDiscord::new(
            probe_send_permissions(),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        registry.discord = Some(backend.clone());

        let mut modal_builder =
            build_workspace_component("nelfie-modal-builder", "nelfie_modal_builder")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/modal-builder/manifest.yaml")),
        }
        .append_to_component(&mut modal_builder);
        let mut consumer = test_support::build_component(Some("modal_builder_consumer_probe"))?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: modal-builder-consumer, version: '1.0.0', name: Modal Builder Consumer}\nuse:\n  - extension.lm.tool.list\n  - extension.lm.tool.invoke\n",
            ),
        }
        .append_to_component(&mut consumer);

        let modal_builder_id = registry.register(admin, 7, modal_builder)?;
        let consumer_id = registry.register(admin, 7, consumer)?;
        registry
            .installed
            .get_mut(&modal_builder_id)
            .unwrap()
            .role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.discord.message.send",
            "core.discord.event.subscribe",
            "core.discord.interaction.modal.open",
            "core.discord.interaction.respond",
        ] {
            registry.approve(admin, &modal_builder_id, scope, None)?;
        }
        registry.set_tool_grants(
            admin,
            &consumer_id,
            &[("modal-builder".to_owned(), "modal-builder".to_owned())],
        )?;

        let modal_builder_context = registry.start(admin, &modal_builder_id)?;
        let consumer_context = registry.start(admin, &consumer_id)?;
        let registry = Arc::new(Mutex::new(registry));
        let modal_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), modal_builder_context)
                .await
                .context("launch built-in Modal Builder")?;
        let consumer_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), consumer_context)
                .await
                .context("run the modal trigger consumer")?;

        assert_eq!(
            *backend.sent_messages.lock().unwrap(),
            vec![(7, 10, "回答してください。".to_owned())]
        );
        let trigger_id = backend
            .sent_button_ids
            .lock()
            .unwrap()
            .first()
            .cloned()
            .context("modal trigger button was not sent")?;
        ensure!(
            trigger_id.starts_with("modal_builder:open:v1:") && trigger_id.chars().count() <= 100,
            "button custom_id is not a bounded stateless modal trigger"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if backend.events.receiver_count() > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .context("wait for Modal Builder's Button subscription")?;

        let mut interaction = probe_gateway_interaction(9501, false);
        let Some(twilight_model::application::interaction::InteractionData::MessageComponent(data)) =
            interaction.data.as_mut()
        else {
            anyhow::bail!("probe interaction is not a button interaction");
        };
        data.custom_id = trigger_id.clone();
        backend
            .events
            .send(Arc::new(GatewayEventEnvelope {
                event: Arc::new(GatewayEvent::InteractionCreate(Box::new(
                    InteractionCreate(interaction),
                ))),
                received_at: tokio::time::Instant::now(),
            }))
            .map_err(|_| anyhow::anyhow!("send modal trigger click"))?;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !backend.modal_forms.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "wait for the stateless modal to open: {error}; trigger={trigger_id}; plugin_live={}; receivers={}; calls={:?}; interaction calls={:?}",
                modal_plugin.context().is_live(),
                backend.events.receiver_count(),
                backend.calls.lock().unwrap(),
                backend.interaction_calls.lock().unwrap(),
            )
        })?;
        assert_eq!(
            *backend.modal_forms.lock().unwrap(),
            vec![(
                9501,
                "modal_builder:submit:feedback".to_owned(),
                "フィードバック".to_owned(),
                vec![("answer".to_owned(), "回答".to_owned(), true, true, None)]
            )]
        );

        drop(consumer_plugin);
        drop(modal_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_attachment_tool_returns_only_a_granted_message_attachment() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;

        let mut attachment_guest =
            build_workspace_component("nelfie-attachment-tools", "nelfie_attachment_tools")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!(
                "../../plugins/attachment-tools/manifest.yaml"
            )),
        }
        .append_to_component(&mut attachment_guest);
        let consumer_guest = test_support::build_component(Some("attachment_tool_consumer_probe"))?;
        let consumer_manifest = |id: &str| {
            format!(
                "manifest_version: 1\nplugin: {{id: {id}, version: '1.0.0', name: Attachment Tool Consumer}}\nuse:\n  - core.plugin.config.get\n  - extension.lm.tool.list\n  - extension.lm.tool.invoke\n"
            )
        };
        let with_manifest = |mut guest: Vec<u8>, manifest: String| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Owned(manifest.into_bytes()),
            }
            .append_to_component(&mut guest);
            guest
        };

        let attachment_tool = registry.register(admin, 7, attachment_guest)?;
        let allowed_consumer = registry.register(
            admin,
            7,
            with_manifest(
                consumer_guest.clone(),
                consumer_manifest("attachment-tool-allowed"),
            ),
        )?;
        let denied_consumer = registry.register(
            admin,
            7,
            with_manifest(consumer_guest, consumer_manifest("attachment-tool-denied")),
        )?;
        registry
            .installed
            .get_mut(&attachment_tool)
            .unwrap()
            .role_id = Some(PROBE_ROLE_ID);
        registry.approve(admin, &attachment_tool, "core.discord.message.get", None)?;
        registry.approve(admin, &attachment_tool, "core.discord.message.list", None)?;
        registry.approve(
            admin,
            &attachment_tool,
            "core.discord.attachment.read",
            None,
        )?;
        for consumer in [&allowed_consumer, &denied_consumer] {
            registry.set_tool_grants(
                admin,
                consumer,
                &[("attachment-tools".to_owned(), "file".to_owned())],
            )?;
        }
        registry.set_config(
            admin,
            &allowed_consumer,
            &serde_json::json!({"mode": "allowed"}),
        )?;
        registry.set_config(
            admin,
            &denied_consumer,
            &serde_json::json!({"mode": "denied"}),
        )?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::clone(&calls),
        );
        registry.discord = Some(backend);
        let attachment_context = registry.start(admin, &attachment_tool)?;
        let allowed_context = registry.start(admin, &allowed_consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let attachment_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), attachment_context).await?;
        let allowed_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), allowed_context).await?;

        let successful_reads = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == "read_attachment")
            .count();
        assert_eq!(successful_reads, 2);
        assert!(calls.lock().unwrap().contains(&"messages"));

        let denied_context = {
            let mut registry = registry.lock().unwrap();
            registry.revoke(admin, &attachment_tool, "core.discord.attachment.read")?;
            registry.start(admin, &denied_consumer)?
        };
        let denied_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), denied_context).await?;
        let reads_after_denial = calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| **call == "read_attachment")
            .count();
        assert_eq!(reads_after_denial, successful_reads);

        drop(denied_plugin);
        drop(allowed_plugin);
        drop(attachment_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_document_tools_returns_preview_then_publishes_its_bound_draft() -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        const JOB_ID: &str = "0123456789abcdef0123456789abcdef";
        const PREVIEW: &[u8] = b"%PDF-preview";
        const OUTPUT: &[u8] = b"%PDF-output";

        async fn read_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>)> {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                bytes.push(stream.read_u8().await?);
                ensure!(
                    bytes.len() < 16 * 1024,
                    "fixture HTTP headers exceeded limit"
                );
            }
            let header_len = bytes.len();
            let headers = String::from_utf8_lossy(&bytes).into_owned();
            let mut lines = headers.lines();
            let request = lines.next().unwrap_or_default();
            let mut parts = request.split_ascii_whitespace();
            let method = parts.next().unwrap_or_default().to_owned();
            let path = parts.next().unwrap_or_default().to_owned();
            let content_length = lines
                .filter_map(|line| line.split_once(':'))
                .find_map(|(name, value)| {
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            ensure!(
                content_length <= 1024 * 1024,
                "fixture HTTP body exceeded limit"
            );
            while bytes.len() < header_len + content_length {
                bytes.push(stream.read_u8().await?);
            }
            Ok((method, path, bytes[header_len..].to_vec()))
        }

        async fn respond(
            stream: &mut TcpStream,
            status: &str,
            mime: &str,
            body: &[u8],
        ) -> Result<()> {
            let headers = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await?;
            stream.write_all(body).await?;
            Ok(())
        }

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = Arc::clone(&requests);
        let mut server = tokio::spawn(async move {
            for _ in 0..6 {
                let (mut stream, _) = listener.accept().await?;
                let (method, path, body) = read_request(&mut stream).await?;
                server_requests
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone()));
                match (method.as_str(), path.as_str()) {
                    ("POST", "/v1/jobs") => {
                        let request: serde_json::Value = serde_json::from_slice(&body)?;
                        ensure!(
                            request["engine"] == "typst"
                                && request["format"] == "pdf"
                                && request["source"]["name"] == "main.typ",
                            "Plugin sent an unexpected Typst request: {request}"
                        );
                        let accepted = serde_json::json!({"job_id": JOB_ID}).to_string();
                        respond(
                            &mut stream,
                            "202 Accepted",
                            "application/json",
                            accepted.as_bytes(),
                        )
                        .await?;
                    }
                    ("GET", path) if path == format!("/v1/jobs/{JOB_ID}") => {
                        let state = serde_json::json!({
                            "status": "completed",
                            "page_count": 1,
                            "warnings": [],
                            "preview": {"mime": "application/pdf", "length": PREVIEW.len()},
                            "files": [{
                                "index": 0,
                                "name": "result.pdf",
                                "mime": "application/pdf",
                                "length": OUTPUT.len()
                            }],
                            "error_code": null
                        })
                        .to_string();
                        respond(&mut stream, "200 OK", "application/json", state.as_bytes())
                            .await?;
                    }
                    ("GET", path) if path == format!("/v1/jobs/{JOB_ID}/preview") => {
                        respond(&mut stream, "200 OK", "application/pdf", PREVIEW).await?;
                    }
                    ("GET", path) if path == format!("/v1/jobs/{JOB_ID}/files/0") => {
                        respond(&mut stream, "200 OK", "application/pdf", OUTPUT).await?;
                    }
                    ("DELETE", path) if path == format!("/v1/jobs/{JOB_ID}") => {
                        respond(&mut stream, "204 No Content", "application/json", b"").await?;
                    }
                    _ => anyhow::bail!("unexpected Renderer request: {method} {path}"),
                }
            }
            Ok::<_, anyhow::Error>(())
        });

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let mut document_guest =
            build_workspace_component("nelfie-document-tools", "nelfie_document_tools")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/document-tools/manifest.yaml")),
        }
        .append_to_component(&mut document_guest);
        let mut consumer_guest =
            test_support::build_component(Some("document_tools_consumer_probe"))?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(
                b"manifest_version: 1\nplugin: {id: document-tools-consumer, version: '1.0.0', name: Document Tools Consumer}\nuse: [extension.lm.tool.list, extension.lm.tool.invoke]\n",
            ),
        }
        .append_to_component(&mut consumer_guest);

        let document_tools = registry.register(admin, 7, document_guest)?;
        let consumer = registry.register(admin, 7, consumer_guest)?;
        registry.installed.get_mut(&document_tools).unwrap().role_id = Some(PROBE_ROLE_ID);
        registry.set_config(
            admin,
            &document_tools,
            &serde_json::json!({"worker_origin": origin}),
        )?;
        registry.approve_http(Administrator::Bot, &document_tools, &[&origin])?;
        registry.approve(admin, &document_tools, "core.discord.message.send", None)?;
        registry.set_tool_grants(
            admin,
            &consumer,
            &[
                ("document-tools".to_owned(), "typst-render".to_owned()),
                ("document-tools".to_owned(), "typst-publish".to_owned()),
            ],
        )?;

        let calls = Arc::new(Mutex::new(Vec::new()));
        let backend = ProbeDiscord::new(probe_send_permissions(), true, false, calls);
        registry.discord = Some(backend.clone());
        let document_context = registry.start(admin, &document_tools)?;
        let consumer_context = registry.start(admin, &consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let document_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), document_context)
                .await
                .context("launch built-in Document Tools")?;
        let consumer_plugin = match super::super::RunningPlugin::launch(
            Arc::clone(&registry),
            consumer_context,
        )
        .await
        {
            Ok(plugin) => plugin,
            Err(error) => {
                let server_result =
                    tokio::time::timeout(Duration::from_millis(250), &mut server).await;
                anyhow::bail!(
                    "run Typst preview and publish through LM Tool: {error:#}; renderer requests={:?}; server state={server_result:?}",
                    requests.lock().unwrap()
                );
            }
        };

        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .context("Renderer mock did not finish the end-to-end flow")???;
        assert_eq!(
            *requests.lock().unwrap(),
            vec![
                ("POST".to_owned(), "/v1/jobs".to_owned()),
                ("GET".to_owned(), format!("/v1/jobs/{JOB_ID}")),
                ("GET".to_owned(), format!("/v1/jobs/{JOB_ID}/preview")),
                ("GET".to_owned(), format!("/v1/jobs/{JOB_ID}")),
                ("GET".to_owned(), format!("/v1/jobs/{JOB_ID}/files/0")),
                ("DELETE".to_owned(), format!("/v1/jobs/{JOB_ID}")),
            ]
        );
        assert_eq!(
            *backend.sent_messages.lock().unwrap(),
            vec![(7, 10, "レビュー済みのTypst出力です。".to_owned())]
        );
        assert_eq!(
            *backend.sent_attachments.lock().unwrap(),
            vec![(7, 10, vec![("result.pdf".to_owned(), OUTPUT.to_vec())])]
        );

        drop(consumer_plugin);
        drop(document_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_voice_tool_uses_granted_voicevox_http_and_streams_pcm_through_its_queue()
    -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        async fn read_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>)> {
            let mut bytes = Vec::new();
            while !bytes.ends_with(b"\r\n\r\n") {
                bytes.push(stream.read_u8().await?);
                ensure!(
                    bytes.len() < 16 * 1024,
                    "HTTP request headers exceed fixture limit"
                );
            }
            let header_len = bytes.len();
            let headers = String::from_utf8_lossy(&bytes).into_owned();
            let request_line = headers.lines().next().unwrap_or_default().to_owned();
            let content_type = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-type")
                        .then(|| value.trim().to_owned())
                })
                .unwrap_or_default();
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while bytes.len() < header_len + content_length {
                bytes.push(stream.read_u8().await?);
                ensure!(
                    bytes.len() < 64 * 1024,
                    "HTTP request body exceeds fixture limit"
                );
            }
            Ok((request_line, content_type, bytes[header_len..].to_vec()))
        }

        async fn respond(stream: &mut TcpStream, content_type: &str, body: &[u8]) -> Result<()> {
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(headers.as_bytes()).await?;
            stream.write_all(body).await?;
            Ok(())
        }

        async fn respond_wav_before_eof(
            stream: &mut TcpStream,
            body: &[u8],
            voice: &ProbeVoiceBackend,
        ) -> Result<()> {
            let first_frame_end = 44 + 3_840;
            anyhow::ensure!(body.len() > first_frame_end);
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await?;
            async fn write_chunk(stream: &mut TcpStream, bytes: &[u8]) -> Result<()> {
                stream
                    .write_all(format!("{:X}\r\n", bytes.len()).as_bytes())
                    .await?;
                stream.write_all(bytes).await?;
                stream.write_all(b"\r\n").await?;
                stream.flush().await?;
                Ok(())
            }
            let mut start = 0;
            for end in [7, 13, 27, 39, 44, 100, 1_920, first_frame_end] {
                write_chunk(stream, &body[start..end]).await?;
                start = end;
            }
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                loop {
                    if !voice.sent_frames.lock().unwrap().is_empty() {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .context("voice playback waited for the complete WAV response")?;
            write_chunk(stream, &body[first_frame_end..]).await?;
            stream.write_all(b"0\r\n\r\n").await?;
            Ok(())
        }

        fn wav_48khz_stereo(pcm: &[i16]) -> Vec<u8> {
            let mut data = Vec::with_capacity(pcm.len() * 2);
            for sample in pcm {
                data.extend_from_slice(&sample.to_le_bytes());
            }
            let mut wav = Vec::with_capacity(44 + data.len());
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&48_000u32.to_le_bytes());
            wav.extend_from_slice(&192_000u32.to_le_bytes());
            wav.extend_from_slice(&4u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
            wav.extend_from_slice(&data);
            wav
        }

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let authority = listener.local_addr()?.to_string();
        let origin = format!("http://{authority}");
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let mut voice_guest =
            build_workspace_component("nelfie-voice-channel", "nelfie_voice_channel")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/voice-channel/manifest.yaml")),
        }
        .append_to_component(&mut voice_guest);
        let consumer_guest = test_support::build_component(Some("voice_channel_consumer_probe"))?;
        let consumer_manifest = b"manifest_version: 1\nplugin: {id: voice-tool-consumer, version: '1.0.0', name: Voice Tool Consumer}\nuse: [core.plugin.config.get, extension.lm.tool.list, extension.lm.tool.invoke]\n";
        let mut consumer_guest = consumer_guest;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(consumer_manifest),
        }
        .append_to_component(&mut consumer_guest);

        let voice_instance = registry.register(admin, 7, voice_guest)?;
        let consumer = registry.register(admin, 7, consumer_guest)?;
        registry.installed.get_mut(&voice_instance).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.discord.current-user.get",
            "core.discord.event.subscribe",
            "core.discord.voice.state.get",
            "core.discord.voice.join",
            "core.discord.voice.audio.send-f32",
            "core.discord.voice.leave",
            "core.storage.kv.get",
            "core.storage.kv.set",
            "core.storage.kv.compare-exchange",
            "core.storage.kv.delete",
        ] {
            registry.approve(admin, &voice_instance, scope, None)?;
        }
        registry.set_config(
            admin,
            &voice_instance,
            &serde_json::json!({"base_url": origin, "speaker": 3}),
        )?;
        registry.set_config(
            admin,
            &consumer,
            &serde_json::json!({"expect_denied": true}),
        )?;
        registry.set_tool_grants(
            admin,
            &consumer,
            &[
                ("voice-channel".to_owned(), "speak".to_owned()),
                ("voice-channel".to_owned(), "voicevox".to_owned()),
            ],
        )?;

        let granted_permissions = Permissions::CONNECT | Permissions::SPEAK;
        let backend = ProbeDiscord::new(
            voice_permissions(granted_permissions, granted_permissions),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        backend.voice_channel.store(true, Ordering::Relaxed);
        let voice = ProbeVoiceBackend::new(false);
        *backend.voice.lock().unwrap() = Some(voice.clone());
        registry.discord = Some(backend.clone());
        let voice_context = registry.start(admin, &voice_instance)?;
        let denied_context = registry.start(admin, &consumer)?;
        let registry = Arc::new(Mutex::new(registry));
        let voice_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), voice_context)
                .await
                .context("launch built-in Voice Channel")?;
        let denied_consumer =
            super::super::RunningPlugin::launch(Arc::clone(&registry), denied_context)
                .await
                .context("check Voice Channel HTTP grant")?;
        assert_eq!(voice.join_count.load(Ordering::Relaxed), 0);
        assert_eq!(voice.send_count.load(Ordering::Relaxed), 0);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "unapproved VOICEVOX origin received a request"
        );
        drop(denied_consumer);
        drop(voice_plugin);

        let (voice_context, consumer_context) = {
            let mut registry = registry.lock().unwrap();
            registry.approve_http(Administrator::Bot, &voice_instance, &[&origin])?;
            registry.set_config(
                admin,
                &consumer,
                &serde_json::json!({"expect_denied": false}),
            )?;
            (
                registry.start(admin, &voice_instance)?,
                registry.start(admin, &consumer)?,
            )
        };
        let voice_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), voice_context)
                .await
                .context("launch approved Voice Channel")?;
        let consumer_task = tokio::spawn(super::super::RunningPlugin::launch(
            Arc::clone(&registry),
            consumer_context,
        ));

        let (mut speakers_stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                .await
                .context("waiting for VOICEVOX speaker catalog request")??;
        let (request_line, _, _) = read_request(&mut speakers_stream).await?;
        ensure!(request_line.starts_with("GET /speakers HTTP/1.1"));
        respond(
            &mut speakers_stream,
            "application/json",
            r#"[{"name":"四国めたん","styles":[{"name":"ノーマル","id":2}]}]"#.as_bytes(),
        )
        .await?;
        drop(speakers_stream);

        let (mut query_stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                .await
                .context(format!(
                    "waiting for VOICEVOX audio_query request; voice join/send/leave: {}/{}/{}",
                    voice.join_count.load(Ordering::Relaxed),
                    voice.send_count.load(Ordering::Relaxed),
                    voice.leave_count.load(Ordering::Relaxed),
                ))??;
        let (request_line, _, query_body) = read_request(&mut query_stream).await?;
        let request_target = request_line
            .split_whitespace()
            .nth(1)
            .context("missing VOICEVOX audio_query target")?;
        let query_url = Url::parse(&format!("{origin}{request_target}"))?;
        ensure!(request_line.starts_with("POST /audio_query?"));
        assert_eq!(
            query_url
                .query_pairs()
                .find(|(key, _)| key == "text")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some("こんにちは")
        );
        assert_eq!(
            query_url
                .query_pairs()
                .find(|(key, _)| key == "speaker")
                .map(|(_, value)| value.into_owned())
                .as_deref(),
            Some("2")
        );
        assert!(query_body.is_empty());
        respond(
            &mut query_stream,
            "application/json",
            br#"{"accent_phrases":[],"speedScale":1.0,"pitchScale":0.0,"intonationScale":1.0,"volumeScale":1.0,"prePhonemeLength":0.1,"postPhonemeLength":0.1,"outputSamplingRate":24000,"outputStereo":false}"#,
        )
        .await?;
        drop(query_stream);

        let (mut synthesis_stream, _) =
            tokio::time::timeout(std::time::Duration::from_secs(3), listener.accept())
                .await
                .context("waiting for VOICEVOX synthesis request")??;
        let (request_line, content_type, request_body) =
            read_request(&mut synthesis_stream).await?;
        ensure!(request_line.starts_with("POST /synthesis?speaker=2 HTTP/1.1"));
        assert_eq!(content_type, "application/json");
        let sent_query: serde_json::Value = serde_json::from_slice(&request_body)?;
        assert_eq!(sent_query["outputSamplingRate"], 48_000);
        assert_eq!(sent_query["outputStereo"], true);

        let source_samples = (0..3_840)
            .map(|index| (index as i16).wrapping_sub(1_500))
            .collect::<Vec<_>>();
        let wav = wav_48khz_stereo(&source_samples);
        respond_wav_before_eof(&mut synthesis_stream, &wav, &voice).await?;
        drop(synthesis_stream);
        let expected_samples = source_samples
            .chunks_exact(2)
            .flat_map(|pair| {
                [
                    f32::from(pair[0]) / 32_768.0,
                    (f32::from(pair[1]) / 32_768.0) * 0.75,
                ]
            })
            .collect::<Vec<_>>();

        let consumer_result =
            tokio::time::timeout(std::time::Duration::from_secs(5), consumer_task)
                .await
                .context("waiting for Voice Tool completion")??;
        let voice_plugin_live = registry
            .lock()
            .unwrap()
            .plugin_status(7, "voice-channel")?
            .enabled;
        let consumer_plugin = consumer_result.context(format!(
            "voice tool consumer failed; voice plugin live: {voice_plugin_live}; Discord calls: {:?}; voice join/send/leave: {}/{}/{}; frames: {}",
            *backend.calls.lock().unwrap(),
            voice.join_count.load(Ordering::Relaxed),
            voice.send_count.load(Ordering::Relaxed),
            voice.leave_count.load(Ordering::Relaxed),
            voice.sent_frames.lock().unwrap().len(),
        ))?;
        assert_eq!(voice.join_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.send_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.leave_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.active_count(), 0);
        assert_eq!(
            *voice.sent_frames.lock().unwrap(),
            expected_samples
                .chunks_exact(1_920)
                .map(|frame| frame.to_vec())
                .collect::<Vec<_>>()
        );
        drop(consumer_plugin);
        drop(voice_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_voice_dictionaries_are_channel_scoped_and_user_entries_override_them()
    -> Result<()> {
        use tokio::net::TcpListener;
        use twilight_model::application::interaction::{
            InteractionData,
            application_command::{CommandDataOption, CommandOptionValue},
        };

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let voice = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-voice-channel", "nelfie_voice_channel")?,
                include_bytes!("../../plugins/voice-channel/manifest.yaml"),
            ),
        )?;
        registry.installed.get_mut(&voice).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.storage.kv.get",
            "core.storage.kv.set",
            "core.storage.kv.compare-exchange",
            "core.storage.kv.delete",
            "core.discord.current-user.get",
            "core.discord.event.subscribe",
            "core.discord.interaction.defer",
            "core.discord.interaction.original.edit",
            "core.discord.interaction.update",
            "core.discord.message.get",
            "core.discord.message.send",
            "core.discord.voice.state.get",
            "core.discord.voice.state.list",
            "core.discord.voice.join",
            "core.discord.voice.audio.send-f32",
            "core.discord.voice.leave",
        ] {
            registry.approve(admin, &voice, scope, None)?;
        }
        registry.set_config(
            admin,
            &voice,
            &serde_json::json!({"base_url": origin, "speaker": 3}),
        )?;
        registry.approve_http(Administrator::Bot, &voice, &[&origin])?;

        let backend = ProbeDiscord::new(
            probe_send_permissions(),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        registry.discord = Some(backend.clone());
        let voice_context = registry.start(admin, &voice)?;
        let registry = Arc::new(Mutex::new(registry));
        let voice_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), voice_context)
                .await
                .context("launch Voice Channel component")?;
        sync_test_commands(&registry, 7).await?;
        let command_id = backend.guild_commands.lock().unwrap()[&7]["voice-channel"];

        let make_interaction = |id, user, channel, subcommand: &str, arguments| {
            let mut interaction = probe_application_command_interaction(id, 7, command_id);
            interaction.channel.as_mut().unwrap().id = Id::new(channel);
            interaction.user.as_mut().unwrap().id = Id::new(user);
            let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut()
            else {
                unreachable!();
            };
            command.name = "voice-channel".to_owned();
            command.options = vec![CommandDataOption {
                name: subcommand.to_owned(),
                value: CommandOptionValue::SubCommand(arguments),
            }];
            interaction
        };
        let text_argument = |name: &str, value: &str| CommandDataOption {
            name: name.to_owned(),
            value: CommandOptionValue::String(value.to_owned()),
        };
        for (id, channel, user, subcommand, arguments) in [
            (
                9801,
                10,
                100,
                "dict",
                vec![
                    text_argument("source", "term"),
                    text_argument("target", "channel10"),
                ],
            ),
            (
                9802,
                11,
                100,
                "dict",
                vec![
                    text_argument("source", "term"),
                    text_argument("target", "channel11"),
                ],
            ),
            (
                9803,
                10,
                100,
                "dict-user",
                vec![
                    text_argument("source", "term"),
                    text_argument("target", "personal"),
                ],
            ),
        ] {
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                make_interaction(id, user, channel, subcommand, arguments),
                tokio::time::Instant::now(),
            )
            .await
            .with_context(|| {
                format!("dispatch /voice-channel {subcommand} in Channel {channel}")
            })?;
        }

        let server = tokio::spawn(async move {
            for expected_text in ["personal", "channel11"] {
                let (mut query_stream, _) = listener.accept().await?;
                let (request_line, _, body) = read_voicevox_request(&mut query_stream).await?;
                anyhow::ensure!(request_line.starts_with("POST /audio_query?"));
                anyhow::ensure!(body.is_empty());
                let target = request_line
                    .split_whitespace()
                    .nth(1)
                    .context("missing audio_query target")?;
                let url = Url::parse(&format!("{origin}{target}"))?;
                let text = url
                    .query_pairs()
                    .find(|(key, _)| key == "text")
                    .map(|(_, value)| value.into_owned())
                    .context("missing synthesized text")?;
                anyhow::ensure!(
                    text == expected_text,
                    "unexpected dictionary result: {text}"
                );
                respond_voicevox(
                    &mut query_stream,
                    "application/json",
                    br#"{"accent_phrases":[],"speedScale":1.0,"pitchScale":0.0,"intonationScale":1.0,"volumeScale":1.0,"outputSamplingRate":24000,"outputStereo":false}"#,
                )
                .await?;
                drop(query_stream);

                let (mut synthesis_stream, _) = listener.accept().await?;
                let (request_line, content_type, _) =
                    read_voicevox_request(&mut synthesis_stream).await?;
                anyhow::ensure!(request_line.starts_with("POST /synthesis?speaker=3 HTTP/1.1"));
                anyhow::ensure!(content_type == "application/json");
                let wav = probe_wav_48khz_stereo(&[1, 2, 3, 4]);
                respond_voicevox(&mut synthesis_stream, "audio/wav", &wav).await?;
            }
            Ok::<_, anyhow::Error>(())
        });

        for (id, channel, user) in [(9804, 10, 100), (9805, 11, 101)] {
            super::super::execution::dispatch_gateway_interaction(
                Arc::clone(&registry),
                make_interaction(
                    id,
                    user,
                    channel,
                    "download",
                    vec![text_argument("text", "term")],
                ),
                tokio::time::Instant::now(),
            )
            .await
            .with_context(|| format!("dispatch /voice-channel download in Channel {channel}"))?;
        }
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .context("waiting for dictionary synthesis requests")???;

        drop(voice_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_voice_announces_participants_and_leaves_after_the_channel_empties()
    -> Result<()> {
        use tokio::net::TcpListener;
        use twilight_model::application::interaction::{
            InteractionData,
            application_command::{CommandDataOption, CommandOptionValue},
        };
        use twilight_model::voice::VoiceState as GatewayVoiceState;

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let attach_manifest = |mut component: Vec<u8>, manifest: &[u8]| {
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(manifest),
            }
            .append_to_component(&mut component);
            component
        };
        let voice_id = registry.register(
            admin,
            7,
            attach_manifest(
                build_workspace_component("nelfie-voice-channel", "nelfie_voice_channel")?,
                include_bytes!("../../plugins/voice-channel/manifest.yaml"),
            ),
        )?;
        registry.installed.get_mut(&voice_id).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.storage.kv.get",
            "core.storage.kv.set",
            "core.storage.kv.compare-exchange",
            "core.storage.kv.delete",
            "core.discord.current-user.get",
            "core.discord.event.subscribe",
            "core.discord.interaction.defer",
            "core.discord.interaction.original.edit",
            "core.discord.interaction.update",
            "core.discord.message.get",
            "core.discord.message.send",
            "core.discord.voice.state.get",
            "core.discord.voice.state.list",
            "core.discord.voice.join",
            "core.discord.voice.audio.send-f32",
            "core.discord.voice.leave",
        ] {
            registry.approve(admin, &voice_id, scope, None)?;
        }
        registry.set_config(
            admin,
            &voice_id,
            &serde_json::json!({"base_url": origin, "speaker": 3}),
        )?;
        registry.approve_http(Administrator::Bot, &voice_id, &[&origin])?;
        let mut permissions = probe_send_permissions();
        permissions.plugin |= Permissions::CONNECT | Permissions::SPEAK;
        permissions.bot |= Permissions::CONNECT | Permissions::SPEAK;
        let backend = ProbeDiscord::new(permissions, true, false, Arc::new(Mutex::new(Vec::new())));
        backend.voice_channel.store(true, Ordering::Relaxed);
        backend.voice_channel_id.store(30, Ordering::Relaxed);
        let voice = ProbeVoiceBackend::new(false);
        voice.set_state_channel(30);
        *backend.voice.lock().unwrap() = Some(voice.clone());
        registry.discord = Some(backend.clone());
        let voice_context = registry.start(admin, &voice_id)?;
        let registry = Arc::new(Mutex::new(registry));
        let voice_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), voice_context)
                .await
                .context("launch Voice Channel component")?;
        sync_test_commands(&registry, 7).await?;
        let command_id = backend.guild_commands.lock().unwrap()[&7]["voice-channel"];
        let make_interaction = |id, subcommand: &str, arguments| {
            let mut interaction = probe_application_command_interaction(id, 7, command_id);
            let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut()
            else {
                unreachable!();
            };
            command.name = "voice-channel".to_owned();
            command.options = vec![CommandDataOption {
                name: subcommand.to_owned(),
                value: CommandOptionValue::SubCommand(arguments),
            }];
            interaction
        };

        let config = make_interaction(
            9810,
            "config",
            vec![CommandDataOption {
                name: "system_read".to_owned(),
                value: CommandOptionValue::Boolean(true),
            }],
        );
        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            config,
            tokio::time::Instant::now(),
        )
        .await?;

        let server = tokio::spawn(async move {
            for expected_text in [
                "ボイスチャンネルに接続しました。自動読み上げは有効です。",
                "ユーザー101 がボイスチャンネルに参加しました。",
            ] {
                let (mut query_stream, _) = listener.accept().await?;
                let (request_line, _, body) = read_voicevox_request(&mut query_stream)
                    .await
                    .context(format!("reading audio_query headers for {expected_text}"))?;
                anyhow::ensure!(request_line.starts_with("POST /audio_query?"));
                anyhow::ensure!(body.is_empty());
                let target = request_line
                    .split_whitespace()
                    .nth(1)
                    .context("missing audio_query target")?;
                let url = Url::parse(&format!("{origin}{target}"))?;
                let text = url
                    .query_pairs()
                    .find(|(key, _)| key == "text")
                    .map(|(_, value)| value.into_owned())
                    .context("missing synthesized text")?;
                anyhow::ensure!(text == expected_text, "unexpected announcement: {text}");
                respond_voicevox(
                    &mut query_stream,
                    "application/json",
                    br#"{"accent_phrases":[],"speedScale":1.0,"pitchScale":0.0,"intonationScale":1.0,"volumeScale":1.0,"outputSamplingRate":24000,"outputStereo":false}"#,
                )
                .await?;
                drop(query_stream);
                let (mut synthesis_stream, _) = listener.accept().await?;
                let (request_line, content_type, _) = read_voicevox_request(&mut synthesis_stream)
                    .await
                    .context(format!("reading synthesis headers for {expected_text}"))?;
                anyhow::ensure!(request_line.starts_with("POST /synthesis?speaker=3 HTTP/1.1"));
                anyhow::ensure!(content_type == "application/json");
                let wav = probe_wav_48khz_stereo(&vec![1; 3_840]);
                respond_voicevox(&mut synthesis_stream, "audio/wav", &wav).await?;
            }
            Ok::<_, anyhow::Error>(())
        });

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(9811, "join", Vec::new()),
            tokio::time::Instant::now(),
        )
        .await?;
        for (user, channel) in [(101, Some(30)), (101, None)] {
            if channel.is_none() {
                voice.set_voice_states(Vec::new());
            }
            let event =
                GatewayEvent::VoiceStateUpdate(Box::new(VoiceStateUpdate(GatewayVoiceState {
                    channel_id: channel.map(Id::new),
                    deaf: false,
                    guild_id: Some(Id::new(7)),
                    member: None,
                    mute: false,
                    self_deaf: false,
                    self_mute: false,
                    self_stream: false,
                    self_video: false,
                    session_id: "voice-participant-probe".to_owned(),
                    suppress: false,
                    user_id: Id::new(user),
                    request_to_speak_timestamp: None,
                })));
            assert!(
                backend
                    .events
                    .send(Arc::new(GatewayEventEnvelope {
                        event: Arc::new(event),
                        received_at: tokio::time::Instant::now(),
                    }))
                    .is_ok()
            );
        }
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .context("waiting for voice participant announcements")???;
        let auto_leave = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                if voice.leave_count.load(Ordering::Relaxed) == 1
                    && backend.sent_messages.lock().unwrap().iter().any(|(_, _, text)| {
                        text == "ボイスチャンネルに誰もいなくなったため、自動でVCから切断しました。"
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await;
        anyhow::ensure!(
            auto_leave.is_ok(),
            "auto-leave timed out: leave={}, active={}, voice_calls={:?}, messages={:?}",
            voice.leave_count.load(Ordering::Relaxed),
            voice.active_count(),
            *backend.calls.lock().unwrap(),
            *backend.sent_messages.lock().unwrap(),
        );

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            make_interaction(9812, "status", Vec::new()),
            tokio::time::Instant::now(),
        )
        .await?;
        assert!(
            backend
                .interaction_details
                .lock()
                .unwrap()
                .iter()
                .any(|(id, action, text, _)| {
                    *id == 9812
                        && *action == "original-edit"
                        && text.as_deref().is_some_and(|text| {
                            text.contains("未接続") && text.contains("auto_read: false")
                        })
                })
        );
        assert_eq!(voice.join_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.leave_count.load(Ordering::Relaxed), 1);
        assert_eq!(voice.active_count(), 0);
        assert!(voice.sent_frames.lock().unwrap().len() >= 4);
        drop(voice_plugin);
        Ok(())
    }

    #[tokio::test]
    async fn builtin_voice_keeps_processing_bounded_events_while_synthesis_body_is_open()
    -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use twilight_model::application::interaction::{
            InteractionData,
            application_command::{CommandDataOption, CommandOptionValue},
        };
        use twilight_model::channel::message::component::ComponentType;
        use twilight_model::voice::VoiceState as GatewayVoiceState;

        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let mut package =
            build_workspace_component("nelfie-voice-channel", "nelfie_voice_channel")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(include_bytes!("../../plugins/voice-channel/manifest.yaml")),
        }
        .append_to_component(&mut package);
        let voice_id = registry.register(admin, 7, package)?;
        registry.installed.get_mut(&voice_id).unwrap().role_id = Some(PROBE_ROLE_ID);
        for scope in [
            "core.storage.kv.get",
            "core.storage.kv.set",
            "core.storage.kv.compare-exchange",
            "core.storage.kv.delete",
            "core.discord.current-user.get",
            "core.discord.event.subscribe",
            "core.discord.interaction.defer",
            "core.discord.interaction.update",
            "core.discord.interaction.original.edit",
            "core.discord.message.get",
            "core.discord.message.send",
            "core.discord.voice.state.get",
            "core.discord.voice.state.list",
            "core.discord.voice.join",
            "core.discord.voice.audio.send-f32",
            "core.discord.voice.leave",
        ] {
            registry.approve(admin, &voice_id, scope, None)?;
        }
        registry.set_config(
            admin,
            &voice_id,
            &serde_json::json!({"base_url": origin, "speaker": 3}),
        )?;
        let event_guest = test_support::build_component(Some("discord_read_probe"))?;
        let event_manifest = "manifest_version: 1\nplugin: {id: discord-event-probe-voice-latency, version: '1.0.0', name: Discord Event Probe}\nuse:\n  - core.plugin.config.get\n  - core.discord.event.subscribe\n  - core.discord.guild.get\n";
        let mut event_package = event_guest;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(event_manifest.as_bytes()),
        }
        .append_to_component(&mut event_package);
        let event_probe_id = registry.register(admin, 7, event_package)?;
        registry.set_config(
            admin,
            &event_probe_id,
            &serde_json::json!({"case":"event-deliver"}),
        )?;
        registry.approve(admin, &event_probe_id, "core.discord.event.subscribe", None)?;
        registry.approve(admin, &event_probe_id, "core.discord.guild.get", None)?;
        registry.installed.get_mut(&event_probe_id).unwrap().role_id = Some(PROBE_ROLE_ID);
        registry.approve_http(Administrator::Bot, &voice_id, &[&origin])?;
        let mut permissions = probe_send_permissions();
        permissions.plugin |= Permissions::CONNECT | Permissions::SPEAK;
        permissions.bot |= Permissions::CONNECT | Permissions::SPEAK;
        let backend = ProbeDiscord::new(permissions, true, false, Arc::new(Mutex::new(Vec::new())));
        backend.voice_channel.store(true, Ordering::Relaxed);
        backend.voice_channel_id.store(30, Ordering::Relaxed);
        backend.message_bodies.lock().unwrap().extend([
            (24, "first message".to_owned()),
            (25, "second message".to_owned()),
        ]);
        let voice = ProbeVoiceBackend::new(false);
        voice.set_state_channel(30);
        *backend.voice.lock().unwrap() = Some(voice.clone());
        registry.discord = Some(backend.clone());
        let context = registry.start(admin, &voice_id)?;
        let event_probe_context = registry.start(admin, &event_probe_id)?;
        let registry = Arc::new(Mutex::new(registry));
        let voice_plugin = super::super::RunningPlugin::launch(Arc::clone(&registry), context)
            .await
            .context("launch Voice Channel component")?;
        let _event_probe_plugin =
            super::super::RunningPlugin::launch(Arc::clone(&registry), event_probe_context)
                .await
                .context("launch independent Discord Event subscriber")?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while backend.events.receiver_count() != 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("both Plugins did not subscribe to Gateway Events")?;
        sync_test_commands(&registry, 7).await?;
        let command_id = backend.guild_commands.lock().unwrap()[&7]["voice-channel"];
        let interaction = |id, name: &str, arguments: Vec<CommandDataOption>| {
            let mut interaction = probe_application_command_interaction(id, 7, command_id);
            let Some(InteractionData::ApplicationCommand(command)) = interaction.data.as_mut()
            else {
                unreachable!();
            };
            command.name = "voice-channel".to_owned();
            command.options = vec![CommandDataOption {
                name: name.to_owned(),
                value: CommandOptionValue::SubCommand(arguments),
            }];
            interaction
        };

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            interaction(
                9829,
                "config",
                vec![CommandDataOption {
                    name: "parallel_count".to_owned(),
                    value: CommandOptionValue::Integer(2),
                }],
            ),
            tokio::time::Instant::now(),
        )
        .await?;

        super::super::execution::dispatch_gateway_interaction(
            Arc::clone(&registry),
            interaction(9830, "join", Vec::new()),
            tokio::time::Instant::now(),
        )
        .await?;

        let message_event = |id: u64| -> Result<Arc<GatewayEventEnvelope>> {
            let message = serde_json::from_value::<MessageCreate>(serde_json::json!({
                "id": id.to_string(),
                "channel_id": "10",
                "guild_id": "7",
                "author": {"id": "101", "username": "author", "discriminator": "0", "bot": false},
                "content": format!("message-{id}"),
                "timestamp": "2026-12-06T00:00:00+00:00",
                "type": 0,
                "tts": false,
                "pinned": false,
                "mention_everyone": false,
                "attachments": [],
                "embeds": [],
                "mention_roles": [],
                "mentions": []
            }))?;
            Ok(Arc::new(GatewayEventEnvelope {
                event: Arc::new(GatewayEvent::MessageCreate(Box::new(message))),
                received_at: tokio::time::Instant::now(),
            }))
        };
        let send_message = |id| {
            assert!(
                backend
                    .events
                    .send(message_event(id).expect("valid message fixture"))
                    .is_ok(),
                "Voice Plugin remains subscribed"
            );
        };
        send_message(24);
        let (mut query_one, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .context("first MessageCreate did not start synthesis")??;
        assert_eq!(
            read_voicevox_query(&mut query_one, &origin)
                .await
                .context("read first message audio_query")?,
            "first message"
        );
        respond_voicevox(
            &mut query_one,
            "application/json",
            br#"{"accent_phrases":[],"speedScale":1.0,"pitchScale":0.0,"intonationScale":1.0,"volumeScale":1.0,"outputSamplingRate":24000,"outputStereo":false}"#,
        )
        .await?;
        drop(query_one);

        let (mut stalled_synthesis, _) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .context("first synthesis request was not sent")??;
        let (request_line, content_type, _) = read_voicevox_request(&mut stalled_synthesis)
            .await
            .context("read first message synthesis request")?;
        anyhow::ensure!(request_line.starts_with("POST /synthesis?speaker=3 HTTP/1.1"));
        anyhow::ensure!(content_type == "application/json");
        let wav = probe_wav_48khz_stereo(&vec![16; 7_680]);
        let first_chunk = &wav[..44 + 3_840];
        stalled_synthesis
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nTransfer-Encoding: chunked\r\n\r\n{:X}\r\n",
                    first_chunk.len()
                )
                .as_bytes(),
            )
            .await?;
        stalled_synthesis.write_all(first_chunk).await?;
        stalled_synthesis.write_all(b"\r\n").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if !voice.sent_frames.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("PCM playback did not start before the HTTP Body completed")?;
        assert_eq!(voice.sent_frames.lock().unwrap()[0][0], 16.0 / 32_768.0);

        let voice_state =
            GatewayEvent::VoiceStateUpdate(Box::new(VoiceStateUpdate(GatewayVoiceState {
                channel_id: Some(Id::new(30)),
                deaf: false,
                guild_id: Some(Id::new(7)),
                member: None,
                mute: false,
                self_deaf: false,
                self_mute: false,
                self_stream: false,
                self_video: false,
                session_id: "voice-event-probe".to_owned(),
                suppress: false,
                user_id: Id::new(101),
                request_to_speak_timestamp: None,
            })));
        anyhow::ensure!(
            backend
                .events
                .send(Arc::new(GatewayEventEnvelope {
                    event: Arc::new(voice_state),
                    received_at: tokio::time::Instant::now(),
                }))
                .is_ok()
        );
        anyhow::ensure!(
            backend
                .events
                .send(Arc::new(GatewayEventEnvelope {
                    event: Arc::new(GatewayEvent::MessageDelete(MessageDelete {
                        channel_id: Id::new(10),
                        guild_id: Some(Id::new(7)),
                        id: Id::new(42),
                    })),
                    received_at: tokio::time::Instant::now(),
                }))
                .is_ok()
        );
        for channel_id in [Some(10), Some(11)] {
            let event =
                GatewayEvent::VoiceStateUpdate(Box::new(VoiceStateUpdate(GatewayVoiceState {
                    channel_id: channel_id.map(Id::new),
                    deaf: false,
                    guild_id: Some(Id::new(7)),
                    member: None,
                    mute: channel_id == Some(10),
                    self_deaf: false,
                    self_mute: false,
                    self_stream: false,
                    self_video: false,
                    session_id: "independent-event-probe".to_owned(),
                    suppress: false,
                    user_id: Id::new(100),
                    request_to_speak_timestamp: None,
                })));
            anyhow::ensure!(
                backend
                    .events
                    .send(Arc::new(GatewayEventEnvelope {
                        event: Arc::new(event),
                        received_at: tokio::time::Instant::now(),
                    }))
                    .is_ok()
            );
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while backend.events.receiver_count() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("the second Plugin's Event workflow was blocked by the open synthesis Body")?;
        send_message(25);
        let (mut query_two, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .context("second MessageCreate was blocked by the open synthesis Body")??;
        assert_eq!(
            read_voicevox_query(&mut query_two, &origin)
                .await
                .context("read second MessageCreate audio_query")?,
            "second message"
        );
        respond_voicevox(
            &mut query_two,
            "application/json",
            br#"{"accent_phrases":[],"speedScale":1.0,"pitchScale":0.0,"intonationScale":1.0,"volumeScale":1.0,"outputSamplingRate":24000,"outputStereo":false}"#,
        )
        .await?;
        drop(query_two);
        let (mut second_synthesis, _) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .context("second synthesis request was not sent")??;
        read_voicevox_request(&mut second_synthesis)
            .await
            .context("read second synthesis request")?;
        respond_voicevox(
            &mut second_synthesis,
            "audio/wav",
            &probe_wav_48khz_stereo(&vec![32; 1_920]),
        )
        .await?;
        drop(second_synthesis);

        let remaining = &wav[first_chunk.len()..];
        stalled_synthesis
            .write_all(format!("{:X}\r\n", remaining.len()).as_bytes())
            .await?;
        stalled_synthesis.write_all(remaining).await?;
        stalled_synthesis.write_all(b"\r\n").await?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if voice
                    .sent_frames
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|frame| (frame[0] - 48.0 / 32_768.0).abs() < 0.000001)
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("parallel_count=2 did not mix the reserved PCM frames")?;

        let mut button = probe_gateway_interaction(9832, false);
        if let Some(InteractionData::MessageComponent(data)) = button.data.as_mut() {
            data.custom_id = "voice-dict:u:100:1".to_owned();
            data.component_type = ComponentType::Button;
        }
        anyhow::ensure!(
            backend
                .events
                .send(Arc::new(GatewayEventEnvelope {
                    event: Arc::new(GatewayEvent::InteractionCreate(Box::new(
                        InteractionCreate(button),
                    ))),
                    received_at: tokio::time::Instant::now(),
                }))
                .is_ok()
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if backend
                    .interaction_details
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(id, action, _, _)| *id == 9832 && *action == "update")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("ButtonInvoked was blocked by the speech worker")?;

        drop(voice_plugin);
        let mut byte = [0u8; 1];
        let closed =
            tokio::time::timeout(Duration::from_secs(3), stalled_synthesis.read(&mut byte))
                .await
                .is_ok_and(|result| result.is_ok_and(|length| length == 0));
        anyhow::ensure!(
            closed,
            "stopping the Plugin did not cancel its HTTP Body stream"
        );
        Ok(())
    }

    #[tokio::test]
    async fn discord_read_and_delete_apis_enforce_scope_role_permissions_and_optional_body_in_a_component()
    -> Result<()> {
        let engine = crate::runtime::engine()?;
        let guest = test_support::build_component(Some("discord_read_probe"))?;
        let mut full = probe_permissions(true, true);
        full.plugin |= Permissions::CREATE_PUBLIC_THREADS;
        full.plugin |= Permissions::CREATE_PRIVATE_THREADS;
        full.plugin |= Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS;
        full.bot |= Permissions::CREATE_PUBLIC_THREADS
            | Permissions::CREATE_PRIVATE_THREADS
            | Permissions::KICK_MEMBERS
            | Permissions::BAN_MEMBERS;

        let full_calls = launch_discord_probe(&engine, &guest, "full", true, full, true).await?;
        assert!(full_calls.contains(&"guild"));
        assert!(full_calls.contains(&"guild_channels"));
        assert!(full_calls.contains(&"channel_access"));
        assert!(full_calls.contains(&"message"));
        assert!(full_calls.contains(&"read_attachment"));
        assert!(full_calls.contains(&"add_reaction"));
        assert!(full_calls.contains(&"remove_own_reaction"));
        assert!(full_calls.contains(&"create_thread"));
        assert!(full_calls.contains(&"user_profile"));
        assert!(full_calls.contains(&"profile_image"));
        assert!(full_calls.contains(&"member_profile_image"));
        assert!(full_calls.contains(&"guild_member"));
        assert!(full_calls.contains(&"kick_member"));
        assert!(full_calls.contains(&"create_ban"));
        assert!(full_calls.contains(&"delete_ban"));
        assert_eq!(
            full_calls
                .iter()
                .filter(|call| **call == "delete_message")
                .count(),
            1
        );
        assert_eq!(
            full_calls
                .iter()
                .filter(|call| **call == "messages")
                .count(),
            2
        );

        let hidden_body_calls =
            launch_discord_probe(&engine, &guest, "body-hidden", true, full, false).await?;
        assert!(hidden_body_calls.contains(&"message"));
        assert!(hidden_body_calls.contains(&"messages"));
        assert!(hidden_body_calls.contains(&"read_attachment"));

        let scope_denied_calls =
            launch_discord_probe(&engine, &guest, "scope-denied", false, full, true).await?;
        assert_eq!(scope_denied_calls, vec!["guild"]);

        let reaction_thread_denied_calls = launch_discord_probe(
            &engine,
            &guest,
            "reaction-thread-denied",
            true,
            probe_permissions(true, true),
            true,
        )
        .await?;
        assert!(reaction_thread_denied_calls.contains(&"has_external_emoji"));
        assert!(!reaction_thread_denied_calls.contains(&"add_reaction"));
        assert!(!reaction_thread_denied_calls.contains(&"create_thread"));

        let mut plugin_moderation_denied = full;
        plugin_moderation_denied
            .plugin
            .remove(Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS);
        let plugin_moderation_calls = launch_discord_probe(
            &engine,
            &guest,
            "moderation-denied",
            true,
            plugin_moderation_denied,
            true,
        )
        .await?;
        assert!(plugin_moderation_calls.contains(&"moderation_context"));
        assert!(!plugin_moderation_calls.contains(&"guild_member"));
        assert!(!plugin_moderation_calls.contains(&"kick_member"));
        assert!(!plugin_moderation_calls.contains(&"create_ban"));
        assert!(!plugin_moderation_calls.contains(&"delete_ban"));

        let mut bot_moderation_denied = full;
        bot_moderation_denied
            .bot
            .remove(Permissions::KICK_MEMBERS | Permissions::BAN_MEMBERS);
        let bot_moderation_calls = launch_discord_probe(
            &engine,
            &guest,
            "moderation-denied",
            true,
            bot_moderation_denied,
            true,
        )
        .await?;
        assert!(!bot_moderation_calls.contains(&"guild_member"));
        assert!(!bot_moderation_calls.contains(&"kick_member"));
        assert!(!bot_moderation_calls.contains(&"create_ban"));
        assert!(!bot_moderation_calls.contains(&"delete_ban"));

        let plugin_denied_calls = launch_discord_probe(
            &engine,
            &guest,
            "plugin-history-denied",
            true,
            probe_permissions(false, true),
            true,
        )
        .await?;
        assert!(!plugin_denied_calls.contains(&"message"));
        assert!(!plugin_denied_calls.contains(&"messages"));
        assert!(!plugin_denied_calls.contains(&"delete_message"));
        assert!(!plugin_denied_calls.contains(&"read_attachment"));

        let bot_denied_calls = launch_discord_probe(
            &engine,
            &guest,
            "bot-history-denied",
            true,
            probe_permissions(true, false),
            true,
        )
        .await?;
        assert!(!bot_denied_calls.contains(&"message"));
        assert!(!bot_denied_calls.contains(&"messages"));
        assert!(!bot_denied_calls.contains(&"delete_message"));
        assert!(!bot_denied_calls.contains(&"read_attachment"));

        let managed_delete_calls = launch_discord_probe(
            &engine,
            &guest,
            "manage-messages",
            true,
            permissions_with_manage_messages(),
            true,
        )
        .await?;
        assert!(managed_delete_calls.contains(&"delete_message"));

        let write_permissions = probe_send_permissions();
        let write_calls =
            launch_discord_probe(&engine, &guest, "write-full", true, write_permissions, true)
                .await?;
        assert!(write_calls.contains(&"has_external_stickers"));
        assert_eq!(
            write_calls
                .iter()
                .filter(|call| **call == "send_message")
                .count(),
            1
        );
        assert_eq!(
            write_calls
                .iter()
                .filter(|call| **call == "edit_message")
                .count(),
            2
        );
        assert!(write_calls.contains(&"edit_message_preserved_attachments"));

        let mut plugin_send_denied = write_permissions;
        plugin_send_denied.plugin.remove(Permissions::SEND_MESSAGES);
        let plugin_send_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-plugin-denied",
            true,
            plugin_send_denied,
            true,
        )
        .await?;
        assert!(!plugin_send_calls.contains(&"send_message"));

        let mut bot_send_denied = write_permissions;
        bot_send_denied.bot.remove(Permissions::SEND_MESSAGES);
        let bot_send_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-bot-denied",
            true,
            bot_send_denied,
            true,
        )
        .await?;
        assert!(!bot_send_calls.contains(&"send_message"));

        let sticker_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-sticker-denied",
            true,
            write_permissions,
            true,
        )
        .await?;
        assert!(sticker_calls.contains(&"has_external_stickers"));
        assert!(!sticker_calls.contains(&"send_message"));

        let mut attachment_denied = write_permissions;
        attachment_denied.plugin.remove(Permissions::ATTACH_FILES);
        let attachment_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-attachment-denied",
            true,
            attachment_denied,
            true,
        )
        .await?;
        assert!(!attachment_calls.contains(&"send_message"));

        for (case, missing) in [
            ("write-embed-denied", Permissions::EMBED_LINKS),
            ("write-tts-denied", Permissions::SEND_TTS_MESSAGES),
            ("write-poll-denied", Permissions::SEND_POLLS),
            ("write-mention-denied", Permissions::MENTION_EVERYONE),
            ("write-reply-denied", Permissions::READ_MESSAGE_HISTORY),
        ] {
            let mut permissions = write_permissions;
            permissions.plugin.remove(missing);
            let calls =
                launch_discord_probe(&engine, &guest, case, true, permissions, true).await?;
            assert!(!calls.contains(&"send_message"), "{case}");
        }

        let edit_denied_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-edit-other-denied",
            true,
            write_permissions,
            true,
        )
        .await?;
        assert!(edit_denied_calls.contains(&"message"));
        assert!(!edit_denied_calls.contains(&"edit_message"));

        let edit_suppress_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-edit-other-suppress",
            true,
            permissions_with_manage_messages(),
            true,
        )
        .await?;
        assert!(edit_suppress_calls.contains(&"edit_message"));

        let mut edit_field_denied = probe_send_permissions();
        edit_field_denied.plugin.remove(
            Permissions::EMBED_LINKS | Permissions::ATTACH_FILES | Permissions::MENTION_EVERYONE,
        );
        let edit_field_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-edit-fields-denied",
            true,
            edit_field_denied,
            true,
        )
        .await?;
        assert!(!edit_field_calls.contains(&"edit_message"));

        let upstream_calls = launch_discord_probe(
            &engine,
            &guest,
            "write-upstream",
            true,
            write_permissions,
            true,
        )
        .await?;
        assert!(upstream_calls.contains(&"send_message"));
        Ok(())
    }

    struct FailedDatabase;

    #[test]
    fn package_upgrade_rekeys_compatible_state_and_drops_removed_grants() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let catalog = Catalog::new()?;
        let mut legacy_package = wasm_encoder::Component::new().finish();
        let legacy_manifest = "manifest_version: 1\nplugin: {id: bot-health, version: '0.2.0', name: Bot Health}\nprovide: [extension.command.execute]\n";
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(legacy_manifest.as_bytes()),
        }
        .append_to_component(&mut legacy_package);
        let old_id = InstanceId {
            guild: 7,
            plugin: Identity {
                id: "bot-health".to_owned(),
                version: semver::Version::new(0, 2, 0),
                sha256: sha2::Sha256::digest(&legacy_package).into(),
            },
        };
        let new_package = {
            let mut component =
                build_workspace_component("nelfie-bot-health", "nelfie_bot_health")?;
            CustomSection {
                name: Cow::Borrowed("nelfie:manifest"),
                data: Cow::Borrowed(include_bytes!("../../plugins/bot-health/manifest.yaml")),
            }
            .append_to_component(&mut component);
            component
        };
        let command = super::super::manifest::Manifest::parse(
            std::str::from_utf8(include_bytes!("../../plugins/bot-health/manifest.yaml"))?,
            &catalog,
        )?
        .command
        .unwrap();
        let db = MemoryDatabase::default();
        db.apply(&[
            Change::Put {
                key: plugin_key(&old_id),
                value: encode(&StoredPlugin {
                    guild: old_id.guild,
                    identity: old_id.plugin.clone(),
                    package: legacy_package,
                    role_id: Some(70),
                })?,
            },
            Change::Put {
                key: enabled_key(&old_id),
                value: encode(&true)?,
            },
            Change::Put {
                key: grant_key(&old_id, "core.discord.interaction.defer"),
                value: encode(&StoredGrant {
                    version: None,
                    origins: BTreeSet::new(),
                    tools: BTreeSet::new(),
                })?,
            },
            Change::Put {
                key: grant_key(&old_id, "extension.command.execute"),
                value: encode(&StoredGrant {
                    version: None,
                    origins: BTreeSet::new(),
                    tools: BTreeSet::new(),
                })?,
            },
            Change::Put {
                key: [config_prefix(&old_id), b"settings".to_vec()].concat(),
                value: b"preserved config".to_vec(),
            },
            Change::Put {
                key: [kv_prefix(&old_id), b"state".to_vec()].concat(),
                value: b"preserved state".to_vec(),
            },
            Change::Put {
                key: command_key(7, "bot-health"),
                value: encode(&StoredCommand {
                    guild: 7,
                    root: "bot-health".to_owned(),
                    id: 7001,
                    definition: command,
                })?,
            },
        ])?;

        let new_id =
            Registry::upgrade_package_in_database(&db, 7, &new_package, &engine, &catalog)?;
        assert_ne!(new_id, old_id);
        assert!(db.get(&plugin_key(&old_id))?.is_none());
        assert!(db.get(&enabled_key(&old_id))?.is_none());
        assert!(
            db.get(&grant_key(&old_id, "extension.command.execute"))?
                .is_none()
        );
        assert!(
            db.get(&grant_key(&new_id, "extension.command.execute"))?
                .is_none()
        );
        assert_eq!(
            db.get(&[config_prefix(&new_id), b"settings".to_vec()].concat())?,
            Some(b"preserved config".to_vec())
        );
        assert_eq!(
            db.get(&[kv_prefix(&new_id), b"state".to_vec()].concat())?,
            Some(b"preserved state".to_vec())
        );

        let mut old_provider_package = wasm_encoder::Component::new().finish();
        let old_provider_manifest = "manifest_version: 1\nplugin: {id: upgrade-provider, version: '0.1.0', name: Provider}\nprovide: [extension.command.execute]\n";
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(old_provider_manifest.as_bytes()),
        }
        .append_to_component(&mut old_provider_package);
        let old_provider_id = InstanceId {
            guild: 7,
            plugin: Identity {
                id: "upgrade-provider".to_owned(),
                version: semver::Version::new(0, 1, 0),
                sha256: sha2::Sha256::digest(&old_provider_package).into(),
            },
        };
        db.apply(&[
            Change::Put {
                key: plugin_key(&old_provider_id),
                value: encode(&StoredPlugin {
                    guild: 7,
                    identity: old_provider_id.plugin.clone(),
                    package: old_provider_package,
                    role_id: Some(71),
                })?,
            },
            Change::Put {
                key: binding_key(7, &Binding::LmProvider)?,
                value: encode(&old_provider_id)?,
            },
        ])?;
        let provider_manifest = include_str!("../../plugins/openai-provider/manifest.yaml")
            .replace("id: openai-provider", "id: upgrade-provider");
        let mut provider_package =
            build_workspace_component("nelfie-openai-provider", "nelfie_openai_provider")?;
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(provider_manifest.as_bytes()),
        }
        .append_to_component(&mut provider_package);
        let new_provider_id =
            Registry::upgrade_package_in_database(&db, 7, &provider_package, &engine, &catalog)?;
        assert_ne!(new_provider_id, old_provider_id);

        let registry = Registry::with_database(db, engine, catalog)?;
        assert!(registry.enabled_instances().contains(&new_id));
        assert_eq!(registry.installed[&new_id].role_id, Some(70));
        assert!(
            registry.installed[&new_id]
                .grants
                .contains_key("core.discord.interaction.defer")
        );
        assert_eq!(
            registry.selected_binding(7, Binding::LmProvider),
            Some(new_provider_id.clone())
        );
        assert_eq!(registry.installed[&new_provider_id].role_id, Some(71));
        assert_eq!(
            registry.managed_commands(7),
            vec![(7001, "bot-health".to_owned())]
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_migrates_legacy_command_router_and_preserves_command_ids() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let catalog = Catalog::new()?;
        let legacy_manifest = "manifest_version: 1\nplugin: {id: command-router, version: '0.1.0', name: Command Router}\nprovide: [extension.command.router.dispatch]\n";
        let mut legacy_package = wasm_encoder::Component::new().finish();
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(legacy_manifest.as_bytes()),
        }
        .append_to_component(&mut legacy_package);
        let legacy_id = InstanceId {
            guild: 7,
            plugin: Identity {
                id: "command-router".to_owned(),
                version: semver::Version::new(0, 1, 0),
                sha256: sha2::Sha256::digest(&legacy_package).into(),
            },
        };
        let keep_package = component("keep-state");
        let keep_id = Package::load(&engine, &catalog, &keep_package)?
            .identity()
            .clone();
        let keep_id = InstanceId {
            guild: 7,
            plugin: keep_id,
        };
        let command = super::super::manifest::Manifest::parse(
            "manifest_version: 1\nplugin: {id: chat, version: '1.0.0', name: Chat}\ncommand:\n  description: Chat\n  subcommands:\n    - path: [ask]\n      description: Ask\n",
            &catalog,
        )?
        .command
        .unwrap();
        let router_binding = Binding::Custom("command-router".to_owned());
        let database_dir = tempfile::tempdir()?;
        let database_path = database_dir.path().join("registry");
        let db = FilesystemDatabase::open(&database_path)?;
        db.apply(&[
            Change::Put {
                key: plugin_key(&legacy_id),
                value: encode(&StoredPlugin {
                    guild: legacy_id.guild,
                    identity: legacy_id.plugin.clone(),
                    package: legacy_package,
                    role_id: Some(70),
                })?,
            },
            Change::Put {
                key: enabled_key(&legacy_id),
                value: encode(&true)?,
            },
            Change::Put {
                key: grant_key(&legacy_id, "extension.command.router.dispatch"),
                value: encode(&StoredGrant {
                    version: None,
                    origins: BTreeSet::new(),
                    tools: BTreeSet::new(),
                })?,
            },
            Change::Put {
                key: [config_prefix(&legacy_id), b"settings".to_vec()].concat(),
                value: b"legacy config".to_vec(),
            },
            Change::Put {
                key: [kv_prefix(&legacy_id), b"state".to_vec()].concat(),
                value: b"legacy state".to_vec(),
            },
            Change::Put {
                key: binding_key(7, &router_binding)?,
                value: encode(&legacy_id)?,
            },
            Change::Put {
                key: plugin_key(&keep_id),
                value: encode(&StoredPlugin {
                    guild: keep_id.guild,
                    identity: keep_id.plugin.clone(),
                    package: keep_package,
                    role_id: None,
                })?,
            },
            Change::Put {
                key: [config_prefix(&keep_id), b"settings".to_vec()].concat(),
                value: b"preserved config".to_vec(),
            },
            Change::Put {
                key: [kv_prefix(&keep_id), b"state".to_vec()].concat(),
                value: b"preserved state".to_vec(),
            },
            Change::Put {
                key: command_key(7, "chat"),
                value: encode(&StoredCommand {
                    guild: 7,
                    root: "chat".to_owned(),
                    id: 7001,
                    definition: command,
                })?,
            },
        ])?;

        let mut registry = Registry::with_database(db, engine, catalog)?;
        assert!(!registry.installed.contains_key(&legacy_id));
        assert!(registry.installed.contains_key(&keep_id));
        assert_eq!(registry.pending_role_cleanup, vec![(7, 70)]);
        assert_eq!(registry.db.get(&role_cleanup_key(7, 70))?, Some(Vec::new()));
        assert_eq!(
            registry.managed_commands(7),
            vec![(7001, "chat".to_owned())]
        );
        let backend = ProbeDiscord::new(
            probe_permissions(true, true),
            true,
            false,
            Arc::new(Mutex::new(Vec::new())),
        );
        backend
            .guild_commands
            .lock()
            .unwrap()
            .insert(7, BTreeMap::from([("chat".to_owned(), 7001)]));
        backend
            .fail_delete_plugin_role
            .store(true, Ordering::SeqCst);
        registry.discord = Some(backend.clone());
        let registry = Arc::new(Mutex::new(registry));
        let error = super::super::discord_api::sync_all_guild_commands(Arc::clone(&registry))
            .await
            .expect_err("failed Role deletion should retain its cleanup record");
        assert!(matches!(error, DiscordError::Call(CallError::Unavailable)));
        assert!(backend.deleted_plugin_roles.lock().unwrap().is_empty());
        {
            let registry = registry.lock().unwrap();
            assert_eq!(registry.pending_role_cleanup(), vec![(7, 70)]);
            assert_eq!(registry.db.get(&role_cleanup_key(7, 70))?, Some(Vec::new()));
            assert!(backend.guild_commands.lock().unwrap()[&7].is_empty());
        }
        drop(registry);

        let mut restored =
            Registry::open(&database_path, crate::runtime::engine()?, Catalog::new()?)?;
        assert_eq!(restored.pending_role_cleanup(), vec![(7, 70)]);
        backend
            .fail_delete_plugin_role
            .store(false, Ordering::SeqCst);
        restored.discord = Some(backend.clone());
        let registry = Arc::new(Mutex::new(restored));
        super::super::discord_api::sync_all_guild_commands(Arc::clone(&registry))
            .await
            .map_err(|error| anyhow::anyhow!("retry Router Role cleanup: {error:?}"))?;
        assert_eq!(*backend.deleted_plugin_roles.lock().unwrap(), vec![(7, 70)]);

        let registry = registry.lock().unwrap();
        assert!(registry.pending_role_cleanup().is_empty());
        assert!(registry.db.get(&role_cleanup_key(7, 70))?.is_none());
        assert!(registry.db.get(&legacy_role_cleanup_key(7, 70))?.is_none());
        for key in [
            plugin_key(&legacy_id),
            enabled_key(&legacy_id),
            grant_key(&legacy_id, "extension.command.router.dispatch"),
            [config_prefix(&legacy_id), b"settings".to_vec()].concat(),
            [kv_prefix(&legacy_id), b"state".to_vec()].concat(),
            binding_key(7, &router_binding)?,
        ] {
            assert!(
                registry.db.get(&key)?.is_none(),
                "legacy key remains: {key:?}"
            );
        }
        assert_eq!(
            registry
                .db
                .get(&[config_prefix(&keep_id), b"settings".to_vec()].concat())?,
            Some(b"preserved config".to_vec())
        );
        assert_eq!(
            registry
                .db
                .get(&[kv_prefix(&keep_id), b"state".to_vec()].concat())?,
            Some(b"preserved state".to_vec())
        );
        assert!(registry.db.get(&command_key(7, "chat"))?.is_none());
        Ok(())
    }

    impl Database for FailedDatabase {
        fn get(&self, _: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(None)
        }

        fn scan_prefix(&self, _: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
            Ok(Vec::new())
        }

        fn apply(&self, _: &[Change]) -> Result<()> {
            anyhow::bail!("database unavailable")
        }
    }

    fn component(id: &str) -> Vec<u8> {
        let yaml =
            format!("manifest_version: 1\nplugin: {{id: {id}, version: '1.0.0', name: Test}}\n");
        let mut bytes = wasm_encoder::Component::new().finish();
        CustomSection {
            name: Cow::Borrowed("nelfie:manifest"),
            data: Cow::Borrowed(yaml.as_bytes()),
        }
        .append_to_component(&mut bytes);
        bytes
    }

    #[tokio::test]
    async fn discord_registration_persists_role_and_reuses_it_on_same_identity_update() -> Result<()>
    {
        let directory = tempdir()?;
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::open(directory.path(), engine.clone(), Catalog::new()?)?;
        let discord = Arc::new(TestDiscord::default());
        registry.discord = Some(discord.clone());

        let source = component("with-role");
        let id = registry.register_with_discord(admin, 7, &source).await?;
        assert_eq!(registry.installed[&id].role_id, Some(ROLE_ID));
        let updated = registry.register_with_discord(admin, 7, &source).await?;
        assert_eq!(updated, id);

        let legacy_source = component("legacy-without-role");
        let legacy_id = registry.register(admin, 7, &legacy_source)?;
        assert_eq!(registry.installed[&legacy_id].role_id, None);
        registry
            .register_with_discord(admin, 7, &legacy_source)
            .await?;
        assert_eq!(registry.installed[&legacy_id].role_id, Some(ROLE_ID + 1));
        assert_eq!(discord.created.lock().unwrap().len(), 2);

        drop(registry);
        let restored = Registry::open(directory.path(), engine, Catalog::new()?)?;
        assert_eq!(restored.installed[&id].role_id, Some(ROLE_ID));
        assert_eq!(restored.installed[&legacy_id].role_id, Some(ROLE_ID + 1));
        Ok(())
    }

    #[tokio::test]
    async fn deleting_plugin_role_stops_and_persists_its_instance() -> Result<()> {
        let directory = tempdir()?;
        let engine = crate::runtime::engine()?;
        let admin = Administrator::Guild(7);
        let mut registry = Registry::open(directory.path(), engine.clone(), Catalog::new()?)?;
        registry.discord = Some(Arc::new(TestDiscord::default()));
        let id = registry
            .register_with_discord(admin, 7, &component("role-delete"))
            .await?;
        let context = registry.start(admin, &id)?;
        assert!(context.is_live());

        assert_eq!(registry.role_deleted(7, ROLE_ID)?, 1);
        assert!(!context.is_live());
        assert!(registry.installed[&id].generation.is_none());

        drop(registry);
        let restored = Registry::open(directory.path(), engine, Catalog::new()?)?;
        assert!(restored.installed[&id].generation.is_none());
        Ok(())
    }

    #[test]
    fn deleting_plugin_role_stops_instance_even_if_persistence_fails() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let admin = Administrator::Guild(7);
        let id = registry.register(admin, 7, &component("role-delete-db-error"))?;
        registry.installed.get_mut(&id).unwrap().role_id = Some(ROLE_ID);
        let context = registry.start(admin, &id)?;
        registry.db = Box::new(FailedDatabase);

        assert!(registry.role_deleted(7, ROLE_ID).is_err());
        assert!(!context.is_live());
        assert!(registry.installed[&id].generation.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn discord_registration_does_not_install_after_role_creation_failure() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
        let discord = Arc::new(TestDiscord {
            create_fails: true,
            ..TestDiscord::default()
        });
        registry.discord = Some(discord.clone());

        assert!(
            registry
                .register_with_discord(
                    Administrator::Guild(7),
                    7,
                    wasm_encoder::Component::new().finish(),
                )
                .await
                .is_err()
        );
        assert!(discord.created.lock().unwrap().is_empty());
        assert!(
            registry
                .register_with_discord(Administrator::Guild(7), 7, component("role-failure"))
                .await
                .is_err()
        );
        assert!(registry.installed.is_empty());
        assert!(discord.deleted.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn discord_registration_rolls_back_the_role_when_database_commit_fails() -> Result<()> {
        let engine = crate::runtime::engine()?;
        let mut registry = Registry::with_database(FailedDatabase, engine, Catalog::new()?)?;
        let discord = Arc::new(TestDiscord::default());
        registry.discord = Some(discord.clone());

        assert!(
            registry
                .register_with_discord(Administrator::Guild(7), 7, component("db-failure"))
                .await
                .is_err()
        );
        assert!(registry.installed.is_empty());
        assert_eq!(*discord.deleted.lock().unwrap(), vec![(7, ROLE_ID)]);
        Ok(())
    }
}
