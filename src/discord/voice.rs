use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use axum::body::Bytes;
use songbird::{
    ConnectionInfo, Driver,
    events::{CoreEvent, Event as AudioEvent, EventContext, EventData, EventHandler, TrackEvent},
    input::{Input, RawAdapter},
    tracks::{Track, TrackHandle},
};
use std::{
    collections::HashMap,
    io::{self, Read},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use symphonia::core::io::ReadOnlySource;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use twilight_gateway::{Event, MessageSender};
use twilight_model::{
    gateway::payload::{incoming::GuildCreate, outgoing::UpdateVoiceState},
    id::Id,
    voice::VoiceState,
};

#[derive(Clone)]
pub(crate) struct Voice {
    sender: MessageSender,
    bot: u64,
    guilds: Arc<Mutex<HashMap<u64, Guild>>>,
}

#[derive(Default)]
struct Guild {
    users: HashMap<u64, Participant>,
    call: Option<Call>,
}

struct Participant {
    channel: u64,
    name: Option<String>,
}

pub(crate) struct Movement {
    pub guild: u64,
    pub channel: u64,
    pub user: u64,
    pub name: Option<String>,
    pub joined: bool,
}

impl Guild {
    fn update(&mut self, state: &VoiceState) -> Option<Movement> {
        let user = state.user_id.get();
        let previous = self.users.remove(&user);
        if state.member.as_ref().is_some_and(|member| member.user.bot) {
            return None;
        }
        let channel = state.channel_id.map(Id::get);
        let old_channel = previous.as_ref().map(|p| p.channel);
        let name = state
            .member
            .as_ref()
            .map(|m| {
                m.nick
                    .as_ref()
                    .or(m.user.global_name.as_ref())
                    .unwrap_or(&m.user.name)
                    .clone()
            })
            .or_else(|| previous.and_then(|p| p.name));
        if let Some(channel) = channel {
            self.users.insert(
                user,
                Participant {
                    channel,
                    name: name.clone(),
                },
            );
        }
        let active = self.call.as_ref()?.channel;
        let joined = channel == Some(active);
        if joined == (old_channel == Some(active)) {
            return None;
        }
        Some(Movement {
            guild: state.guild_id?.get(),
            channel: active,
            user,
            name,
            joined,
        })
    }

    fn occupied(&self, bot: u64, channel: u64) -> bool {
        self.users
            .iter()
            .any(|(&u, p)| u != bot && p.channel == channel)
    }
}

struct Call {
    channel: u64,
    driver: Driver,
    handshake: watch::Sender<Handshake>,
}

#[derive(Default, Clone)]
struct Handshake {
    session: Option<String>,
    server: Option<(String, String)>,
}

#[derive(Clone)]
pub(crate) struct Session(Arc<Lease>);

struct Lease {
    voice: Voice,
    guild: u64,
    channel: u64,
    handshake: watch::Receiver<Handshake>,
}

impl Voice {
    pub(crate) fn new(sender: MessageSender, bot: u64) -> Self {
        Self {
            sender,
            bot,
            guilds: Default::default(),
        }
    }

    pub(crate) fn bot_id(&self) -> u64 {
        self.bot
    }

    pub(crate) fn channel(&self, guild: u64, user: u64) -> Option<u64> {
        self.guilds
            .lock()
            .unwrap()
            .get(&guild)?
            .users
            .get(&user)
            .map(|p| p.channel)
    }

    fn disconnect(&self, id: u64, guild: &mut Guild) -> Result<()> {
        if let Some(mut call) = guild.call.take() {
            call.driver.stop();
            call.driver.leave();
            self.sender
                .command(&UpdateVoiceState::new(Id::new(id), None, false, false))?;
        }
        Ok(())
    }

    pub(crate) fn event(&self, event: &Event) -> Option<Movement> {
        let mut guilds = self.guilds.lock().unwrap();
        let id = match event {
            Event::Ready(_) => {
                for (id, mut guild) in guilds.drain() {
                    if let Err(e) = self.disconnect(id, &mut guild) {
                        eprintln!("VC退出失敗: {e}");
                    }
                }
                return None;
            }
            Event::GuildCreate(g) => {
                let id = g.id().get();
                let guild = guilds.entry(id).or_default();
                guild.users.clear();
                if let GuildCreate::Available(g) = g.as_ref() {
                    for s in &g.voice_states {
                        guild.update(s);
                    }
                }
                id
            }
            Event::GuildDelete(g) => g.id.get(),
            Event::VoiceStateUpdate(s) => {
                let id = s.guild_id?.get();
                let guild = guilds.entry(id).or_default();
                let user = s.user_id.get();
                let movement = guild.update(s);
                let call = guild.call.as_ref()?;
                if guild.occupied(self.bot, call.channel) {
                    if user != self.bot {
                        return movement;
                    }
                    if s.channel_id.map(Id::get) == Some(call.channel)
                        && !s.session_id.is_empty()
                        && call
                            .handshake
                            .borrow()
                            .session
                            .as_ref()
                            .is_none_or(|prev| prev == &s.session_id)
                    {
                        call.handshake
                            .send_modify(|h| h.session = Some(s.session_id.clone()));
                        return None;
                    }
                }
                id
            }
            Event::VoiceServerUpdate(s) => {
                let id = s.guild_id.get();
                let call = guilds.get(&id)?.call.as_ref()?;
                if let Some(endpoint) = &s.endpoint {
                    let server = (endpoint.clone(), s.token.clone());
                    if call
                        .handshake
                        .borrow()
                        .server
                        .as_ref()
                        .is_none_or(|prev| prev == &server)
                    {
                        call.handshake.send_modify(|h| h.server = Some(server));
                        return None;
                    }
                }
                id
            }
            _ => return None,
        };
        if let Some(guild) = guilds.get_mut(&id)
            && let Err(e) = self.disconnect(id, guild)
        {
            eprintln!("VC退出失敗: {e}");
        }
        if matches!(event, Event::GuildDelete(_)) {
            guilds.remove(&id);
        }
        None
    }

    pub(crate) async fn join(&self, guild: u64, channel: u64) -> Result<Session> {
        let (tx, mut rx) = watch::channel(Handshake::default());
        let session = Session(Arc::new(Lease {
            voice: self.clone(),
            guild,
            channel,
            handshake: rx.clone(),
        }));
        {
            let mut guilds = self.guilds.lock().unwrap();
            let g = guilds.entry(guild).or_default();
            ensure!(g.call.is_none(), "すでにVCに参加中です");
            ensure!(g.occupied(self.bot, channel), "VCに参加者がいません");
            let mut driver = Driver::default();
            driver.add_global_event(
                AudioEvent::Core(CoreEvent::DriverDisconnect),
                Disconnected(Arc::downgrade(&session.0)),
            );
            self.sender.command(&UpdateVoiceState::new(
                Id::new(guild),
                Some(Id::new(channel)),
                true,  // Deafen: the bot never receives voice.
                false, // Keep outgoing speech enabled.
            ))?;
            g.call = Some(Call {
                channel,
                driver,
                handshake: tx,
            });
        }
        let connect = async {
            let h = rx
                .wait_for(|h| h.session.is_some() && h.server.is_some())
                .await?
                .clone();
            let (endpoint, token) = h.server.unwrap();
            let info = ConnectionInfo {
                channel_id: channel.try_into().map(songbird::id::ChannelId)?,
                guild_id: guild.try_into().map(songbird::id::GuildId)?,
                user_id: self.bot.try_into().map(songbird::id::UserId)?,
                endpoint,
                token,
                session_id: h.session.unwrap(),
            };
            let connected = session.with_driver(|d| d.connect(info))?;
            connected.await.context("VCへの接続に失敗しました")
        };
        tokio::select! {
            biased;
            _ = session.closed() => bail!("VCから切断されました"),
            result = timeout(Duration::from_secs(30), connect) => result.context("VC接続タイムアウト")??,
        }
        Ok(session)
    }
}

impl Lease {
    fn leave(&self) -> Result<()> {
        let mut guilds = self.voice.guilds.lock().unwrap();

        // A stale session must never disconnect a newer call in this guild.
        if let Some(g) = guilds.get_mut(&self.guild)
            && g.call
                .as_ref()
                .is_some_and(|c| self.handshake.same_channel(&c.handshake.subscribe()))
        {
            self.voice.disconnect(self.guild, g)?;
        }
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Err(e) = self.leave() {
            eprintln!("VC退出失敗: {e}");
        }
    }
}

impl Session {
    pub(crate) fn channel(&self) -> u64 {
        self.0.channel
    }
    pub(crate) fn leave(&self) -> Result<()> {
        self.0.leave()
    }

    pub(crate) async fn closed(&self) {
        let mut rx = self.0.handshake.clone();
        while rx.changed().await.is_ok() {}
    }

    fn with_driver<T>(&self, f: impl FnOnce(&mut Driver) -> T) -> Result<T> {
        let mut guilds = self.0.voice.guilds.lock().unwrap();
        self.0
            .handshake
            .has_changed()
            .context("VCから切断されました")?;
        let call = guilds
            .get_mut(&self.0.guild)
            .unwrap()
            .call
            .as_mut()
            .unwrap();
        Ok(f(&mut call.driver))
    }

    // Return as soon as the tail is in the bounded mixer queue. The caller
    // can now request the next utterance without starting a second track.
    pub(crate) async fn play(&self, mut audio: crate::services::Playback) -> Result<Playing> {
        let (input, feed) = playback(&mut audio.pcm).await?;
        let mut track = Track::new(input);
        let (tx, rx) = mpsc::unbounded_channel();
        for event in [TrackEvent::Error, TrackEvent::End] {
            track.events.add_event(
                EventData::new(AudioEvent::Track(event), Finished(tx.clone(), event)),
                Duration::ZERO,
            );
        }
        drop(tx);
        let mut playing = Playing {
            handle: self.with_driver(|d| d.play_only(track))?,
            events: rx,
        };
        tokio::select! {
            biased;
            _ = self.closed() => bail!("VCから切断されました"),
            result = timeout(crate::wav::PLAYBACK_LIMIT, feed) => result.context("音声受信タイムアウト")??,
            _ = playing.events.recv() => bail!("音声の受信中に再生が終了しました"),
        }
        Ok(playing)
    }
}

// The mixer is shared between guilds. Never block it on network I/O.
struct Pcm {
    current: Bytes,
    queue: mpsc::Receiver<Bytes>,
}

impl Read for Pcm {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.current.is_empty() {
            self.current = match self.queue.try_recv() {
                Ok(data) => data,
                Err(mpsc::error::TryRecvError::Disconnected) => return Ok(0),
                // Brief silence on underrun. Raw PCM has no fixed end position,
                // so this never shortens the rest of the utterance.
                Err(mpsc::error::TryRecvError::Empty) => Bytes::from_static(&[0; 960]),
            };
        }
        let len = buf.len().min(self.current.len());
        buf[..len].copy_from_slice(&self.current.split_to(len));
        Ok(len)
    }
}

fn float_pcm(pcm: Bytes) -> Bytes {
    let mut result = Vec::with_capacity(pcm.len() * 2);
    for &sample in pcm.as_chunks::<2>().0 {
        let value = i16::from_be_bytes(sample) as f32 / 32768.0;
        result.extend_from_slice(&value.to_le_bytes());
    }
    result.into()
}

pub(crate) async fn playback(
    pcm: &mut crate::wav::PcmStream,
) -> Result<(Input, impl Future<Output = Result<()>>)> {
    // Start with one packet. Bound lookahead to 320 ms even on a fast connection.
    let (tx, queue) = mpsc::channel(16);
    let current = float_pcm(pcm.next().await?.context("音声が空です")?);
    let source = ReadOnlySource::new(Pcm { current, queue });
    let input = RawAdapter::new(source, crate::wav::RATE, 2).into();
    let feed = async move {
        while let Some(chunk) = pcm.next().await? {
            timeout(Duration::from_secs(10), tx.send(float_pcm(chunk)))
                .await
                .context("音声の再生が停止しました")?
                .context("音声再生を終了しました")?;
        }
        Ok(())
    };
    Ok((input, feed))
}

pub(crate) struct Playing {
    handle: TrackHandle,
    events: mpsc::UnboundedReceiver<TrackEvent>,
}

impl Playing {
    pub(crate) async fn finish(mut self) -> Result<()> {
        let event = timeout(Duration::from_secs(10), self.events.recv())
            .await
            .context("音声再生タイムアウト")?;
        ensure!(
            matches!(event, Some(TrackEvent::End)),
            "音声再生に失敗しました"
        );
        Ok(())
    }
}
impl Drop for Playing {
    fn drop(&mut self) {
        let _ = self.handle.stop();
    }
}

struct Disconnected(Weak<Lease>);
#[async_trait]
impl EventHandler for Disconnected {
    async fn act(&self, _: &EventContext<'_>) -> Option<AudioEvent> {
        if let Some(lease) = self.0.upgrade()
            && let Err(e) = lease.leave()
        {
            eprintln!("VC退出失敗: {e}");
        }
        None
    }
}

struct Finished(mpsc::UnboundedSender<TrackEvent>, TrackEvent);
#[async_trait]
impl EventHandler for Finished {
    async fn act(&self, _: &EventContext<'_>) -> Option<AudioEvent> {
        let _ = self.0.send(self.1);
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twilight_gateway::{Intents, Shard, ShardId};

    #[tokio::test]
    async fn announce_only_members_crossing_the_active_channel_boundary() {
        use serde_json::json;
        let shard = Shard::new(ShardId::ONE, "test".into(), Intents::GUILD_VOICE_STATES);
        let voice = Voice::new(shard.sender(), 1);
        let state = |user: u64, channel: Option<u64>, bot: bool, member: bool| {
            let mut data = json!({"guild_id":"2","channel_id":channel.map(|c|c.to_string()),"user_id":user.to_string(),
                "deaf":false,"mute":false,"self_deaf":false,"self_mute":false,"self_video":false,
                "session_id":"test","suppress":false});
            if member {
                data["member"] = json!({"user":{"id":user.to_string(),"username":"name","bot":bot,"discriminator":"0"},
                    "nick":"太郎","roles":[],"flags":0,"deaf":false,"mute":false,"joined_at":"2026-01-01T00:00:00.000000+00:00"});
            }
            Event::VoiceStateUpdate(serde_json::from_value(data).unwrap())
        };
        assert!(voice.event(&state(3, Some(4), false, true)).is_none());
        let mut pending = std::pin::pin!(voice.join(2, 4));
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(pending.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        assert!(voice.event(&state(9, Some(4), true, true)).is_none());
        assert!(voice.event(&state(5, Some(8), false, true)).is_none());
        let joined = voice.event(&state(5, Some(4), false, true)).unwrap();
        assert!(joined.joined && joined.name.as_deref() == Some("太郎"));
        assert!(voice.event(&state(5, Some(4), false, false)).is_none());
        let left = voice.event(&state(5, None, false, false)).unwrap();
        assert!(!left.joined && left.name.as_deref() == Some("太郎"));
        assert!(voice.event(&state(3, None, false, false)).is_none());
        assert!(voice.guilds.lock().unwrap()[&2].call.is_none());
    }

    #[tokio::test]
    async fn cancelled_join_releases_only_its_own_call() {
        let shard = Shard::new(ShardId::ONE, "test".into(), Intents::GUILD_VOICE_STATES);
        let voice = Voice::new(shard.sender(), 1);
        voice
            .guilds
            .lock()
            .unwrap()
            .entry(2)
            .or_default()
            .users
            .insert(
                3,
                Participant {
                    channel: 4,
                    name: None,
                },
            );
        {
            let mut pending = std::pin::pin!(voice.join(2, 4));
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(pending.as_mut().poll(cx)))
                    .await
                    .is_pending()
            );
            assert!(voice.join(2, 4).await.is_err());
            assert!(voice.guilds.lock().unwrap()[&2].call.is_some());
        }
        assert!(voice.guilds.lock().unwrap()[&2].call.is_none());
    }
}
