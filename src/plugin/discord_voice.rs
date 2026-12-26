use std::collections::HashMap;
use std::io::{
    Error as IoError, ErrorKind as IoErrorKind, Read, Result as IoResult, Seek, SeekFrom,
};
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use songbird::driver::{DecodeConfig, DecodeMode};
use songbird::events::{CoreEvent, Event as SongbirdEvent, EventContext, EventHandler, TrackEvent};
use songbird::input::{RawAdapter, core::io::MediaSource};
use songbird::{Config, ConnectionInfo, Driver};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use twilight_gateway::{Event as GatewayEvent, MessageSender};
use twilight_model::gateway::Intents;
use twilight_model::gateway::payload::{incoming::GuildCreate, outgoing::UpdateVoiceState};
use twilight_model::id::{
    Id,
    marker::{ChannelMarker, GuildMarker},
};

use super::execution::wit::nelfie::api::discord_types::{
    CallError, DiscordError, VoiceState as ApiVoiceState,
};
use super::{Access, InstanceId};

pub(crate) const PCM_FRAME_SAMPLES: usize = 1_920;
const PCM_CHANNEL_CAPACITY: usize = 2;
const RECEIVE_CHANNEL_CAPACITY: usize = 64;
const VOICE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct VoiceOwner {
    pub instance: InstanceId,
    pub activation: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct VoiceConnectionInfo {
    pub id: String,
    pub channel: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct VoiceAudioFrame {
    pub speaker: u64,
    pub samples: Vec<i16>,
}

pub(crate) struct VoiceSendPipe {
    sender: Option<mpsc::Sender<Vec<f32>>>,
    finish: Option<Box<dyn FnOnce(bool) + Send>>,
}

impl VoiceSendPipe {
    pub(crate) fn new(
        sender: mpsc::Sender<Vec<f32>>,
        finish: impl FnOnce(bool) + Send + 'static,
    ) -> Self {
        Self {
            sender: Some(sender),
            finish: Some(Box::new(finish)),
        }
    }

    pub(crate) fn sender(&self) -> &mpsc::Sender<Vec<f32>> {
        self.sender.as_ref().expect("active voice send pipe")
    }

    pub(crate) fn finish(mut self, completed: bool) {
        self.sender.take();
        if let Some(finish) = self.finish.take() {
            finish(completed);
        }
    }
}

impl Drop for VoiceSendPipe {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(finish) = self.finish.take() {
            finish(false);
        }
    }
}

pub(crate) struct VoiceAudioReceive {
    pub receiver: mpsc::Receiver<Result<VoiceAudioFrame, CallError>>,
    pub completed: oneshot::Receiver<Result<(), CallError>>,
    pub cancel: CancellationToken,
}

pub(crate) trait VoiceBackend: Send + Sync {
    fn state_get(&self, guild: u64, user: u64) -> Result<ApiVoiceState, DiscordError>;
    fn state_list(&self, _guild: u64, _channel: u64) -> Result<Vec<ApiVoiceState>, DiscordError> {
        Err(DiscordError::Call(CallError::Unavailable))
    }

    fn join<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        owner: VoiceOwner,
        access: Access,
        session_access: Access,
    ) -> BoxFuture<'a, Result<VoiceConnectionInfo, DiscordError>>;

    fn leave<'a>(
        &'a self,
        id: &'a str,
        owner: &'a VoiceOwner,
    ) -> BoxFuture<'a, Result<(), DiscordError>>;

    fn channel(&self, id: &str, owner: &VoiceOwner) -> Result<u64, DiscordError>;

    fn audio_send_start(&self, id: &str, owner: &VoiceOwner)
    -> Result<VoiceSendPipe, DiscordError>;

    fn audio_receive_start(
        &self,
        id: &str,
        owner: &VoiceOwner,
    ) -> Result<VoiceAudioReceive, DiscordError>;
}

#[derive(Clone)]
pub(crate) struct VoiceHub {
    gateway: MessageSender,
    confirmed_intents: watch::Receiver<Option<Intents>>,
    next_id: Arc<AtomicU64>,
    state: Arc<Mutex<VoiceHubState>>,
}

#[derive(Default)]
struct VoiceHubState {
    bot_id: Option<u64>,
    voice_states: HashMap<(u64, u64), ApiVoiceState>,
    joins: HashMap<u64, Arc<PendingJoin>>,
    active_by_guild: HashMap<u64, u64>,
    sessions: HashMap<u64, Arc<VoiceSession>>,
}

struct PendingJoin {
    channel: u64,
    bot_id: u64,
    updates: watch::Sender<JoinUpdate>,
}

struct PendingJoinGuard {
    hub: VoiceHub,
    guild: u64,
    pending: Arc<PendingJoin>,
    requested: bool,
    armed: bool,
}

impl PendingJoinGuard {
    fn new(hub: &VoiceHub, guild: u64, pending: Arc<PendingJoin>) -> Self {
        Self {
            hub: hub.clone(),
            guild,
            pending,
            requested: false,
            armed: true,
        }
    }

    fn mark_requested(&mut self) {
        self.requested = true;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingJoinGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Ok(mut state) = self.hub.state.lock() else {
            return;
        };
        if state
            .joins
            .get(&self.guild)
            .is_some_and(|current| Arc::ptr_eq(current, &self.pending))
        {
            state.joins.remove(&self.guild);
            if self.requested {
                let _ = self.hub.disconnect_gateway(self.guild);
            }
        }
    }
}

#[derive(Clone, Default)]
struct JoinUpdate {
    session_id: Option<String>,
    endpoint: Option<String>,
    token: Option<String>,
    error: Option<CallError>,
}

impl PendingJoin {
    fn new(channel: u64, bot_id: u64) -> Arc<Self> {
        let (updates, _) = watch::channel(JoinUpdate::default());
        Arc::new(Self {
            channel,
            bot_id,
            updates,
        })
    }

    fn state_update(&self, channel: Option<u64>, session_id: &str) {
        self.updates.send_modify(|update| {
            if update.error.is_some() {
                return;
            }
            if channel != Some(self.channel) || session_id.is_empty() {
                update.error = Some(CallError::Unavailable);
            } else if update
                .session_id
                .as_ref()
                .is_some_and(|current| current != session_id)
            {
                update.error = Some(CallError::Unavailable);
            } else {
                update.session_id = Some(session_id.to_owned());
            }
        });
    }

    fn server_update(&self, endpoint: Option<&str>, token: &str) {
        self.updates.send_modify(|update| {
            if update.error.is_some() || update.endpoint.is_some() {
                return;
            }
            match endpoint.filter(|endpoint| !endpoint.is_empty()) {
                Some(endpoint) if !token.is_empty() => {
                    update.endpoint = Some(endpoint.to_owned());
                    update.token = Some(token.to_owned());
                }
                _ => update.error = Some(CallError::Unavailable),
            }
        });
    }

    fn fail(&self, error: CallError) {
        self.updates
            .send_modify(|update| update.error = Some(error));
    }

    async fn connection_info(&self) -> Result<(String, String, String), CallError> {
        let mut updates = self.updates.subscribe();
        loop {
            let update = updates.borrow_and_update().clone();
            if let Some(error) = update.error {
                return Err(error);
            }
            if let (Some(session_id), Some(endpoint), Some(token)) =
                (update.session_id, update.endpoint, update.token)
            {
                return Ok((session_id, endpoint, token));
            }
            updates
                .changed()
                .await
                .map_err(|_| CallError::Unavailable)?;
        }
    }
}

struct VoiceSession {
    id: u64,
    guild: u64,
    channel: u64,
    owner: VoiceOwner,
    driver: Mutex<Driver>,
    closed: CancellationToken,
    sending: AtomicBool,
    receiving: AtomicBool,
    received: broadcast::Sender<VoiceAudioFrame>,
}

impl VoiceSession {
    fn close(&self) {
        self.closed.cancel();
        if let Ok(mut driver) = self.driver.lock() {
            driver.stop();
            driver.leave();
        }
    }
}

impl VoiceHub {
    pub(crate) fn new(
        gateway: MessageSender,
        confirmed_intents: watch::Receiver<Option<Intents>>,
    ) -> Self {
        Self {
            gateway,
            confirmed_intents,
            next_id: Arc::new(AtomicU64::new(1)),
            state: Arc::new(Mutex::new(VoiceHubState::default())),
        }
    }

    pub(crate) fn connected_guild_count(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.active_by_guild.len())
            .unwrap_or_default()
    }

    pub(crate) fn handle_event(&self, event: &GatewayEvent) {
        let mut close = Vec::new();
        let Ok(mut state) = self.state.lock() else {
            return;
        };

        match event {
            GatewayEvent::Ready(ready) => state.bot_id = Some(ready.user.id.get()),
            GatewayEvent::GuildCreate(guild) => match guild.as_ref() {
                GuildCreate::Available(guild) => {
                    let guild_id = guild.id.get();
                    state.voice_states.retain(|(id, _), _| *id != guild_id);
                    ingest_initial_states(&mut state, guild);
                }
                GuildCreate::Unavailable(guild) => {
                    let guild_id = guild.id.get();
                    state.voice_states.retain(|(id, _), _| *id != guild_id);
                }
            },
            GatewayEvent::GuildDelete(guild) => {
                let guild_id = guild.id.get();
                state
                    .voice_states
                    .retain(|(guild, _), _| *guild != guild_id);
                if let Some(join) = state.joins.remove(&guild_id) {
                    join.fail(CallError::Unavailable);
                }
                if let Some(id) = state.active_by_guild.remove(&guild_id)
                    && let Some(session) = state.sessions.remove(&id)
                {
                    close.push(session);
                }
            }
            GatewayEvent::VoiceStateUpdate(update) => {
                let voice = &update.0;
                let Some(guild) = voice.guild_id.map(|guild| guild.get()) else {
                    return;
                };
                let user = voice.user_id.get();
                let channel = voice.channel_id.map(|channel| channel.get());
                tracing::debug!(guild, user, ?channel, "received Gateway voice state update");
                if let Some(channel) = channel {
                    state.voice_states.insert(
                        (guild, user),
                        ApiVoiceState {
                            user,
                            channel: Some(channel),
                            muted: voice.mute || voice.self_mute,
                            deafened: voice.deaf || voice.self_deaf,
                        },
                    );
                } else {
                    state.voice_states.remove(&(guild, user));
                }

                if let Some(join) = state.joins.get(&guild)
                    && user == join.bot_id
                {
                    join.state_update(channel, &voice.session_id);
                }

                if state.bot_id == Some(user)
                    && let Some(id) = state.active_by_guild.get(&guild).copied()
                    && let Some(session) = state.sessions.get(&id)
                    && channel != Some(session.channel)
                {
                    if let Some(session) = state.sessions.remove(&id) {
                        state.active_by_guild.remove(&guild);
                        close.push(session);
                    }
                }
            }
            GatewayEvent::VoiceServerUpdate(update) => {
                if let Some(join) = state.joins.get(&update.guild_id.get()) {
                    join.server_update(update.endpoint.as_deref(), &update.token);
                }
            }
            _ => {}
        }
        drop(state);
        for session in close {
            session.close();
        }
    }

    pub(crate) fn shutdown(&self) {
        let (joins, sessions) = match self.state.lock() {
            Ok(mut state) => {
                let joins = std::mem::take(&mut state.joins);
                let sessions = std::mem::take(&mut state.sessions)
                    .into_values()
                    .collect::<Vec<_>>();
                state.active_by_guild.clear();
                (joins, sessions)
            }
            Err(_) => return,
        };
        for join in joins.values() {
            join.fail(CallError::Cancelled);
        }
        for guild in joins.keys() {
            let _ = self.disconnect_gateway(*guild);
        }
        for session in sessions {
            session.close();
            let _ = self.gateway.command(&UpdateVoiceState::new(
                Id::<GuildMarker>::new(session.guild),
                None::<Id<ChannelMarker>>,
                false,
                false,
            ));
        }
    }

    fn has_voice_intent(&self) -> bool {
        self.confirmed_intents
            .borrow()
            .is_some_and(|intents| intents.contains(Intents::GUILD_VOICE_STATES))
    }

    fn session(&self, id: &str, owner: &VoiceOwner) -> Result<Arc<VoiceSession>, DiscordError> {
        let id = parse_connection_id(id)?;
        let state = self
            .state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        let session = state
            .sessions
            .get(&id)
            .filter(|session| &session.owner == owner)
            .cloned()
            .ok_or(DiscordError::Call(CallError::NotFound))?;
        Ok(session)
    }

    fn take_session(&self, id: u64) -> Option<Arc<VoiceSession>> {
        let mut state = self.state.lock().ok()?;
        let session = state.sessions.remove(&id)?;
        state.active_by_guild.remove(&session.guild);
        Some(session)
    }

    fn disconnect_gateway(&self, guild: u64) -> Result<(), DiscordError> {
        self.gateway
            .command(&UpdateVoiceState::new(
                Id::<GuildMarker>::new(guild),
                None::<Id<ChannelMarker>>,
                false,
                false,
            ))
            .map_err(|_| DiscordError::Call(CallError::Unavailable))
    }

    async fn join_voice(
        &self,
        guild: u64,
        channel: u64,
        owner: VoiceOwner,
        access: Access,
        session_access: Access,
    ) -> Result<VoiceConnectionInfo, DiscordError> {
        if guild == 0 || channel == 0 {
            return Err(DiscordError::Call(CallError::InvalidArgument));
        }
        if !self.has_voice_intent() {
            return Err(DiscordError::Call(CallError::Unavailable));
        }
        let (bot_id, pending) = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            if state.joins.contains_key(&guild) || state.active_by_guild.contains_key(&guild) {
                return Err(DiscordError::Call(CallError::Busy));
            }
            let bot_id = state
                .bot_id
                .ok_or(DiscordError::Call(CallError::Unavailable))?;
            let pending = PendingJoin::new(channel, bot_id);
            state.joins.insert(guild, Arc::clone(&pending));
            (bot_id, pending)
        };
        let mut pending_guard = PendingJoinGuard::new(self, guild, Arc::clone(&pending));

        let command = UpdateVoiceState::new(
            Id::<GuildMarker>::new(guild),
            Some(Id::<ChannelMarker>::new(channel)),
            false,
            false,
        );
        if self.gateway.command(&command).is_err() {
            return Err(DiscordError::Call(CallError::Unavailable));
        }
        pending_guard.mark_requested();

        let deadline = tokio::time::Instant::now() + VOICE_TIMEOUT;
        let connection = tokio::select! {
            biased;
            _ = access.cancelled() => Err(CallError::Cancelled),
            result = tokio::time::timeout_at(deadline, pending.connection_info()) => {
                result.unwrap_or(Err(CallError::Timeout))
            }
        };
        let (session_id, endpoint, token) = connection.map_err(DiscordError::Call)?;

        let driver_config =
            Config::default().decode_mode(DecodeMode::Decode(DecodeConfig::default()));
        let mut driver = Driver::new(driver_config);
        let (received, _) = broadcast::channel(RECEIVE_CHANNEL_CAPACITY);
        let handler = VoiceEventHandler::new(received.clone());
        for event in [
            CoreEvent::SpeakingStateUpdate,
            CoreEvent::ClientDisconnect,
            CoreEvent::VoiceTick,
        ] {
            driver.add_global_event(SongbirdEvent::Core(event), handler.clone());
        }
        driver.add_global_event(SongbirdEvent::Track(TrackEvent::Error), handler.clone());
        let info = ConnectionInfo {
            channel_id: songbird::id::ChannelId(nonzero_id(channel)?),
            endpoint,
            guild_id: songbird::id::GuildId(nonzero_id(guild)?),
            session_id,
            token,
            user_id: songbird::id::UserId(nonzero_id(bot_id)?),
        };
        let connection = tokio::select! {
            biased;
            _ = access.cancelled() => Err(CallError::Cancelled),
            result = tokio::time::timeout_at(deadline, driver.connect(info)) => {
                match result {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(_)) => Err(CallError::Unavailable),
                    Err(_) => Err(CallError::Timeout),
                }
            }
        };
        connection.map_err(DiscordError::Call)?;

        let id = self
            .next_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                current.checked_add(1)
            })
            .map_err(|_| DiscordError::Call(CallError::LimitExceeded))?;
        let session = Arc::new(VoiceSession {
            id,
            guild,
            channel,
            owner,
            driver: Mutex::new(driver),
            closed: CancellationToken::new(),
            sending: AtomicBool::new(false),
            receiving: AtomicBool::new(false),
            received,
        });
        {
            let mut state = self
                .state
                .lock()
                .map_err(|_| DiscordError::Call(CallError::Internal))?;
            let pending_is_current = state
                .joins
                .get(&guild)
                .is_some_and(|current| Arc::ptr_eq(current, &pending));
            let bot_is_still_in_channel = state
                .voice_states
                .get(&(guild, bot_id))
                .is_some_and(|voice| voice.channel == Some(channel));
            if !pending_is_current || !bot_is_still_in_channel {
                session.close();
                return Err(DiscordError::Call(CallError::Cancelled));
            }
            state.joins.remove(&guild);
            state.active_by_guild.insert(guild, id);
            state.sessions.insert(id, Arc::clone(&session));
        }
        pending_guard.disarm();

        let hub = self.clone();
        let session_id = id.to_string();
        tokio::spawn(async move {
            session_access.cancelled().await;
            hub.leave_internal(&session_id);
        });

        Ok(VoiceConnectionInfo {
            id: id.to_string(),
            channel,
        })
    }

    fn leave_internal(&self, id: &str) {
        let Ok(id) = parse_connection_id(id) else {
            return;
        };
        if let Some(session) = self.take_session(id) {
            session.close();
            let _ = self.disconnect_gateway(session.guild);
        }
    }
}

impl VoiceBackend for VoiceHub {
    fn state_get(&self, guild: u64, user: u64) -> Result<ApiVoiceState, DiscordError> {
        if user == 0 {
            return Err(DiscordError::Call(CallError::InvalidArgument));
        }
        if !self.has_voice_intent() {
            return Err(DiscordError::Call(CallError::Unavailable));
        }
        let state = self
            .state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?;
        if let Some(voice) = state.voice_states.get(&(guild, user)) {
            return Ok(voice.clone());
        }
        let known_in_other_guild = state
            .voice_states
            .keys()
            .any(|(state_guild, state_user)| *state_user == user && *state_guild != guild);
        tracing::warn!(
            guild,
            user,
            known_in_other_guild,
            cached_states = state.voice_states.len(),
            "requested Voice State is missing from the Core cache"
        );
        Err(DiscordError::Call(CallError::NotFound))
    }

    fn state_list(&self, guild: u64, channel: u64) -> Result<Vec<ApiVoiceState>, DiscordError> {
        if !self.has_voice_intent() {
            return Err(DiscordError::Call(CallError::Unavailable));
        }
        let states = self
            .state
            .lock()
            .map_err(|_| DiscordError::Call(CallError::Internal))?
            .voice_states
            .iter()
            .filter(|((state_guild, _), state)| {
                *state_guild == guild && state.channel == Some(channel)
            })
            .map(|(_, state)| state.clone())
            .collect::<Vec<_>>();
        if states.len() > 1000 {
            return Err(DiscordError::Call(CallError::LimitExceeded));
        }
        Ok(states)
    }

    fn join<'a>(
        &'a self,
        guild: u64,
        channel: u64,
        owner: VoiceOwner,
        access: Access,
        session_access: Access,
    ) -> BoxFuture<'a, Result<VoiceConnectionInfo, DiscordError>> {
        Box::pin(self.join_voice(guild, channel, owner, access, session_access))
    }

    fn leave<'a>(
        &'a self,
        id: &'a str,
        owner: &'a VoiceOwner,
    ) -> BoxFuture<'a, Result<(), DiscordError>> {
        Box::pin(async move {
            let session = self.session(id, owner)?;
            let Some(session) = self.take_session(session.id) else {
                return Err(DiscordError::Call(CallError::NotFound));
            };
            session.close();
            self.disconnect_gateway(session.guild)
        })
    }

    fn channel(&self, id: &str, owner: &VoiceOwner) -> Result<u64, DiscordError> {
        Ok(self.session(id, owner)?.channel)
    }

    fn audio_send_start(
        &self,
        id: &str,
        owner: &VoiceOwner,
    ) -> Result<VoiceSendPipe, DiscordError> {
        let session = self.session(id, owner)?;
        session
            .sending
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| DiscordError::Call(CallError::Busy))?;
        let (sender, receiver) = mpsc::channel(PCM_CHANNEL_CAPACITY);
        let input = RawAdapter::new(PcmSource::new(receiver), 48_000, 2);
        match session.driver.lock() {
            Ok(mut driver) => {
                driver.play_only_input(input.into());
            }
            Err(_) => {
                session.sending.store(false, Ordering::Release);
                return Err(DiscordError::Call(CallError::Internal));
            }
        }

        let session = Arc::downgrade(&session);
        Ok(VoiceSendPipe::new(sender, move |completed| {
            if let Some(session) = session.upgrade() {
                if !completed && let Ok(mut driver) = session.driver.lock() {
                    driver.stop();
                }
                session.sending.store(false, Ordering::Release);
            }
        }))
    }

    fn audio_receive_start(
        &self,
        id: &str,
        owner: &VoiceOwner,
    ) -> Result<VoiceAudioReceive, DiscordError> {
        let session = self.session(id, owner)?;
        session
            .receiving
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| DiscordError::Call(CallError::Busy))?;
        let mut received = session.received.subscribe();
        let closed = session.closed.clone();
        let session = Arc::downgrade(&session);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        let (sender, receiver) = mpsc::channel(RECEIVE_CHANNEL_CAPACITY);
        let (completed_sender, completed) = oneshot::channel();
        tokio::spawn(async move {
            let result = loop {
                tokio::select! {
                    biased;
                    _ = worker_cancel.cancelled() => break Err(CallError::Cancelled),
                    _ = closed.cancelled() => break Err(CallError::Cancelled),
                    item = received.recv() => match item {
                        Ok(frame) => {
                            if sender.send(Ok(frame)).await.is_err() {
                                break Err(CallError::Cancelled);
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let _ = sender.send(Err(CallError::LimitExceeded)).await;
                            break Err(CallError::LimitExceeded);
                        }
                        Err(broadcast::error::RecvError::Closed) => break Err(CallError::Unavailable),
                    }
                }
            };
            if let Some(session) = session.upgrade() {
                session.receiving.store(false, Ordering::Release);
            }
            let _ = completed_sender.send(result);
        });
        Ok(VoiceAudioReceive {
            receiver,
            completed,
            cancel,
        })
    }
}

fn ingest_initial_states(state: &mut VoiceHubState, guild: &twilight_model::guild::Guild) {
    let guild_id = guild.id.get();
    for voice in &guild.voice_states {
        let Some(channel) = voice.channel_id.map(|channel| channel.get()) else {
            continue;
        };
        let user = voice.user_id.get();
        state.voice_states.insert(
            (guild_id, user),
            ApiVoiceState {
                user,
                channel: Some(channel),
                muted: voice.mute || voice.self_mute,
                deafened: voice.deaf || voice.self_deaf,
            },
        );
    }
}

fn parse_connection_id(id: &str) -> Result<u64, DiscordError> {
    match id.parse::<u64>() {
        Ok(value) if value != 0 && value.to_string() == id => Ok(value),
        _ => Err(DiscordError::Call(CallError::InvalidArgument)),
    }
}

fn nonzero_id(value: u64) -> Result<NonZeroU64, DiscordError> {
    NonZeroU64::new(value).ok_or(DiscordError::Call(CallError::InvalidArgument))
}

#[derive(Clone)]
struct VoiceEventHandler {
    ssrc_users: Arc<Mutex<HashMap<u32, u64>>>,
    received: broadcast::Sender<VoiceAudioFrame>,
}

impl VoiceEventHandler {
    fn new(received: broadcast::Sender<VoiceAudioFrame>) -> Self {
        Self {
            ssrc_users: Arc::new(Mutex::new(HashMap::new())),
            received,
        }
    }
}

#[async_trait]
impl EventHandler for VoiceEventHandler {
    async fn act(&self, context: &EventContext<'_>) -> Option<SongbirdEvent> {
        match context {
            EventContext::Track(tracks) => {
                for (state, _) in *tracks {
                    if let songbird::tracks::PlayMode::Errored(error) = &state.playing {
                        tracing::error!(
                            error = ?error,
                            ready = ?state.ready,
                            position = ?state.position,
                            "Songbird voice audio track failed"
                        );
                    }
                }
            }
            EventContext::SpeakingStateUpdate(speaking) => {
                if let Some(user) = speaking.user_id
                    && let Ok(mut users) = self.ssrc_users.lock()
                {
                    users.insert(speaking.ssrc, user.0);
                }
            }
            EventContext::ClientDisconnect(disconnect) => {
                if let Ok(mut users) = self.ssrc_users.lock() {
                    let user = disconnect.user_id;
                    users.retain(|_, mapped| *mapped != user.0);
                }
            }
            EventContext::VoiceTick(tick) => {
                let users = match self.ssrc_users.lock() {
                    Ok(users) => users.clone(),
                    Err(_) => return None,
                };
                for (ssrc, data) in &tick.speaking {
                    let (Some(speaker), Some(samples)) =
                        (users.get(ssrc), data.decoded_voice.as_ref())
                    else {
                        continue;
                    };
                    let _ = self.received.send(VoiceAudioFrame {
                        speaker: *speaker,
                        samples: samples.clone(),
                    });
                }
            }
            _ => {}
        }
        None
    }
}

struct PcmSource {
    receiver: Mutex<mpsc::Receiver<Vec<f32>>>,
    bytes: Vec<u8>,
    offset: usize,
}

impl PcmSource {
    fn new(receiver: mpsc::Receiver<Vec<f32>>) -> Self {
        Self {
            receiver: Mutex::new(receiver),
            bytes: Vec::new(),
            offset: 0,
        }
    }
}

impl Read for PcmSource {
    fn read(&mut self, destination: &mut [u8]) -> IoResult<usize> {
        if destination.is_empty() {
            return Ok(0);
        }
        while self.offset == self.bytes.len() {
            let frame = self
                .receiver
                .lock()
                .map_err(|_| IoError::other("voice audio receiver poisoned"))?
                .blocking_recv();
            let Some(frame) = frame else {
                return Ok(0);
            };
            self.bytes.clear();
            self.bytes.reserve(frame.len() * 4);
            for sample in frame {
                self.bytes.extend_from_slice(&sample.to_le_bytes());
            }
            self.offset = 0;
        }
        let length = destination.len().min(self.bytes.len() - self.offset);
        destination[..length].copy_from_slice(&self.bytes[self.offset..self.offset + length]);
        self.offset += length;
        Ok(length)
    }
}

impl Seek for PcmSource {
    fn seek(&mut self, _: SeekFrom) -> IoResult<u64> {
        Err(IoErrorKind::Unsupported.into())
    }
}

impl MediaSource for PcmSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}
