mod calls;
mod dependencies;
mod detection;
pub(crate) mod expressions;
mod records;
mod responses;
mod turn;
pub(crate) mod updates;
pub use calls::Access;
pub(crate) use turn::{Turn, extract_image_links};
mod interaction;
#[cfg(test)]
mod testing;
mod voice;
pub(crate) use interaction::InteractionDenied;
use interaction::Pending;
pub use interaction::{Actor, Control};

use crate::{
    Command, Reply,
    config::Values,
    discord::{Registration, Routes},
    package::{Listing, Package},
    policy::{self, Availability, Grants, HostPolicy},
    runtime::{Input, Output, Runtime},
    services::{Destination, MAX_FILE, UserError},
    storage::{Sealed, Storage},
};
use anyhow::{Context, Result, ensure};
use parking_lot::{ArcMutexGuard, Mutex, RawMutex, RwLock};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::{Arc, Weak},
};
use tokio::sync::{Semaphore, watch};
use twilight_model::application::command::Command as DiscordCommand;

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub struct Source {
    pub registry: String,
    pub publisher: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    installation: String,
    providers: Values,
    api_grants: Values,
    stopped_by: Option<String>,
    digest: String,
    source: Option<Source>,
    settings: Values,
    secrets: Option<Sealed>,
    enabled: bool,
    aliases: Values,
    grants: Grants,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending: BTreeMap<String, Pending>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    preferences: BTreeMap<u64, String>,
    records: records::Records,
}

#[derive(Clone)]
struct Installed {
    slots: Arc<Semaphore>,
    files: Arc<Semaphore>,
    changed: watch::Sender<()>,
    registrations: Arc<[DiscordCommand]>,
    package: Arc<Package>,
    saved: Saved,
    revision: String,
}

fn revision() -> String {
    hex::encode(rand::random::<[u8; 16]>())
}

impl Installed {
    fn new(package: Arc<Package>, saved: Saved) -> Result<Self> {
        let registrations =
            crate::discord::definitions(&package.manifest.commands, &saved.aliases)?;
        Ok(Self {
            package,
            slots: Arc::new(Semaphore::new(4)),
            files: Arc::new(Semaphore::new(2)),
            changed: watch::Sender::new(()),
            saved,
            registrations: registrations.into(),
            revision: revision(),
        })
    }

    fn availability(&self, host: &HostPolicy) -> Availability {
        policy::availability(
            host,
            self.saved.source.as_ref(),
            &self.package.manifest,
            &self.saved.digest,
        )
    }
    fn disable(&mut self) {
        self.revision = revision();
        self.saved.enabled = false;
        self.saved.pending.clear();
        self.saved.records.clear_watches();
    }

    fn check_grants(&self) -> Result<()> {
        let required = policy::required(&self.package.manifest);
        ensure!(
            self.saved.grants == required,
            "宣言された操作ごとに Guild の許可が必要です"
        );
        Ok(())
    }
    fn check_host(&self, host: &HostPolicy) -> Result<()> {
        match self.availability(host) {
            Availability::Available => Ok(()),
            Availability::LevelExceeded => {
                anyhow::bail!("Bot の権限上限 L{} を超えています", host.max_level)
            }
            Availability::ResourceExceeded => {
                anyhow::bail!("プラグインの計算量または保存容量が Bot の許容上限を超えています")
            }
            Availability::Unsupported => anyhow::bail!("必要な公式 API がホストにありません"),
            Availability::OfficialOnly => anyhow::bail!("公式ホスト限定の操作を含んでいます"),
            Availability::Rejected => anyhow::bail!("このバージョンは審査で却下されました"),
            Availability::PendingReview => {
                anyhow::bail!("このバージョンは公式ホストでの審査を通過していません")
            }
        }
    }
    fn upgrade_from(&mut self, old: &Self, storage: &Storage, guild: u64) -> Result<()> {
        ensure!(
            old.saved.digest != self.saved.digest,
            "このバージョンは導入済みです"
        );
        ensure!(
            old.saved.source.is_some() && old.saved.source == self.saved.source,
            "配布元と公開者を確認できません。別のパッケージを導入する場合は先に削除してください"
        );
        ensure!(
            old.package.manifest.version != self.package.manifest.version,
            "同じバージョンは差し替えできません"
        );
        let mut definitions = crate::runtime::Definitions::default();
        definitions.check_installed(&old.package.manifest)?;
        definitions.check_installed(&self.package.manifest)?;
        let old_values = old.values(storage, guild)?;
        let mut values = self.saved.settings.clone();
        for field in self.package.schema.fields(&values) {
            if let Some(value) = old_values.get(&field.key) {
                // Never convert a secret into a guest-readable setting.
                let was_secret = !old.saved.settings.contains_key(&field.key);
                if (field.kind == "secret") == was_secret {
                    values.insert(field.key, value.clone());
                }
            }
        }
        self.package
            .schema
            .validate(&values)
            .context("更新後の設定を検証できません。現在のバージョンを維持します")?;
        self.configure(storage, guild, values)?;
        self.saved.enabled = old.saved.enabled;
        self.saved.installation.clone_from(&old.saved.installation);
        self.saved.stopped_by.clone_from(&old.saved.stopped_by);
        self.inherit_buttons(old);
        self.saved
            .records
            .inherit(&old.saved.records, &self.saved.grants);
        if self.saved.grants.contains(policy::SETTINGS) {
            self.saved.preferences.clone_from(&old.saved.preferences);
        }
        Ok(())
    }

    fn context(&self, guild: u64) -> String {
        format!("{guild}/{}/{}", self.package.manifest.id, self.saved.digest)
    }

    fn values(&self, storage: &Storage, guild: u64) -> Result<Values> {
        let mut all = self.saved.settings.clone();
        all.extend(storage.unseal(&self.context(guild), &self.saved.secrets)?);
        Ok(all)
    }

    fn configure(&mut self, storage: &Storage, guild: u64, mut values: Values) -> Result<()> {
        self.saved.settings = self.package.schema.guest(&values);
        values.retain(|key, _| !self.saved.settings.contains_key(key));
        self.saved.secrets = storage.seal(&self.context(guild), &values)?;
        Ok(())
    }
}

#[derive(Clone)]
struct Guild {
    slots: Arc<Semaphore>,
    routes: Routes,
    desired: Option<watch::Sender<Arc<[DiscordCommand]>>>,
    phase: Registration,
    plugins: BTreeMap<String, Installed>,
    revision: String,
}

impl Guild {
    fn active_commands(&self) -> impl Iterator<Item = (&DiscordCommand, &str)> {
        self.plugins
            .values()
            .filter(|p| p.saved.enabled)
            .flat_map(|p| p.registrations.iter().map(|c| (c, p.revision.as_str())))
    }

    // Publish only after a successful commit. Settings change the execution
    // revision, but leave the Discord command definitions and IDs alone.
    fn publish_commands(&mut self) {
        let Some(tx) = &self.desired else { return };
        let mut commands: Vec<_> = self.active_commands().map(|(c, _)| c).collect();
        commands.sort_unstable_by_key(|c| &c.name);
        let old = tx.borrow();
        if old.iter().eq(commands.iter().copied()) {
            return;
        }
        let next: Arc<[DiscordCommand]> = commands.into_iter().cloned().collect();
        self.routes.retain_unchanged(&old, &next);
        drop(old);
        self.phase = Registration::Pending;
        tx.send_replace(next);
    }

    fn commit(&self, storage: &Storage, id: u64) -> Result<()> {
        let records: BTreeMap<_, _> = self.plugins.iter().map(|(k, p)| (k, &p.saved)).collect();
        storage.commit(id, &serde_json::to_vec(&records)?)
    }
    fn validate(&self) -> Result<()> {
        let mut names = HashSet::new();
        let mut menus = 0;
        let mut definitions = crate::runtime::Definitions::default();
        for plugin in self.plugins.values() {
            definitions.check_installed(&plugin.package.manifest)?;
            for command in plugin.registrations.iter() {
                if command.kind == twilight_model::application::command::CommandType::Message {
                    menus += 1;
                }
                let name = &command.name;
                ensure!(
                    !crate::discord::global::reserved(name),
                    "/{name} は Bot 共通のコマンドです。別の登録名を指定してください"
                );
                ensure!(
                    names.insert(name),
                    "登録名 /{name} が重複しています。新しく導入する側の名前を変更してください"
                );
            }
        }
        ensure!(menus <= 5, "メッセージメニューは合計5件までです");
        ensure!(
            names.len() - menus <= 100,
            "登録できるコマンドは合計100件までです"
        );
        Ok(())
    }
}

#[derive(Serialize)]
pub struct PluginView {
    pub permissions: policy::Permissions,
    pub budget: crate::resources::Budget,
    pub storage_bytes: u64,
    pub api_grants: Values,
    pub available_apis: Vec<String>,
    pub providers: Values,
    pub stopped_by: Option<String>,
    #[serde(flatten)]
    pub listing: Listing,
    pub enabled: bool,
    pub discord: BTreeMap<String, Registration>,
    pub availability: Availability,
    pub source: Option<Source>,
    pub aliases: Values,
}

#[derive(Serialize)]
pub struct GuildView {
    pub max_permission_level: u8,
    pub operations: BTreeMap<String, String>,
    pub discord_sync: Option<Registration>,
    pub revision: String,
    pub plugins: Vec<PluginView>,
}

pub enum Delivery {
    Local {
        digest: String,
        grants: Grants,
    },
    Registry {
        origin: String,
        selection: crate::registry::Selection,
        grants: Grants,
    },
}

pub enum Change {
    Enable,
    Disable,
    Settings(Values),
    Providers(Values),
    Apis(Values),
    Remove,
}

pub(crate) struct DiscordRequest {
    pub source: String,
    pub name: String,
    pub args: Values,
    pub focused: Option<String>,
    pub private: bool,
}

pub enum Origin<'a> {
    Discord {
        user: u64,
        channel: u64,
        source: &'a str,
        elapsed: u64,
        attachment_limit: u64,
        can_manage: bool,
    },
    Web {
        session: String,
        revision: &'a str,
    },
}

// Copy only what the invocation needs while holding the Guild lock.
struct Invocation {
    turn: Option<Arc<Turn>>,
    slots: Arc<Semaphore>,
    files: Arc<Semaphore>,
    changed: watch::Receiver<()>,
    package: Arc<Package>,
    revision: String,
    settings: Values,
    command: Command,
    state: String,
    channel: Option<u64>,
    can_manage: bool,
}

impl Invocation {
    fn new(plugin: &Installed, command: Command, state: String) -> Self {
        Self {
            turn: None,
            slots: plugin.slots.clone(),
            files: plugin.files.clone(),
            changed: plugin.changed.subscribe(),
            package: plugin.package.clone(),
            revision: plugin.revision.clone(),
            settings: plugin.saved.settings.clone(),
            command,
            state,
            channel: None,
            can_manage: false,
        }
    }
}

struct ManagedGuild {
    name: String,
    icon: Option<String>,
    state: Arc<Mutex<Guild>>,
}

struct Core {
    storage: Storage,
    guilds: RwLock<BTreeMap<u64, ManagedGuild>>,
    discover: bool,
    packages: Mutex<BTreeMap<String, Weak<Package>>>,
    runtime: Runtime,
    host: HostPolicy,
    slots: Semaphore,
    external: Semaphore,
    conversations: turn::Conversations,
    images: turn::Images,
    avatar_origin: reqwest::Url,
    conversions: Arc<Semaphore>,
    previews: expressions::Previews,
    responses: responses::Responses,
    voice: std::sync::OnceLock<voice::Hub>,
    message_content: std::sync::OnceLock<bool>,
}

#[derive(Clone)]
pub struct App(Arc<Core>);

impl App {
    pub fn open(data: PathBuf, ids: &[u64], connected: bool, host: HostPolicy) -> Result<Self> {
        ensure!(!ids.is_empty(), "管理対象の Guild が必要です");
        let app = Self::new(data, host, false)?;
        for &id in ids {
            ensure!(
                id != 0 && !app.manages(id),
                "Guild ID が不正または重複しています"
            );
            app.insert_guild(id, "ローカル Guild".into(), None, connected)?;
        }
        Ok(app)
    }

    /// The Gateway supplies membership and guild profiles in live mode.
    pub fn open_all(data: PathBuf, host: HostPolicy) -> Result<Self> {
        Self::new(data, host, true)
    }

    fn new(data: PathBuf, host: HostPolicy, discover: bool) -> Result<Self> {
        ensure!(
            host.max_level <= policy::MAX_LEVEL,
            "権限上限は 0〜3 で指定してください"
        );
        Ok(Self(Arc::new(Core {
            runtime: Runtime::with_limits(host.resources)?,
            host,
            slots: Semaphore::new(16),
            external: Semaphore::new(6),
            conversations: Default::default(),
            images: Default::default(),
            avatar_origin: "https://cdn.discordapp.com/".parse()?,
            conversions: Arc::new(Semaphore::new(2)),
            previews: Default::default(),
            responses: responses::Responses::new()?,
            voice: Default::default(),
            message_content: Default::default(),
            storage: Storage::open(data)?,
            guilds: Default::default(),
            packages: Default::default(),
            discover,
        })))
    }

    fn insert_guild(
        &self,
        guild: u64,
        name: String,
        icon: Option<String>,
        connected: bool,
    ) -> Result<()> {
        let storage = &self.0.storage;
        let mut cache = self.0.packages.lock();
        let mut plugins = BTreeMap::new();
        let mut revoked = false;
        if let Some(bytes) = storage.read(guild)? {
            let records: BTreeMap<String, Saved> = serde_json::from_slice(&bytes)?;
            for (id, saved) in records {
                let package = match cache.get(&saved.digest).and_then(Weak::upgrade) {
                    Some(package) => package,
                    None => {
                        let bytes = storage.load(&saved.digest)?;
                        let package = Arc::new(Package::load(&self.0.runtime, &bytes)?);
                        cache.insert(saved.digest.clone(), Arc::downgrade(&package));
                        package
                    }
                };
                ensure!(package.manifest.id == id, "保存された ID が一致しません");
                let mut plugin = Installed::new(package, saved)?;
                let all = plugin.values(storage, guild)?;
                ensure!(
                    plugin.saved.settings == plugin.package.schema.guest(&all),
                    "保存済みの設定形式が不正です"
                );
                plugin
                    .package
                    .schema
                    .restore_empty_strings(&mut plugin.saved.settings);
                plugin.check_grants()?;
                if plugin.saved.enabled
                    && plugin.availability(&self.0.host) != Availability::Available
                {
                    plugin.disable();
                    revoked = true;
                }
                if plugin.saved.enabled {
                    plugin.package.schema.validate(&all)?;
                }
                plugins.insert(id, plugin);
            }
        }
        let mut state = Guild {
            slots: Arc::new(Semaphore::new(8)),
            desired: connected.then(|| watch::Sender::new(Arc::from([]))),
            routes: Default::default(),
            phase: Registration::Pending,
            plugins,
            revision: revision(),
        };
        state.validate()?;
        revoked |= state.reconcile(None)?;
        state.publish_commands();
        if revoked {
            state.commit(storage, guild)?;
        }
        self.0.guilds.write().insert(
            guild,
            ManagedGuild {
                name,
                icon,
                state: Arc::new(Mutex::new(state)),
            },
        );
        Ok(())
    }

    // Membership changes are serialized by the Gateway event loop.
    pub(crate) fn joined(&self, id: u64, name: String, icon: Option<String>) -> Result<bool> {
        if let Some(entry) = self.0.guilds.write().get_mut(&id) {
            entry.name = name;
            entry.icon = icon;
            return Ok(false);
        }
        if !self.0.discover {
            return Ok(false);
        }
        self.insert_guild(id, name, icon, true)?;
        Ok(true)
    }

    pub(crate) fn left(&self, id: u64) {
        if self.0.discover {
            // Dropping the last command sender stops the corresponding writer.
            self.0.guilds.write().remove(&id);
        }
    }

    pub(crate) fn discovers_guilds(&self) -> bool {
        self.0.discover
    }

    pub(crate) fn manages(&self, id: u64) -> bool {
        self.0.guilds.read().contains_key(&id)
    }

    fn guild(&self, id: u64) -> Result<ArcMutexGuard<RawMutex, Guild>> {
        Ok(self
            .0
            .guilds
            .read()
            .get(&id)
            .context("管理対象外の Guild です")?
            .state
            .lock_arc())
    }

    pub fn guilds(&self) -> Vec<u64> {
        self.0.guilds.read().keys().copied().collect()
    }

    pub(crate) fn profiles(&self) -> Vec<(u64, String, Option<String>)> {
        self.0
            .guilds
            .read()
            .iter()
            .map(|(&id, g)| (id, g.name.clone(), g.icon.clone()))
            .collect()
    }

    pub fn view(&self, id: u64) -> Result<GuildView> {
        let guild = self.guild(id)?;
        let mut plugins = Vec::new();
        for plugin in guild.plugins.values() {
            let mut listing = plugin.package.listing();
            listing.fields = plugin
                .package
                .schema
                .fields(&plugin.values(&self.0.storage, id)?);
            for cmd in &mut listing.manifest.commands {
                cmd.name = cmd.registered_name(&plugin.saved.aliases);
            }
            let mut discord = BTreeMap::new();
            if plugin.saved.enabled && guild.desired.is_some() {
                for root in plugin.registrations.iter() {
                    discord.insert(
                        root.name.clone(),
                        guild.routes.status(&root.name, guild.phase),
                    );
                }
            }
            plugins.push(PluginView {
                budget: self.budget(&listing.manifest),
                storage_bytes: plugin.saved.storage_bytes(),
                permissions: policy::permissions(&listing.manifest),
                api_grants: plugin.saved.api_grants.clone(),
                available_apis: guild
                    .optional_apis(&listing.manifest.id)
                    .into_keys()
                    .collect(),
                providers: plugin.saved.providers.clone(),
                stopped_by: plugin.saved.stopped_by.clone(),
                discord,
                listing,
                enabled: plugin.saved.enabled,
                availability: plugin.availability(&self.0.host),
                source: plugin.saved.source.clone(),
                aliases: plugin.saved.aliases.clone(),
            });
        }
        Ok(GuildView {
            max_permission_level: self.0.host.max_level,
            operations: self.operations(),
            discord_sync: guild.desired.as_ref().map(|_| guild.phase),
            revision: guild.revision.clone(),
            plugins,
        })
    }

    fn operations(&self) -> BTreeMap<String, String> {
        self.0
            .host
            .official
            .iter()
            .flat_map(|host| &host.api.operations)
            .map(|(id, op)| (id.clone(), op.description.clone()))
            .collect()
    }

    pub(crate) fn budget(&self, manifest: &crate::runtime::Manifest) -> crate::resources::Budget {
        self.0.host.resources.budget(manifest)
    }

    pub fn availability(&self, source: Option<&Source>, listing: &Listing) -> Availability {
        policy::availability(&self.0.host, source, &listing.manifest, &listing.digest)
    }

    pub(crate) fn official_host(&self) -> bool {
        self.0.host.official.is_some()
    }

    pub(crate) fn sync_reviews(
        &self,
        origin: &str,
        offers: &[crate::registry::Offer],
    ) -> Result<()> {
        let Some(host) = &self.0.host.official else {
            return Ok(());
        };
        // Serialize with loading a guild so that it cannot miss a revocation.
        let _loading = self.0.packages.lock();
        host.sync_reviews(origin, offers)?;
        for id in self.guilds() {
            let Ok(mut current) = self.guild(id) else {
                continue;
            };
            let mut next = None;
            for (key, plugin) in &current.plugins {
                if plugin.saved.enabled
                    && plugin.availability(&self.0.host) != Availability::Available
                {
                    next.get_or_insert_with(|| current.clone())
                        .plugins
                        .get_mut(key)
                        .unwrap()
                        .disable();
                }
            }
            if let Some(next) = next {
                self.commit_edit(id, &mut current, next)?;
            }
        }
        Ok(())
    }

    pub fn inspect(&self, bytes: &[u8]) -> Result<Package> {
        Package::load(&self.0.runtime, bytes)
    }

    fn edit(
        &self,
        id: u64,
        expected: &str,
        change: impl FnOnce(&mut Guild) -> Result<()>,
    ) -> Result<()> {
        let mut current = self.guild(id)?;
        ensure!(
            current.revision == expected,
            "構成が変更されました。再読み込みしてください"
        );
        let mut next = current.clone();
        change(&mut next)?;
        self.commit_edit(id, &mut current, next)
    }

    fn commit_edit(&self, id: u64, current: &mut Guild, mut next: Guild) -> Result<()> {
        next.reconcile(Some(current))?;
        next.prune_apis();
        next.commit(&self.0.storage, id)?;
        next.revision = revision();
        next.publish_commands();
        for (key, old) in &current.plugins {
            if next
                .plugins
                .get(key)
                .is_none_or(|p| p.revision != old.revision)
            {
                old.changed.send_replace(());
            }
        }
        *current = next;
        Ok(())
    }

    pub fn install(
        &self,
        guild: u64,
        expected: &str,
        bytes: &[u8],
        delivery: Delivery,
        aliases: Values,
        providers: Values,
    ) -> Result<()> {
        let mut plugin = self.prepare(bytes, delivery, aliases, providers)?;
        let id = plugin.package.manifest.id.clone();
        self.edit(guild, expected, |next| {
            // Review may have changed while the package was compiling.
            plugin.check_host(&self.0.host)?;
            if let Some(old) = next.plugins.get(&id) {
                plugin.upgrade_from(old, &self.0.storage, guild)?;
            }
            let digest = plugin.saved.digest.clone();
            next.plugins.insert(id.clone(), plugin);
            next.check_links(&id)?;
            next.validate()?;
            self.0.storage.cache(&digest, bytes)
        })
    }

    fn prepare(
        &self,
        bytes: &[u8],
        delivery: Delivery,
        aliases: Values,
        providers: Values,
    ) -> Result<Installed> {
        let digest = match &delivery {
            Delivery::Local { digest, .. } => digest,
            Delivery::Registry { selection, .. } => &selection.digest,
        };
        ensure!(
            &crate::package::digest(bytes) == digest,
            "確認した ZIP と取得した ZIP が異なります"
        );
        let package = Arc::new(self.inspect(bytes)?);
        let id = package.manifest.id.clone();
        let (source, grants) = match delivery {
            Delivery::Local { grants, .. } => (None, grants),
            Delivery::Registry {
                origin,
                selection,
                grants,
            } => {
                ensure!(
                    selection.id == id && selection.version == package.manifest.version,
                    "取得したバージョンが選択内容と一致しません"
                );
                (
                    Some(Source {
                        registry: origin,
                        publisher: selection.publisher,
                    }),
                    grants,
                )
            }
        };
        let saved = Saved {
            installation: revision(),
            api_grants: Values::new(),
            providers,
            stopped_by: None,
            digest: package.digest.clone(),
            source,
            enabled: false,
            settings: package.schema.defaults(),
            secrets: None,
            aliases,
            grants,
            pending: BTreeMap::new(),
            preferences: BTreeMap::new(),
            records: Default::default(),
        };
        let plugin = Installed::new(package, saved)?;
        plugin.check_grants()?;
        Ok(plugin)
    }

    pub fn change(&self, guild: u64, expected: &str, id: &str, change: Change) -> Result<()> {
        self.edit(guild, expected, |next| {
            let plugin = next.plugins.get_mut(id).context("未導入のプラグインです")?;
            plugin.revision = revision();
            match change {
                Change::Remove => {
                    next.plugins.remove(id);
                    for caller in next.plugins.values_mut() {
                        let before = caller.saved.providers.len();
                        caller.saved.providers.retain(|_, target| target != id);
                        if caller.saved.providers.len() != before && caller.saved.enabled {
                            caller.stop_for(id);
                        }
                    }
                }
                Change::Disable => plugin.disable(),
                Change::Enable => {
                    plugin.check_host(&self.0.host)?;
                    plugin
                        .package
                        .schema
                        .validate(&plugin.values(&self.0.storage, guild)?)?;
                    plugin.saved.enabled = true;
                    plugin.saved.stopped_by = None;
                    next.check_links(id)?;
                }
                Change::Apis(apis) => {
                    next.check_apis(id, &apis)?;
                    next.plugins.get_mut(id).unwrap().saved.api_grants = apis;
                }
                Change::Providers(providers) => {
                    plugin.saved.providers = providers;
                    next.check_links(id)?;
                }
                Change::Settings(patch) => {
                    let values = plugin
                        .package
                        .schema
                        .apply(&plugin.values(&self.0.storage, guild)?, patch)?;
                    plugin.configure(&self.0.storage, guild, values)?;
                    plugin.saved.pending.retain(|_, item| !item.submit);
                }
            }
            Ok(())
        })
    }

    pub(crate) fn plugin_states(&self, guild: u64) -> Option<Vec<(String, bool)>> {
        let state = self.guild(guild).ok()?;
        Some(
            state
                .plugins
                .iter()
                .map(|(id, p)| (id.clone(), p.saved.enabled))
                .collect(),
        )
    }

    pub(crate) fn command_updates(&self, id: u64) -> watch::Receiver<Arc<[DiscordCommand]>> {
        self.guild(id)
            .expect("managed guild")
            .desired
            .as_ref()
            .expect("Discord enabled")
            .subscribe()
    }

    pub(crate) fn finish_sync(
        &self,
        id: u64,
        desired: &Arc<[DiscordCommand]>,
        routes: Option<Routes>,
    ) {
        let Ok(mut guild) = self.guild(id) else {
            return;
        };
        // A later edit supersedes even a successful HTTP response. The
        // receiver already holds the newest set, including an A -> B -> A edit.
        if !Arc::ptr_eq(&guild.desired.as_ref().unwrap().borrow(), desired) {
            return;
        }
        if let Some(routes) = routes {
            guild.routes = routes;
            guild.phase = Registration::Ready;
        } else {
            guild.phase = Registration::Retrying;
        }
    }

    pub(crate) fn discord_request(
        &self,
        id: u64,
        command: twilight_model::application::interaction::application_command::CommandData,
    ) -> Option<DiscordRequest> {
        let guild = self.guild(id).ok()?;
        let (name, args, focused) = crate::discord::resolve(&guild.routes, id, command)?;
        guild
            .plugins
            .values()
            .filter(|p| p.saved.enabled)
            .find_map(|p| {
                let cmd = p
                    .package
                    .manifest
                    .commands
                    .iter()
                    .find(|c| c.registered_name(&p.saved.aliases) == name)?;
                Some((p.revision.clone(), cmd.private_reply()))
            })
            .map(|(source, private)| DiscordRequest {
                source,
                name,
                args,
                focused,
                private,
            })
    }

    pub fn discord_commands(&self, guild: u64) -> Vec<(DiscordCommand, String)> {
        self.guild(guild)
            .expect("managed guild")
            .active_commands()
            .map(|(cmd, revision)| (cmd.clone(), revision.to_owned()))
            .collect()
    }

    fn command(
        &self,
        guild: u64,
        origin: Origin<'_>,
        name: &str,
    ) -> Result<(Invocation, Actor, Option<u64>, usize)> {
        let state = self.guild(guild)?;
        let (actor, source, channel, ms, max_file, can_manage) = match origin {
            Origin::Web { session, revision } => {
                ensure!(
                    revision == state.revision,
                    "構成が変更されました。再読み込みしてください"
                );
                (Actor::Web(session), None, None, None, MAX_FILE, true)
            }
            Origin::Discord {
                user,
                channel,
                source,
                elapsed,
                attachment_limit,
                can_manage,
            } => (
                Actor::Discord(user),
                Some(source),
                Some(channel),
                Some(elapsed),
                attachment_limit.min(MAX_FILE as u64) as usize,
                can_manage,
            ),
        };
        let mut call = state
            .plugins
            .values()
            .filter(|p| p.saved.enabled && source.is_none_or(|s| s == p.revision))
            .find_map(|p| {
                p.package
                    .manifest
                    .commands
                    .iter()
                    .find(|c| c.registered_name(&p.saved.aliases) == name)
                    .map(|c| Invocation::new(p, c.clone(), String::new()))
            })
            .context("このコマンドは現在利用できません")?;
        call.channel = channel;
        call.can_manage = can_manage;
        Ok((call, actor, ms, max_file))
    }

    pub async fn run(
        &self,
        guild: u64,
        origin: Origin<'_>,
        command: &str,
        args: Values,
    ) -> Result<Reply> {
        self.run_turn(guild, origin, command, args, None).await
    }

    pub(crate) async fn run_turn(
        &self,
        guild: u64,
        origin: Origin<'_>,
        command: &str,
        mut args: Values,
        mut turn: Option<Turn>,
    ) -> Result<Reply> {
        let (mut call, actor, ms, max_file) = self.command(guild, origin, command)?;
        if call
            .command
            .uses
            .iter()
            .any(|s| s == policy::ATTACHMENT_URLS)
            && let Some(message) = args.get_mut("message")
        {
            *message = extract_image_links(message, &mut turn.get_or_insert_default().links);
        }
        call.turn = turn.map(Arc::new);
        self.invoke(guild, call, actor, args, ms, max_file).await
    }

    pub async fn complete(
        &self,
        guild: u64,
        origin: Origin<'_>,
        command: &str,
        args: Values,
        focused: String,
    ) -> Result<(String, Vec<(String, String)>)> {
        let (mut call, actor, _, _) = self.command(guild, origin, command)?;
        let kind = call
            .command
            .arguments
            .iter()
            .find(|arg| arg.name == focused && arg.autocomplete)
            .context("補完対象がありません")?
            .kind
            .clone();
        let input = Input {
            args,
            focused: Some(focused),
            ..Default::default()
        };
        let (Output::Choices(choices), _) = self
            .execute(guild, &mut call, &actor, input, Destination::Attachment(0))
            .await?
        else {
            unreachable!()
        };
        Ok((kind, choices))
    }

    async fn execute(
        &self,
        guild: u64,
        call: &mut Invocation,
        actor: &Actor,
        mut input: Input,
        destination: Destination,
    ) -> Result<(Output, Vec<Control>)> {
        let id = &call.package.manifest.id;
        let conversation =
            input.focused.is_none() && call.command.uses.iter().any(|id| id == policy::CONTEXT);
        // Serialize channel writes from controls and incoming posts. Other commands
        // (e.g. clearing a running conversation) can still invalidate a snapshot.
        let interactive = input.focused.is_none()
            && call.command.uses.iter().any(|s| s == policy::CHANNEL)
            && (call.command.uses.iter().any(|id| id == policy::WATCH)
                || call
                    .package
                    .manifest
                    .actions
                    .iter()
                    .any(|action| action.uses.iter().any(|s| s == policy::CHANNEL)));
        let _turn = if conversation || interactive {
            Some(self.0.conversations.enter(self, guild, call, actor).await?)
        } else {
            None
        };
        let _permits = self.admit(guild, &call.slots, &call.command.uses)?;
        let access = Access::new(
            self,
            guild,
            call,
            actor,
            destination,
            input.focused.is_some(),
        );
        // Access holds the turn during execution. A VC subscription retains
        // the invocation, but must not keep Discord's progress sender alive.
        input.display = call.turn.as_ref().map(|t| t.display.clone());
        input.passive = call.turn.as_ref().is_some_and(|t| t.passive);
        if !conversation {
            call.turn = None;
        }
        input.settings = std::mem::take(&mut call.settings);
        input.state = std::mem::take(&mut call.state);
        input.can_manage = call.can_manage;
        if let Actor::Discord(user) = actor {
            input.actor = Some(*user);
        }
        let snapshot = self.read_records(guild, call, actor, &mut input)?;
        let seconds = if input.focused.is_some() {
            2
        } else if conversation {
            180
        } else {
            40
        };
        let run = self
            .0
            .runtime
            .invoke(&call.package, &call.command, input, access);
        let output = tokio::select! {
            biased;
            _ = call.changed.changed() => anyhow::bail!("実行中にプラグインが変更されました"),
            result = tokio::time::timeout(std::time::Duration::from_secs(seconds), run) =>
                result.map_err(|_| UserError("コマンドの実行期限を超えました。".into()))??,
        };
        ensure!(
            self.guild(guild)?
                .plugins
                .get(id)
                .is_some_and(|p| p.revision == call.revision),
            "実行中にプラグインが変更されました"
        );
        self.commit_response(guild, call, actor, snapshot, output)
    }

    async fn invoke(
        &self,
        guild: u64,
        mut call: Invocation,
        actor: Actor,
        args: Values,
        ms: Option<u64>,
        max_file: usize,
    ) -> Result<Reply> {
        let input = Input {
            args,
            ms,
            ..Default::default()
        };
        let (output, buttons) = self
            .execute(
                guild,
                &mut call,
                &actor,
                input,
                Destination::Attachment(max_file),
            )
            .await?;
        match output {
            Output::Embed(embed, _) => Ok(Reply::Embed { embed, buttons }),
            Output::Text(content, _) if !buttons.is_empty() => {
                Ok(Reply::Buttons { content, buttons })
            }
            Output::Text(text, _) => Ok(Reply::Text(text)),
            Output::Attachments(files) => Ok(Reply::Attachments(files)),
            Output::Voice(action) => {
                let (Actor::Discord(user), Some(channel)) = (actor, call.channel) else {
                    return Err(UserError(
                        "VC 操作は Discord のテキストチャンネルで実行してください。".into(),
                    )
                    .into());
                };
                self.voice_command(guild, user, channel, call, action).await
            }
            Output::Ignore
            | Output::Playback(_)
            | Output::Choices(_)
            | Output::Watch(..)
            | Output::Mentions(..)
            | Output::Preference(..)
            | Output::SaveChannel(..)
            | Output::SavePersonal(..) => unreachable!(),
        }
    }
}
