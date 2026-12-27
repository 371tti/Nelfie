// The guest never chooses a storage key, channel, or reply destination.
use super::{Actor, App, Input, Invocation, Output, Reply, UserError, policy};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Records {
    personal: BTreeMap<String, String>,
    channels: BTreeMap<u64, String>,
    pub(super) mentions: BTreeMap<u64, String>,
}

impl Records {
    pub(super) fn inherit(&mut self, old: &Self, grants: &policy::Grants) {
        if grants.contains(policy::PERSONAL) {
            self.personal.clone_from(&old.personal);
        }
        if grants.contains(policy::CHANNEL) {
            self.channels.clone_from(&old.channels);
        }
        // A different package must explicitly re-subscribe to incoming messages.
    }

    fn write<K: Ord>(map: &mut BTreeMap<K, String>, key: K, value: String) -> Result<()> {
        if value.is_empty() {
            map.remove(&key);
        } else {
            ensure!(
                map.len() < 512 || map.contains_key(&key),
                UserError("保存件数の上限です。".into())
            );
            map.insert(key, value);
        }
        Ok(())
    }
}

pub(super) struct Snapshot {
    channel: u64,
    preference: Option<(u64, Option<String>)>,
    personal: Option<(String, Option<String>)>,
    shared: Option<Option<String>>,
    subscription: Option<String>,
}

impl App {
    pub(super) fn read_records(
        &self,
        guild: u64,
        call: &Invocation,
        actor: &Actor,
        input: &mut Input,
    ) -> Result<Option<Snapshot>> {
        let uses = |scope: &str| call.command.uses.iter().any(|s| s == scope);
        if !uses(policy::PERSONAL)
            && !uses(policy::CHANNEL)
            && !uses(policy::MENTIONS)
            && !uses(policy::SETTINGS)
        {
            return Ok(None);
        }
        let channel = match (call.channel, actor) {
            (Some(channel), _) => channel,
            (None, Actor::Web(_)) => 0,
            _ => anyhow::bail!("チャンネルがありません"),
        };
        let state = self.guild(guild)?;
        let saved = &state
            .plugins
            .get(&call.package.manifest.id)
            .filter(|p| p.revision == call.revision)
            .context("設定が変更されました")?
            .saved;
        let preference = match actor {
            Actor::Discord(user) if uses(policy::SETTINGS) => {
                input.preference = saved.preferences.get(user).cloned();
                Some((*user, input.preference.clone()))
            }
            _ => None,
        };
        let data = &saved.records;
        let subscription = data.mentions.get(&channel).cloned();
        input.mentions_enabled = uses(policy::MENTIONS) && subscription.is_some();
        if input.message.is_some() && uses(policy::MENTIONS) {
            ensure!(
                subscription.as_ref() == Some(&call.command.name),
                "購読が解除されました"
            );
        }
        let personal = uses(policy::PERSONAL).then(|| {
            let key = match actor {
                Actor::Web(id) => format!("web/{id}"),
                Actor::Discord(user) => format!("{channel}/{user}"),
            };
            input.personal = data.personal.get(&key).cloned();
            (key, input.personal.clone())
        });
        let shared = uses(policy::CHANNEL).then(|| {
            input.channel = data.channels.get(&channel).cloned();
            input.channel.clone()
        });
        Ok(Some(Snapshot {
            channel,
            preference,
            personal,
            shared,
            subscription,
        }))
    }

    // A failed control reservation must not leave an open activity without buttons.
    pub(super) fn commit_response(
        &self,
        guild: u64,
        call: &Invocation,
        actor: &Actor,
        snapshot: Option<Snapshot>,
        mut output: Output,
    ) -> Result<(Output, Vec<super::Control>)> {
        let writes = matches!(
            output,
            Output::SavePersonal(..)
                | Output::SaveChannel(..)
                | Output::Mentions(..)
                | Output::Preference(..)
        );
        let message = match &mut output {
            Output::SaveChannel(_, reply, _) => reply.as_mut(),
            other => other,
        };
        let buttons = match message {
            Output::Embed(_, items) | Output::Text(_, items) => std::mem::take(items),
            _ => vec![],
        };
        if !writes && buttons.is_empty() {
            return Ok((output, vec![]));
        }
        let id = &call.package.manifest.id;
        let mut state = self.guild(guild)?;
        let mut next = state.clone();
        if matches!(output, Output::Mentions(true, _)) {
            let channel = snapshot.as_ref().unwrap().channel;
            ensure!(
                !next
                    .plugins
                    .iter()
                    .any(|(key, p)| key != id && p.saved.records.mentions.contains_key(&channel)),
                UserError("このチャンネルには別のメンション応答が設定されています。".into())
            );
        }
        let plugin = next
            .plugins
            .get_mut(id)
            .filter(|p| p.revision == call.revision)
            .context("設定が変更されました")?;
        if writes {
            output = snapshot
                .unwrap()
                .apply(&mut plugin.saved, &call.command.name, output)?;
        }
        let controls = plugin.issue_buttons(actor, call.channel, buttons)?;
        next.commit(&self.0.storage, guild)?;
        *state = next;
        Ok((output, controls))
    }

    pub(crate) async fn mention(
        &self,
        guild: u64,
        channel: u64,
        author: u64,
        turn: super::Turn,
        typing: impl Future<Output = ()>,
    ) -> Result<Option<Reply>> {
        let mut call = {
            let state = self.guild(guild)?;
            let Some((plugin, name)) = state.plugins.values().find_map(|p| {
                let name = p.saved.records.mentions.get(&channel)?;
                p.saved.enabled.then_some((p, name))
            }) else {
                return Ok(None);
            };
            let cmd = plugin
                .package
                .manifest
                .commands
                .iter()
                .find(|cmd| {
                    &cmd.name == name && cmd.uses.iter().any(|scope| scope == policy::MENTIONS)
                })
                .context("購読設定が不正です")?;
            // A subscription to text mentions alone does not authorize new event types.
            if turn.requires_context && !cmd.uses.iter().any(|s| s == policy::CONTEXT) {
                return Ok(None);
            }
            Invocation::new(plugin, cmd.clone(), String::new())
        };
        call.channel = Some(channel);
        let input = Input {
            message: Some(turn.text.clone()),
            ..Default::default()
        };
        call.turn = Some(std::sync::Arc::new(turn));
        let show_typing = call.command.uses.iter().any(|s| s == policy::TYPING);
        let actor = Actor::Discord(author);
        let run = self.execute(
            guild,
            &mut call,
            &actor,
            input,
            super::Destination::Attachment(super::MAX_FILE),
        );
        tokio::pin!(run);
        let (output, _) = tokio::select! {
            biased;
            result = &mut run => result?,
            _ = typing, if show_typing => run.await?,
        };
        match output {
            Output::Embed(embed, buttons) if buttons.is_empty() => Ok(Some(Reply::Embed {
                embed,
                buttons: vec![],
            })),
            Output::Text(text, buttons) if buttons.is_empty() => Ok(Some(Reply::Text(text))),
            Output::Attachments(files) => Ok(Some(Reply::Attachments(files))),
            Output::Ignore => Ok(None),
            _ => anyhow::bail!("メンションにはテキスト・埋め込み・添付で返信してください"),
        }
    }
}

impl Snapshot {
    fn apply(self, saved: &mut super::Saved, command: &str, output: Output) -> Result<Output> {
        let channel = self.channel;
        let data = &mut saved.records;
        ensure!(
            (matches!(output, Output::SavePersonal(..))
                || self
                    .shared
                    .as_ref()
                    .is_none_or(|old| old.as_ref() == data.channels.get(&channel)))
                && self
                    .personal
                    .as_ref()
                    .is_none_or(|(key, old)| old.as_ref() == data.personal.get(key))
                && self.subscription.as_ref() == data.mentions.get(&channel)
                && self
                    .preference
                    .as_ref()
                    .is_none_or(|(user, old)| old.as_ref() == saved.preferences.get(user)),
            UserError("処理中にデータが更新されました。もう一度実行してください。".into())
        );
        let (reply, preference) = match output {
            Output::Preference(value, text) => (Output::Text(text, vec![]), Some(value)),
            Output::SavePersonal(value, reply, preference) => {
                Records::write(&mut data.personal, self.personal.unwrap().0, value)?;
                (*reply, preference)
            }
            Output::SaveChannel(value, reply, preference) => {
                Records::write(&mut data.channels, channel, value)?;
                (*reply, preference)
            }
            Output::Mentions(enabled, text) => {
                ensure!(
                    channel != 0,
                    UserError("メンションの設定は Discord で行ってください。".into())
                );
                if enabled {
                    Records::write(&mut data.mentions, channel, command.to_owned())?;
                } else {
                    data.mentions.remove(&channel);
                }
                (Output::Text(text, vec![]), None)
            }
            _ => unreachable!(),
        };
        if let Some(value) = preference {
            let (user, _) = self.preference.context(UserError(
                "個人設定の変更は Discord で実行してください。".into(),
            ))?;
            if value.is_empty() {
                saved.preferences.remove(&user);
            } else {
                ensure!(
                    saved.preferences.len() < 10000 || saved.preferences.contains_key(&user),
                    "個人設定の上限です"
                );
                saved.preferences.insert(user, value);
            }
        }
        Ok(reply)
    }
}
