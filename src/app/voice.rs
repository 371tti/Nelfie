// Each live session pins the declaring command, installation revision and text channel.
// Messages are processed in order. No queued text survives a disconnect or an edit.
use super::{Actor, App, Destination, Input, Invocation, Output, Reply, UserError};
use crate::discord::voice::{Playing, Session, Voice};
use crate::{discord::notice, runtime::VoiceAction};
use anyhow::{Context, Result, ensure};
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::{mpsc, oneshot};
use twilight_gateway::Event;
use twilight_model::channel::{Message, message::MessageType};

pub(super) struct Hub {
    transport: Voice,
    sessions: Mutex<HashMap<u64, Subscription>>,
}

struct Subscription {
    plugin: String,
    channel: u64,
    session: Session,
    sender: mpsc::Sender<(u64, String)>,
    announcements: bool,
    replies: bool,
    leave: Option<oneshot::Sender<u64>>,
}

impl Subscription {
    fn enqueue(&self, guild: u64, user: u64, text: String) {
        if self.leave.is_some() && self.sender.try_send((user, text)).is_err() {
            eprintln!("Guild {guild} の読み上げキューが満杯または終了済みです");
        }
    }
}

fn message_text(message: &Message, announcements: bool) -> Option<String> {
    if message.author.bot || message.webhook_id.is_some() {
        return None;
    }
    match message.kind {
        MessageType::Regular | MessageType::Reply => {
            return (!message.content.trim().is_empty()).then(|| message.content.clone());
        }
        _ if !announcements => return None,
        _ => {}
    }
    let who = message
        .member
        .as_ref()
        .and_then(|m| m.nick.as_ref())
        .or(message.author.global_name.as_ref())
        .unwrap_or(&message.author.name);
    let action = match message.kind {
        MessageType::UserJoin => "サーバーに参加しました",
        MessageType::ChannelMessagePinned => "メッセージをピン留めしました",
        MessageType::ThreadCreated => "スレッドを作成しました",
        MessageType::GuildBoost
        | MessageType::GuildBoostTier1
        | MessageType::GuildBoostTier2
        | MessageType::GuildBoostTier3 => "サーバーをブーストしました",
        _ => return None,
    };
    Some(format!("{who}さんが{action}。"))
}

impl App {
    pub(crate) fn enable_voice(&self, transport: Voice) {
        self.0
            .voice
            .set(Hub {
                transport,
                sessions: Default::default(),
            })
            .ok()
            .expect("single Discord gateway");
    }

    pub(crate) fn voice_event(&self, event: &Event) {
        let Some(hub) = self.0.voice.get() else {
            return;
        };
        if let Some(id) = event.guild_id()
            && !self.manages(id.get())
        {
            return;
        }
        if let Event::MessageCreate(message) = event {
            if let Some(guild) = message.guild_id.map(|v| v.get())
                && let Some(sub) = hub.sessions.lock().unwrap().get(&guild)
                && sub.channel == message.channel_id.get()
                && let Some(text) = message_text(message, sub.announcements)
            {
                sub.enqueue(guild, message.author.id.get(), text);
            }
        } else if let Some(movement) = hub.transport.event(event)
            && let Some(sub) = hub.sessions.lock().unwrap().get(&movement.guild)
            && sub.announcements
            && sub.session.channel() == movement.channel
        {
            let who = movement
                .name
                .map_or_else(|| "メンバー".into(), |name| format!("{name}さん"));
            let action = if movement.joined {
                "に参加しました"
            } else {
                "から退出しました"
            };
            sub.enqueue(
                movement.guild,
                movement.user,
                format!("{who}がボイスチャンネル{action}。"),
            );
        }
    }

    pub(crate) fn voice_reply(&self, guild: u64, channel: u64, text: &str) {
        if let Some(hub) = self.0.voice.get()
            && let Some(sub) = hub.sessions.lock().unwrap().get(&guild)
            && sub.channel == channel
            && sub.replies
        {
            sub.enqueue(guild, hub.transport.bot_id(), text.to_owned());
        }
    }

    // Only public system replies in the subscribed text channel reach this path.
    pub(crate) fn voice_notice(&self, guild: u64, channel: u64, user: u64, text: String) {
        if let Some(hub) = self.0.voice.get()
            && let Some(sub) = hub.sessions.lock().unwrap().get(&guild)
            && sub.channel == channel
            && sub.announcements
        {
            sub.enqueue(guild, user, text);
        }
    }

    pub(super) async fn voice_command(
        &self,
        guild: u64,
        user: u64,
        channel: u64,
        mut call: Invocation,
        action: VoiceAction,
    ) -> Result<Reply> {
        let hub = self
            .0
            .voice
            .get()
            .context(UserError("この Bot では VC 読み上げが無効です。".into()))?;
        let target = hub
            .transport
            .channel(guild, user)
            .context(UserError("先にボイスチャンネルに参加してください。".into()))?;
        let plugin = &call.package.manifest.id;
        let active = {
            let mut sessions = hub.sessions.lock().unwrap();
            if let Some(sub) = sessions.get_mut(&guild) {
                ensure!(
                    sub.plugin == *plugin && sub.session.channel() == target,
                    UserError("別のボイスチャンネルまたはプラグインが使用中です。".into())
                );
                if matches!(action, VoiceAction::Listen { .. }) {
                    return Ok(notice::voice(
                        target,
                        sub.channel,
                        sub.announcements,
                        sub.replies,
                        true,
                    ));
                }
                if let Some(tx) = sub.leave.take() {
                    let _ = tx.send(user);
                }
                Some(sub.session.clone())
            } else {
                None
            }
        };
        if let Some(session) = active {
            // Do not hold a lock or let a stalled synthesizer block disconnection.
            if tokio::time::timeout(std::time::Duration::from_secs(6), session.closed())
                .await
                .is_err()
            {
                session.leave()?;
            }
            return Ok(notice::info(
                "Left Voice Channel",
                "読み上げを終了しました。",
            ));
        }
        let VoiceAction::Listen {
            announcements,
            replies,
        } = action
        else {
            return Ok(notice::info(
                "Not Connected",
                "現在、ボイスチャンネルに参加していません。",
            ));
        };
        let session = tokio::select! {
            biased;
            _ = call.changed.changed() => anyhow::bail!("設定が変更されました"),
            result = hub.transport.join(guild, target) => result.map_err(|_| UserError(
                "VC に接続できませんでした。Bot の接続・発言権限と参加状態を確認してください。".into()))?
        };
        let (sender, mut queue) = mpsc::channel(16);
        let (leave, closing) = oneshot::channel();
        if announcements {
            sender.try_send((
                user,
                "ボイスチャンネルに接続しました。読み上げを開始します。".into(),
            ))?;
        }
        hub.sessions.lock().unwrap().insert(
            guild,
            Subscription {
                session: session.clone(),
                plugin: plugin.clone(),
                channel,
                sender: sender.clone(),
                announcements,
                replies,
                leave: Some(leave),
            },
        );
        let app = self.clone();
        tokio::spawn(async move {
            let mut changed = call.changed.clone();
            let stream = async {
                let log = |e: anyhow::Error| {
                    eprintln!(
                        "Guild {guild} で音声を再生できませんでした: {}",
                        e.downcast_ref::<UserError>()
                            .map_or("実行失敗", |v| v.0.as_str())
                    );
                };
                let mut current: Option<Playing> = None;
                loop {
                    // Fetch only the next message, after the previous stream
                    // reached EOF. Wait for its last packet before switching.
                    let prepare = async {
                        let (author, text) = queue.recv().await?;
                        Some(app.message_audio(guild, &call, author, text).await)
                    };
                    let finish = async {
                        if let Some(track) = current.take()
                            && let Err(e) = track.finish().await
                        {
                            log(e);
                        }
                    };
                    let (next, ()) = tokio::join!(prepare, finish);
                    match next {
                        None => return,
                        Some(Ok(None)) => continue,
                        Some(Err(e)) => log(e),
                        Some(Ok(Some(audio))) => match session.play(audio).await {
                            Ok(track) => current = Some(track),
                            Err(e) => log(e),
                        },
                    }
                }
            };
            let play = async {
                // A manual leave interrupts even a long message and discards the backlog.
                let user = tokio::select! {
                    biased;
                    user=closing => user,
                    _=stream => return,
                };
                if announcements
                    && let Ok(user) = user
                    && app
                        .play_message(
                            guild,
                            &call,
                            &session,
                            user,
                            "ボイスチャンネルから切断します。".into(),
                        )
                        .await
                        .is_err()
                {
                    eprintln!("Guild {guild} の VC 退出案内に失敗しました");
                }
            };
            tokio::select! {
                biased;
                _ = changed.changed() => (),
                _ = session.closed() => (),
                _ = play => (),
            }
            if let Err(e) = session.leave() {
                eprintln!("Guild {guild} の VC 退出に失敗しました: {e}");
            }
            let mut sessions = app.0.voice.get().unwrap().sessions.lock().unwrap();
            if sessions
                .get(&guild)
                .is_some_and(|sub| sub.sender.same_channel(&sender))
            {
                sessions.remove(&guild);
            }
        });
        Ok(notice::voice(
            target,
            channel,
            announcements,
            replies,
            false,
        ))
    }

    async fn play_message(
        &self,
        guild: u64,
        subscription: &Invocation,
        session: &Session,
        author: u64,
        text: String,
    ) -> Result<()> {
        if let Some(audio) = self
            .message_audio(guild, subscription, author, text)
            .await?
        {
            session.play(audio).await?.finish().await?;
            #[cfg(debug_assertions)]
            eprintln!("Guild {guild} の VC で再生しました");
        }
        Ok(())
    }

    async fn message_audio(
        &self,
        guild: u64,
        subscription: &Invocation,
        author: u64,
        text: String,
    ) -> Result<Option<crate::services::Playback>> {
        let mut call = {
            let state = self.guild(guild)?;
            let plugin = state
                .plugins
                .get(&subscription.package.manifest.id)
                .filter(|p| p.revision == subscription.revision)
                .context("設定が変更されました")?;
            Invocation::new(plugin, subscription.command.clone(), String::new())
        };
        call.channel = subscription.channel;
        let input = Input {
            message: Some(text),
            ..Default::default()
        };
        match self
            .execute(
                guild,
                &mut call,
                &Actor::Discord(author),
                input,
                Destination::Playback,
            )
            .await?
        {
            (Output::Ignore, _) => Ok(None),
            (Output::Playback(audio), _) => Ok(Some(audio)),
            _ => anyhow::bail!("音声以外の応答は再生できません"),
        }
    }
}

#[cfg(test)]
mod tests;
