use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use twilight_gateway::{
    CloseFrame, Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt as _,
};
use twilight_http::Client;

use super::discord_cache::DiscordCache;
use super::discord_voice::VoiceHub;
use super::management::{PluginManagement, RunningPlugins};
use super::{GatewayMetrics, Registry, discord_api::GatewayEventEnvelope};

const EVENT_BUFFER: usize = 256;
const COMMAND_DISPATCH_CAPACITY: usize = 64;
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Owns the bot's single Twilight Gateway shard and distributes received events.
pub struct DiscordGateway {
    registry: Arc<Mutex<Registry>>,
    intents: Intents,
    confirmed_intents: watch::Receiver<Option<Intents>>,
    raw_events: broadcast::Sender<Arc<Event>>,
    voice: Arc<VoiceHub>,
    shutdown: CancellationToken,
    task: Option<JoinHandle<()>>,
    management_ready: Option<Arc<AtomicBool>>,
}

impl DiscordGateway {
    /// Start the Gateway shard and attach the matching REST client to the registry.
    ///
    /// The caller must keep this value alive while the bot is running. Dropping it
    /// requests a graceful close; `shutdown` also waits for the shard task to end.
    pub fn start(
        registry: Arc<Mutex<Registry>>,
        token: impl Into<String>,
        intents: Intents,
    ) -> Result<Self> {
        let token = token.into();
        let client = Arc::new(Client::new(token.clone()));
        Self::start_inner(registry, token, intents, client, None)
    }

    /// Start the Gateway and install the Core `/plugin` manager for Guild and
    /// Bot DM contexts. The manager shares the live plugin set with the caller.
    pub async fn start_managed(
        registry: Arc<Mutex<Registry>>,
        token: impl Into<String>,
        intents: Intents,
        running: RunningPlugins,
    ) -> Result<Self> {
        let token = token.into();
        let client = Arc::new(Client::new(token.clone()));
        let application = client
            .current_user_application()
            .await
            .context("Discord application information is unavailable")?
            .model()
            .await
            .context("Discord application information is invalid")?;
        let management_ready = Arc::new(AtomicBool::new(false));
        let manager = PluginManagement::start(
            Arc::clone(&registry),
            Arc::clone(&client),
            application,
            running,
            Arc::clone(&management_ready),
        )
        .await?;
        let mut gateway = Self::start_inner(registry, token, intents, client, Some(manager))?;
        gateway.management_ready = Some(management_ready);
        Ok(gateway)
    }

    fn start_inner(
        registry: Arc<Mutex<Registry>>,
        token: String,
        intents: Intents,
        client: Arc<Client>,
        management: Option<Arc<PluginManagement>>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Handle::try_current()
            .context("Discord Gateway requires an active Tokio runtime")?;
        configure_tls_provider();
        let (intent_sender, confirmed_intents) = watch::channel(None);
        let (gateway_metrics_sender, gateway_metrics_receiver) =
            watch::channel(GatewayMetrics::default());
        let (events, _) = broadcast::channel(EVENT_BUFFER);
        let (raw_events, _) = broadcast::channel(EVENT_BUFFER);
        let cache = Arc::new(DiscordCache::new(intents));
        let command_dispatches = Arc::new(Semaphore::new(COMMAND_DISPATCH_CAPACITY));
        let shard = Shard::new(ShardId::ONE, token, intents);
        let voice = Arc::new(VoiceHub::new(shard.sender(), confirmed_intents.clone()));
        registry
            .lock()
            .map_err(|_| anyhow::anyhow!("registry lock poisoned"))?
            .set_twilight_gateway(
                Arc::clone(&client),
                confirmed_intents.clone(),
                gateway_metrics_receiver,
                Some(events.clone()),
                Some(Arc::clone(&voice)),
                Arc::clone(&cache),
            )?;

        let shutdown = CancellationToken::new();
        let command_registry = Arc::clone(&registry);
        let task = runtime.spawn(run_shard(
            registry,
            shard,
            Arc::clone(&voice),
            intents,
            events.clone(),
            raw_events.clone(),
            Arc::clone(&cache),
            command_dispatches,
            management,
            intent_sender,
            gateway_metrics_sender,
            shutdown.clone(),
        ));

        Ok(Self {
            registry: command_registry,
            intents,
            confirmed_intents,
            raw_events,
            voice,
            shutdown,
            task: Some(task),
            management_ready: None,
        })
    }

    /// Allow `/plugin` management after the persisted plugins have started.
    pub fn mark_plugins_ready(&self) {
        if let Some(ready) = &self.management_ready {
            ready.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Reconcile each Guild's Slash Commands with its active command Plugins.
    pub async fn sync_commands(&self) -> Result<()> {
        super::discord_api::sync_all_guild_commands(Arc::clone(&self.registry))
            .await
            .map_err(|error| anyhow::anyhow!("synchronize Guild Slash Commands: {error:?}"))
    }

    /// Intents requested in the Identify payload.
    pub const fn requested_intents(&self) -> Intents {
        self.intents
    }

    /// Intents confirmed by a successful READY or RESUMED event.
    pub fn confirmed_intents(&self) -> Option<Intents> {
        *self.confirmed_intents.borrow()
    }

    /// Wait until Discord confirms the Gateway session after READY or RESUMED.
    pub async fn wait_until_ready(&self) -> Result<Intents> {
        tokio::time::timeout(Duration::from_secs(60), async {
            let mut confirmed = self.confirmed_intents.clone();
            loop {
                if let Some(intents) = *confirmed.borrow() {
                    return Ok(intents);
                }
                confirmed
                    .changed()
                    .await
                    .context("Discord Gateway ended before READY")?;
            }
        })
        .await
        .context("timed out waiting for Discord Gateway READY")?
    }

    /// Whether message bodies may be returned from Discord REST responses.
    pub fn message_content_ready(&self) -> bool {
        self.confirmed_intents()
            .is_some_and(|intents| intents.contains(Intents::MESSAGE_CONTENT))
    }

    /// Subscribe to raw Gateway events for trusted Core code. The broadcast queue
    /// is bounded; a slow receiver gets `Lagged` instead of silently missing data.
    pub fn subscribe_events(&self) -> broadcast::Receiver<Arc<Event>> {
        self.raw_events.subscribe()
    }

    /// Close the shard and wait for its Gateway task to finish.
    pub async fn shutdown(mut self) {
        self.voice.shutdown();
        self.shutdown.cancel();
        if let Some(task) = self.task.take()
            && let Err(error) = task.await
        {
            tracing::error!(?error, "Discord Gateway task failed during shutdown");
        }
    }
}

impl Drop for DiscordGateway {
    fn drop(&mut self) {
        self.voice.shutdown();
        self.shutdown.cancel();
    }
}

#[derive(Clone, Copy)]
enum SessionState {
    Identified,
    Resumed,
    Closed,
    Invalidated,
}

fn update_confirmed_intents(
    state: SessionState,
    requested: Intents,
    confirmed: &watch::Sender<Option<Intents>>,
) {
    match state {
        SessionState::Identified | SessionState::Resumed => {
            confirmed.send_replace(Some(requested));
        }
        SessionState::Closed | SessionState::Invalidated => {
            confirmed.send_replace(None);
        }
    }
}

fn configure_tls_provider() {
    if rustls::crypto::ring::default_provider()
        .install_default()
        .is_err()
    {
        tracing::debug!("using the process-wide Rustls crypto provider");
    }
}

async fn run_shard(
    registry: Arc<Mutex<Registry>>,
    mut shard: Shard,
    voice: Arc<VoiceHub>,
    intents: Intents,
    events: broadcast::Sender<Arc<GatewayEventEnvelope>>,
    raw_events: broadcast::Sender<Arc<Event>>,
    cache: Arc<DiscordCache>,
    command_dispatches: Arc<Semaphore>,
    management: Option<Arc<PluginManagement>>,
    confirmed_intents: watch::Sender<Option<Intents>>,
    gateway_metrics: watch::Sender<GatewayMetrics>,
    shutdown: CancellationToken,
) {
    let mut guilds = HashSet::new();
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            next = shard.next_event(EventTypeFlags::all()) => {
                match next {
                    Some(Ok(event)) => {
                        dispatch_event(
                            &registry,
                            event,
                            &cache,
                            &voice,
                            intents,
                            &confirmed_intents,
                            &gateway_metrics,
                            &mut guilds,
                            &events,
                            &raw_events,
                            &command_dispatches,
                            management.as_ref(),
                        );
                        let mut metrics = *gateway_metrics.borrow();
                        metrics.heartbeat_rtt_max_ms = if metrics.ready {
                            shard.latency().recent().iter()
                                .map(|latency| u64::try_from(latency.as_millis()).unwrap_or(u64::MAX))
                                .max()
                        } else {
                            None
                        };
                        metrics.voice_connected_guild_count = voice
                            .connected_guild_count()
                            .try_into()
                            .unwrap_or(u32::MAX);
                        gateway_metrics.send_replace(metrics);
                    }
                    Some(Err(error)) => {
                        cache.invalidate();
                        tracing::warn!(?error, "failed to receive Discord Gateway event");
                    }
                    None => {
                        cache.invalidate();
                        tracing::warn!("Discord Gateway shard event stream ended");
                        break;
                    }
                }
            }
        }
    }

    voice.shutdown();
    confirmed_intents.send_replace(None);
    let mut metrics = *gateway_metrics.borrow();
    metrics.ready = false;
    metrics.reconnecting = false;
    metrics.heartbeat_rtt_max_ms = None;
    gateway_metrics.send_replace(metrics);
    if shutdown.is_cancelled() {
        shard.close(CloseFrame::NORMAL);
        let close = async {
            while let Some(event) = shard.next_event(EventTypeFlags::all()).await {
                if matches!(event, Ok(Event::GatewayClose(_))) {
                    break;
                }
            }
        };
        if tokio::time::timeout(CLOSE_TIMEOUT, close).await.is_err() {
            tracing::warn!("timed out waiting for Discord Gateway close frame");
        }
    }
}

fn dispatch_event(
    registry: &Arc<Mutex<Registry>>,
    event: Event,
    cache: &DiscordCache,
    voice: &Arc<VoiceHub>,
    intents: Intents,
    confirmed_intents: &watch::Sender<Option<Intents>>,
    gateway_metrics: &watch::Sender<GatewayMetrics>,
    guilds: &mut HashSet<u64>,
    events: &broadcast::Sender<Arc<GatewayEventEnvelope>>,
    raw_events: &broadcast::Sender<Arc<Event>>,
    command_dispatches: &Arc<Semaphore>,
    management: Option<&Arc<PluginManagement>>,
) {
    let received_at = tokio::time::Instant::now();
    cache.update(&event);
    // Core-owned state caches consume Gateway events independently of Plugin subscriptions.
    voice.handle_event(&event);
    match &event {
        Event::Ready(ready) => {
            tracing::info!(bot_id = %ready.user.id, "Discord Gateway became ready");
            let joined = ready
                .guilds
                .iter()
                .map(|guild| guild.id.get())
                .collect::<HashSet<_>>();
            match registry.lock() {
                Ok(mut registry) => registry.set_gateway_guilds(joined.iter().copied()),
                Err(_) => {
                    tracing::error!("plugin registry lock poisoned while tracking Gateway Guilds")
                }
            }
            guilds.clear();
            guilds.extend(joined);
            update_confirmed_intents(SessionState::Identified, intents, confirmed_intents);
            let mut metrics = *gateway_metrics.borrow();
            metrics.ready = true;
            metrics.reconnecting = false;
            metrics.ever_ready = true;
            metrics.guild_count = guilds.len().try_into().unwrap_or(u32::MAX);
            metrics.heartbeat_rtt_max_ms = None;
            gateway_metrics.send_replace(metrics);
        }
        Event::Resumed => {
            tracing::info!("Discord Gateway session resumed");
            update_confirmed_intents(SessionState::Resumed, intents, confirmed_intents);
            let mut metrics = *gateway_metrics.borrow();
            metrics.ready = true;
            metrics.reconnecting = false;
            metrics.ever_ready = true;
            gateway_metrics.send_replace(metrics);
        }
        Event::GatewayClose(frame) => {
            tracing::warn!(?frame, "Discord Gateway connection closed");
            voice.shutdown();
            update_confirmed_intents(SessionState::Closed, intents, confirmed_intents);
            let mut metrics = *gateway_metrics.borrow();
            metrics.ready = false;
            metrics.reconnecting = metrics.ever_ready;
            metrics.heartbeat_rtt_max_ms = None;
            gateway_metrics.send_replace(metrics);
        }
        Event::GatewayInvalidateSession(_) => {
            voice.shutdown();
            update_confirmed_intents(SessionState::Invalidated, intents, confirmed_intents);
            let mut metrics = *gateway_metrics.borrow();
            metrics.ready = false;
            metrics.reconnecting = metrics.ever_ready;
            metrics.heartbeat_rtt_max_ms = None;
            gateway_metrics.send_replace(metrics);
        }
        Event::GuildCreate(guild) => {
            let guild_id = guild.id().get();
            guilds.insert(guild_id);
            match registry.lock() {
                Ok(mut registry) => registry.update_gateway_guild(guild_id, true),
                Err(_) => {
                    tracing::error!("plugin registry lock poisoned while tracking Gateway Guilds")
                }
            }
            let mut metrics = *gateway_metrics.borrow();
            metrics.guild_count = guilds.len().try_into().unwrap_or(u32::MAX);
            gateway_metrics.send_replace(metrics);
            if let Ok(permit) = Arc::clone(command_dispatches).try_acquire_owned() {
                let registry = Arc::clone(registry);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) =
                        super::discord_api::sync_guild_commands(registry, guild_id).await
                    {
                        tracing::warn!(
                            ?error,
                            guild_id,
                            "could not reconcile Guild Slash Commands after Gateway GuildCreate"
                        );
                    }
                });
            } else {
                tracing::warn!(
                    guild_id,
                    "skipping Guild command sync because dispatch capacity is full"
                );
            }
        }
        Event::GuildDelete(guild) if guild.unavailable != Some(true) => {
            let guild_id = guild.id.get();
            guilds.remove(&guild_id);
            match registry.lock() {
                Ok(mut registry) => registry.update_gateway_guild(guild_id, false),
                Err(_) => {
                    tracing::error!("plugin registry lock poisoned while tracking Gateway Guilds")
                }
            }
            let mut metrics = *gateway_metrics.borrow();
            metrics.guild_count = guilds.len().try_into().unwrap_or(u32::MAX);
            gateway_metrics.send_replace(metrics);
        }
        Event::RoleDelete(role) => {
            let guild = role.guild_id.get();
            let stopped = match registry.lock() {
                Ok(mut registry) => match registry.role_deleted(guild, role.role_id.get()) {
                    Ok(0) => 0,
                    Ok(count) => {
                        tracing::warn!(
                            guild_id = guild,
                            role_id = role.role_id.get(),
                            count,
                            "stopped plugins after their Discord Role was deleted"
                        );
                        count
                    }
                    Err(error) => {
                        tracing::error!(
                            ?error,
                            guild_id = guild,
                            role_id = role.role_id.get(),
                            "plugins were stopped in memory, but disabled state could not be saved"
                        );
                        0
                    }
                },
                Err(_) => {
                    tracing::error!("registry lock poisoned after Discord Role deletion");
                    0
                }
            };
            if stopped > 0 {
                if let Ok(permit) = Arc::clone(command_dispatches).try_acquire_owned() {
                    let registry = Arc::clone(registry);
                    tokio::spawn(async move {
                        let _permit = permit;
                        if let Err(error) =
                            super::discord_api::sync_guild_commands(registry, guild).await
                        {
                            tracing::warn!(
                                ?error,
                                guild_id = guild,
                                "could not synchronize commands after a Plugin Role was deleted"
                            );
                        }
                    });
                } else {
                    tracing::warn!(
                        guild_id = guild,
                        "skipping command sync because dispatch capacity is full"
                    );
                }
            }
        }
        // Permission checks fetch current Roles from REST on each call, so a
        // RoleUpdate needs no cached permission state to invalidate.
        Event::RoleUpdate(_) => {}
        _ => {}
    }

    let event = Arc::new(event);
    let _ = raw_events.send(event.clone());
    let envelope = Arc::new(GatewayEventEnvelope {
        event: event.clone(),
        received_at,
    });
    let _ = events.send(envelope);
    if let Event::InteractionCreate(interaction) = event.as_ref() {
        let kind = interaction.0.kind;
        let manager = management.filter(|manager| manager.handles(&interaction.0));
        let command = matches!(
            kind,
            twilight_model::application::interaction::InteractionType::ApplicationCommand
                | twilight_model::application::interaction::InteractionType::ApplicationCommandAutocomplete
        );
        if command || manager.is_some() {
            match Arc::clone(command_dispatches).try_acquire_owned() {
                Ok(permit) => {
                    let interaction = interaction.0.clone();
                    if let Some(manager) = manager {
                        let manager = Arc::clone(manager);
                        tokio::spawn(async move {
                            let _permit = permit;
                            manager.handle(interaction).await;
                        });
                    } else {
                        let registry = Arc::clone(registry);
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(error) = super::execution::dispatch_gateway_interaction(
                                registry,
                                interaction,
                                received_at,
                            )
                            .await
                            {
                                tracing::warn!(
                                    ?error,
                                    "Discord command interaction was not dispatched"
                                );
                            }
                        });
                    }
                }
                Err(_) => tracing::warn!(
                    "Discord interaction dispatch capacity reached; dropping interaction"
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex},
    };

    use tokio::sync::{Semaphore, broadcast, watch};
    use twilight_gateway::{Event, Intents, Shard, ShardId};

    use super::{SessionState, dispatch_event, update_confirmed_intents};
    use crate::plugin::{
        Catalog, GatewayMetrics, discord_cache::DiscordCache, discord_voice::VoiceHub,
        registry::Registry,
    };

    #[test]
    fn tls_provider_setup_is_safe_when_called_repeatedly() {
        super::configure_tls_provider();
        super::configure_tls_provider();
    }

    #[test]
    fn privileged_intent_is_unavailable_until_gateway_confirms_it() {
        let requested = Intents::GUILDS | Intents::MESSAGE_CONTENT;
        let (sender, receiver) = watch::channel(None);
        assert_eq!(*receiver.borrow(), None);

        update_confirmed_intents(SessionState::Identified, requested, &sender);
        assert!(
            receiver
                .borrow()
                .is_some_and(|intents| intents.contains(Intents::MESSAGE_CONTENT))
        );

        update_confirmed_intents(SessionState::Closed, requested, &sender);
        assert_eq!(*receiver.borrow(), None);
    }

    #[test]
    fn ready_without_message_content_does_not_expose_message_body() {
        let requested = Intents::GUILDS | Intents::GUILD_MESSAGES;
        let (sender, receiver) = watch::channel(None);

        update_confirmed_intents(SessionState::Identified, requested, &sender);
        assert!(
            !receiver
                .borrow()
                .is_some_and(|intents| intents.contains(Intents::MESSAGE_CONTENT))
        );

        update_confirmed_intents(SessionState::Invalidated, requested, &sender);
        assert_eq!(*receiver.borrow(), None);
    }

    #[tokio::test]
    async fn gateway_dispatch_updates_the_shared_cache_before_event_fanout() -> anyhow::Result<()> {
        let intents = Intents::GUILDS | Intents::GUILD_MESSAGES;
        let shard = Shard::new(ShardId::ONE, "cache-order-probe".to_owned(), intents);
        let (intent_updates, confirmed_intents) = watch::channel(None);
        let voice = Arc::new(VoiceHub::new(shard.sender(), confirmed_intents.clone()));
        let registry = Arc::new(Mutex::new(Registry::in_memory(
            crate::runtime::engine()?,
            Catalog::new()?,
        )?));
        let cache = DiscordCache::new(intents);
        let (events, mut received) = broadcast::channel(4);
        let (raw_events, _) = broadcast::channel(4);
        let (metrics, gateway_metrics) = watch::channel(GatewayMetrics::default());
        let event = serde_json::from_value::<
            twilight_model::gateway::payload::incoming::MessageCreate,
        >(serde_json::json!({
            "id": "99",
            "channel_id": "10",
            "guild_id": "7",
            "author": {"id": "20", "username": "author", "discriminator": "0"},
            "content": "arrived before fanout",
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
        let mut guilds = HashSet::new();
        dispatch_event(
            &registry,
            Event::MessageCreate(Box::new(event)),
            &cache,
            &voice,
            intents,
            &intent_updates,
            &metrics,
            &mut guilds,
            &events,
            &raw_events,
            &Arc::new(Semaphore::new(1)),
            None,
        );

        received.recv().await?;
        assert_eq!(cache.message(99).unwrap().content, "arrived before fanout");
        assert!(gateway_metrics.borrow().ready == false);
        Ok(())
    }
}
