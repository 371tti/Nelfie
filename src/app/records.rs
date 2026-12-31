// The guest never chooses a storage key, channel, or reply destination.
use super::{Actor, App, Input, Invocation, Output, Reply, UserError, policy};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

impl super::Saved {
    // Charge the actual UTF-8 payload, not JSON escaping, control metadata or secret settings.
    pub(super) fn storage_bytes(&self) -> u64 {
        self.records
            .personal
            .values()
            .chain(self.records.channels.values())
            .chain(self.preferences.values())
            .map(|value| value.len() as u64)
            .sum()
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Records {
    personal: BTreeMap<String, String>,
    channels: BTreeMap<u64, String>,
    // Only the host can associate an opaque image handle with a Discord post.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) images: BTreeMap<u64, Vec<super::turn::ImageSource>>,
    pub(super) mentions: BTreeMap<u64, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) watches: BTreeMap<u64, String>,
    #[serde(skip)]
    pub(super) last_reply: BTreeMap<u64, std::time::Instant>,
}

impl Records {
    pub(super) fn channel(&self, id: u64) -> Option<&str> {
        self.channels.get(&id).map(String::as_str)
    }

    // Merge under the guild lock, including other cards accepted during rendering.
    fn append(&mut self, channel: u64, entry: crate::services::ChannelAppend) -> Result<()> {
        let mut items: Vec<serde_json::Value> = self
            .channel(channel)
            .map(serde_json::from_str)
            .transpose()
            .context("画像の作成履歴が不正です")?
            .unwrap_or_default();
        items.truncate(usize::from(entry.keep.get()) - 1);
        items.insert(0, entry.append_on_create);
        let value = serde_json::to_string(&items)?;
        ensure!(
            value.len() <= crate::resources::MAX_RECORD,
            UserError("このチャンネルの履歴の保存容量を超えました。".into())
        );
        Self::write(&mut self.channels, channel, value, 4096)
    }

    pub(super) fn clear_watches(&mut self) {
        self.watches.clear();
        self.last_reply.clear();
    }

    pub(super) fn cooling_down(&self, channel: u64) -> bool {
        self.last_reply
            .get(&channel)
            .is_some_and(|time| time.elapsed().as_secs() < 15)
    }

    pub(super) fn inherit(&mut self, old: &Self, grants: &policy::Grants) {
        if grants.contains(policy::PERSONAL) {
            self.personal.clone_from(&old.personal);
        }
        if grants.contains(policy::CHANNEL) {
            self.channels.clone_from(&old.channels);
            if grants.contains(policy::CONTEXT) {
                self.images.clone_from(&old.images);
            }
        }
        // A different package must explicitly re-subscribe to incoming messages.
    }

    fn retain_images(
        &mut self,
        channel: u64,
        value: &str,
        updated: Option<&Vec<super::turn::ImageSource>>,
    ) {
        let stored = self.images.remove(&channel);
        let mut images = updated.cloned().or(stored).unwrap_or_default();
        images.retain(|image| value.contains(&image.reference));
        if !images.is_empty() {
            // The provider can use at most the newest twelve images.
            images.drain(..images.len().saturating_sub(super::turn::MAX_INPUT_IMAGES));
            self.images.insert(channel, images);
        }
    }

    fn write<K: Ord>(
        map: &mut BTreeMap<K, String>,
        key: K,
        value: String,
        limit: usize,
    ) -> Result<()> {
        if value.is_empty() {
            map.remove(&key);
        } else {
            ensure!(
                map.len() < limit || map.contains_key(&key),
                UserError(format!("保存件数の上限（{limit} 件）に達しました。"))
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
    watch: Option<String>,
}

impl App {
    fn check_storage(&self, plugin: &super::Installed, before: &super::Saved) -> Result<()> {
        let manifest = &plugin.package.manifest;
        let budget = self.budget(manifest);
        let used = plugin.saved.storage_bytes();
        // A host may have reduced its limit since the data was saved. Allow cleanup.
        ensure!(
            used <= budget.storage_bytes() || used <= before.storage_bytes(),
            UserError(format!(
                "このサーバーでの {} の保存容量（{} KiB）を超えるため、変更を保存できませんでした。",
                manifest.id, budget.storage_kib
            ))
        );
        Ok(())
    }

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
            && !uses(policy::WATCH)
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
        let watch = data.watches.get(&channel).cloned();
        input.watching = uses(policy::WATCH) && watch.is_some();
        if input.message.is_some() && uses(policy::WATCH) {
            ensure!(
                watch.as_ref() == Some(&call.command.name),
                "投稿の検知が解除されました"
            );
        }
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
            watch,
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
                | Output::Watch(..)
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
        let editing = matches!(message, Output::Attachments(files) if files.iter().any(|f|f.redraw.is_some()));
        if !writes && buttons.is_empty() && !editing {
            return Ok((output, vec![]));
        }
        let id = &call.package.manifest.id;
        let mut state = self.guild(guild)?;
        let mut next = state.clone();
        if matches!(output, Output::Watch(..)) {
            ensure!(
                matches!(actor, Actor::Discord(_)) && call.channel.is_some(),
                UserError("投稿の検知は Discord で設定してください。".into())
            );
        }
        if matches!(output, Output::Watch(true, _)) {
            ensure!(
                self.0.message_content.get() == Some(&true),
                UserError("投稿の検知には Discord の Message Content Intent が必要です。".into())
            );
        }
        if matches!(output, Output::Mentions(true, _)) {
            if call.command.uses.iter().any(|s| s == policy::HISTORY) {
                ensure!(
                    self.0.message_content.get() != Some(&false),
                    UserError(
                        "通常投稿の記録には Discord の Message Content Intent が必要です。".into()
                    )
                );
            }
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
            let snapshot = snapshot.unwrap();
            if let Output::SaveChannel(value, ..) = &output {
                let sources = call.turn.as_ref().and_then(|turn| turn.image_sources.get());
                plugin
                    .saved
                    .records
                    .retain_images(snapshot.channel, value, sources);
            }
            output = snapshot.apply(&mut plugin.saved, &call.command.name, output)?;
            self.check_storage(plugin, &state.plugins[id].saved)?;
        }
        let controls = plugin.issue_buttons(actor, call.channel, buttons)?;
        // Only final attachments count. Previews discarded by Chat never get tokens.
        if let (Output::Attachments(files), Actor::Discord(user), Some(channel)) =
            (&mut output, actor, call.channel)
        {
            let mut rows = files
                .iter()
                .filter(|f| f.expression.is_some())
                .count()
                .div_ceil(5);
            for file in files {
                if let Some(mut draft) = file.redraw.take() {
                    let owner = next
                        .plugins
                        .get_mut(&draft.provider)
                        .filter(|p| p.saved.enabled && p.revision == draft.revision)
                        .context("画像の提供元が変更されました")?;
                    if let Some(entry) = draft.append.take() {
                        owner.saved.records.append(channel, entry)?;
                        self.check_storage(owner, &state.plugins[&draft.provider].saved)?;
                    }
                    owner.issue_redraw(*user, channel, file, *draft, None)?;
                    let menus = file
                        .controls
                        .iter()
                        .filter(|c| !c.choices.is_empty())
                        .count();
                    rows += menus + usize::from(menus < file.controls.len());
                    ensure!(
                        rows <= 5,
                        UserError("操作付き画像は1回に5行までです。".into())
                    );
                }
            }
        }
        next.commit(&self.0.storage, guild)?;
        *state = next;
        Ok((output, controls))
    }

    pub(crate) fn collects_history(&self, guild: u64, channel: u64) -> Result<bool> {
        Ok(self.guild(guild)?.plugins.values().any(|p| {
            p.saved.enabled
                && p.saved.records.mentions.get(&channel).is_some_and(|name| {
                    p.package.manifest.commands.iter().any(|cmd| {
                        cmd.name == *name && cmd.uses.iter().any(|id| id == policy::HISTORY)
                    })
                })
        }))
    }

    pub(crate) async fn mention(
        &self,
        guild: u64,
        channel: u64,
        author: u64,
        mut turn: super::Turn,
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
            if (turn.requires_context && !cmd.uses.iter().any(|s| s == policy::CONTEXT))
                || (turn.passive && !cmd.uses.iter().any(|s| s == policy::HISTORY))
            {
                return Ok(None);
            }
            Invocation::new(plugin, cmd.clone(), String::new())
        };
        call.channel = Some(channel);
        if turn.passive {
            // Recording a public post never needs the author's private preferences.
            call.command.uses.retain(|s| s != policy::SETTINGS);
        }
        if call
            .command
            .uses
            .iter()
            .any(|s| s == policy::ATTACHMENT_URLS)
        {
            turn.text = super::extract_image_links(&turn.text, &mut turn.links);
        }
        let input = Input {
            message: Some(turn.text.clone()),
            ..Default::default()
        };
        let show_typing = !turn.passive && call.command.uses.iter().any(|s| s == policy::TYPING);
        call.turn = Some(std::sync::Arc::new(turn));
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
                && self.watch.as_ref() == data.watches.get(&channel)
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
                Records::write(&mut data.personal, self.personal.unwrap().0, value, 4096)?;
                (*reply, preference)
            }
            Output::SaveChannel(value, reply, preference) => {
                Records::write(&mut data.channels, channel, value, 4096)?;
                (*reply, preference)
            }
            Output::Watch(enabled, text) => {
                if enabled {
                    Records::write(&mut data.watches, channel, command.to_owned(), 512)?;
                } else {
                    data.watches.remove(&channel);
                    data.last_reply.remove(&channel);
                }
                (Output::Text(text, vec![]), None)
            }
            Output::Mentions(enabled, text) => {
                ensure!(
                    channel != 0,
                    UserError("メンションの設定は Discord で行ってください。".into())
                );
                if enabled {
                    Records::write(&mut data.mentions, channel, command.to_owned(), 512)?;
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
            Records::write(&mut saved.preferences, user, value, 10000)?;
        }
        Ok(reply)
    }
}
