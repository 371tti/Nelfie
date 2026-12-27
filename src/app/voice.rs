// Each live session pins the declaring command, installation revision and text channel.
// Messages are processed in order. No queued text survives a disconnect or an edit.
use super::{Actor, App, Destination, Input, Invocation, Output, Reply, UserError};
use crate::discord::voice::{Session, Voice};
use anyhow::{Context, Result, ensure};
use std::{collections::HashMap, sync::Mutex};
use tokio::sync::mpsc;
use twilight_gateway::Event;

pub(super) struct Hub {
    transport: Voice,
    sessions: Mutex<HashMap<u64, Subscription>>,
}

struct Subscription {
    plugin: String,
    channel: u64,
    session: Session,
    sender: mpsc::Sender<(u64, String)>,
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
            && !self.0.guilds.contains_key(&id.get())
        {
            return;
        }
        let Event::MessageCreate(message) = event else {
            hub.transport.event(event);
            return;
        };
        let Some(guild) = message.guild_id else {
            return;
        };
        if message.author.bot || message.webhook_id.is_some() || message.content.trim().is_empty() {
            return;
        }
        let sessions = hub.sessions.lock().unwrap();
        if let Some(sub) = sessions.get(&guild.get())
            && sub.channel == message.channel_id.get()
            && sub
                .sender
                .try_send((message.author.id.get(), message.content.clone()))
                .is_err()
        {
            eprintln!("Guild {guild} の読み上げキューが満杯または終了済みです");
        }
    }

    pub(super) async fn voice_command(
        &self,
        guild: u64,
        user: u64,
        channel: u64,
        mut call: Invocation,
        join: bool,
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
        {
            let mut sessions = hub.sessions.lock().unwrap();
            if let Some(sub) = sessions.get(&guild) {
                ensure!(
                    sub.plugin == *plugin && sub.session.channel() == target,
                    UserError("別のボイスチャンネルまたはプラグインが使用中です。".into())
                );
                if join {
                    return Ok(Reply::Text(format!(
                        "すでに <#{}> を読み上げています。変更するときは一度退出してください。",
                        sub.channel
                    )));
                }
                sub.session.leave()?;
                sessions.remove(&guild);
                return Ok(Reply::Text(
                    "読み上げを終了して VC から退出しました。".into(),
                ));
            }
        }
        if !join {
            return Ok(Reply::Text("現在、VC に参加していません。".into()));
        }
        let session = tokio::select! {
            biased;
            _ = call.changed.changed() => anyhow::bail!("設定が変更されました"),
            result = hub.transport.join(guild, target) => result.map_err(|_| UserError(
                "VC に接続できませんでした。Bot の接続・発言権限と参加状態を確認してください。".into()))?
        };
        let (sender, mut queue) = mpsc::channel(16);
        hub.sessions.lock().unwrap().insert(
            guild,
            Subscription {
                session: session.clone(),
                plugin: plugin.clone(),
                channel,
                sender: sender.clone(),
            },
        );
        let app = self.clone();
        tokio::spawn(async move {
            let mut changed = call.changed.clone();
            let stream = async {
                while let Some((author, text)) = queue.recv().await {
                    if let Err(e) = app.play_message(guild, &call, &session, author, text).await {
                        eprintln!(
                            "Guild {guild} で音声を再生できませんでした: {}",
                            e.downcast_ref::<UserError>()
                                .map_or("実行失敗", |v| v.0.as_str())
                        );
                    }
                }
            };
            tokio::select! {
                biased;
                _ = changed.changed() => (),
                _ = session.closed() => (),
                _ = stream => (),
            }
            let mut sessions = app.0.voice.get().unwrap().sessions.lock().unwrap();
            if sessions
                .get(&guild)
                .is_some_and(|sub| sub.sender.same_channel(&sender))
            {
                sessions.remove(&guild);
            }
        });
        Ok(Reply::Text(format!(
            "<#{target}> に参加しました。<#{}> の投稿を読み上げます。",
            channel
        )))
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
            session.play(audio).await?;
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
            Output::Ignore => Ok(None),
            Output::Playback(audio) => Ok(Some(audio)),
            _ => anyhow::bail!("音声以外の応答は再生できません"),
        }
    }
}

#[cfg(test)]
mod tests;
