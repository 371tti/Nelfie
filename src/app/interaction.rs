use super::{Access, App, Installed, Invocation, Turn, revision};
use crate::services::{Attachment, Data, Destination, File, Redraw, UserError};
use crate::{Command, Reply, config::Values, runtime::Button};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize)]
pub struct Control {
    #[serde(skip)]
    pub(crate) choices: Vec<String>,
    pub label: String,
    pub custom_id: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Actor {
    Discord(u64),
    Web(String),
}

// Only these host-generated explanations can be shown directly in Discord.
#[derive(Debug)]
pub(crate) struct InteractionDenied(&'static str);
impl std::fmt::Display for InteractionDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for InteractionDenied {}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Pending {
    action: String,
    state: String,
    expires_ms: u64,
    #[serde(default)]
    channel: Option<u64>,
    actor: Actor,
    everyone: bool,
    pub(super) submit: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

impl Installed {
    pub(super) fn inherit_buttons(&mut self, old: &Self) {
        let time = now_ms();
        for (id, item) in &old.saved.pending {
            if item.submit || item.expires_ms <= time {
                continue;
            }
            let fixed = |plugin: &Self| {
                plugin
                    .package
                    .manifest
                    .actions
                    .iter()
                    .find(|a| a.fixed && a.name == item.action)
                    .map(|a| a.title.is_some())
            };
            if fixed(old).is_some_and(|kind| fixed(self) == Some(kind)) {
                self.saved.pending.insert(id.clone(), item.clone());
            }
        }
    }

    pub(super) fn issue_buttons(
        &mut self,
        actor: &Actor,
        channel: Option<u64>,
        buttons: Vec<Button>,
    ) -> Result<Vec<Control>> {
        let time = now_ms();
        self.saved.pending.retain(|_, item| item.expires_ms > time);
        buttons
            .into_iter()
            .map(|button| {
                // An enabled installation has exact grants for its verified actions.
                ensure!(
                    self.package
                        .manifest
                        .actions
                        .iter()
                        .any(|a| a.name == button.action),
                    "未宣言のボタンです"
                );
                let custom_id = self.issue(Pending {
                    action: button.action,
                    channel,
                    state: button.state,
                    expires_ms: time + 1000 * u64::from(button.ttl_seconds),
                    actor: actor.clone(),
                    everyone: button.everyone,
                    submit: false,
                })?;
                Ok(Control {
                    choices: Vec::new(),
                    label: button.label,
                    custom_id,
                })
            })
            .collect()
    }

    // One immutable set of choices per image. The short opaque ID also
    // identifies its attachment if the message contains other tool results.
    pub(super) fn issue_redraw(
        &mut self,
        user: u64,
        channel: u64,
        file: &mut Attachment,
        draft: Redraw,
        deadline: Option<u64>,
    ) -> Result<String> {
        let now = now_ms();
        self.saved.pending.retain(|_, p| p.expires_ms > now);
        let expires_ms = deadline.unwrap_or(now + 300_000);
        ensure!(
            expires_ms > now,
            InteractionDenied("画像を編集できる時間が過ぎました。")
        );
        let token = revision()[..28].to_string();
        let action = draft.buttons[0]
            .action
            .split('#')
            .next()
            .unwrap()
            .to_string();
        let op = self
            .package
            .manifest
            .provides
            .iter()
            .find(|o| o.name == action)
            .context("再描画 API がありません")?;
        let everyone = draft.buttons[0].everyone;
        let mut actions = vec![];
        for (i, b) in draft.buttons.into_iter().enumerate() {
            let field = b.action.split_once('#').map(|(_, key)| key.to_string());
            let mut choices = Vec::new();
            if let Some(key) = &field {
                choices = serde_json::from_value(op.parameters["properties"][key]["enum"].clone())?;
                ensure!(
                    (1..=25).contains(&choices.len())
                        && choices
                            .iter()
                            .all(|s: &String| !s.trim().is_empty()
                                && s.encode_utf16().count() <= 100),
                    "再描画の選択肢が不正です"
                );
            }
            actions.push((b.state, field));
            file.controls.push(Control {
                choices,
                label: b.label,
                custom_id: format!("e:{}:{token}:{i}", draft.provider),
            });
        }
        let item = Pending {
            action,
            state: serde_json::to_string(&actions)?,
            expires_ms,
            channel: Some(channel),
            actor: Actor::Discord(user),
            everyone,
            submit: false,
        };
        self.reserve(token.clone(), item)?;
        file.filename = format!("image-{token}.png");
        Ok(token)
    }

    fn reserve(&mut self, token: String, item: Pending) -> Result<()> {
        ensure!(
            self.saved.pending.len() < 1024,
            InteractionDenied("操作数の上限に達しました。時間を置いてからお試しください。")
        );
        self.saved.pending.insert(token, item);
        Ok(())
    }

    fn issue(&mut self, item: Pending) -> Result<String> {
        let token = revision();
        let custom_id = format!("nf:{}:{token}", self.package.manifest.id);
        self.reserve(token, item)?;
        Ok(custom_id)
    }
}

enum Step {
    Open(Reply),
    Run(Box<Invocation>, Values),
}

impl App {
    // Interaction state is durable but does not change command registrations or the dashboard revision.
    async fn controls<T: Send + 'static>(
        &self,
        guild: u64,
        id: String,
        change: impl FnOnce(&mut Installed, u64) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let app = self.clone();
        tokio::task::spawn_blocking(move || {
            let mut current = app.guild(guild)?;
            let mut next = current.clone();
            let plugin = next
                .plugins
                .get_mut(&id)
                .filter(|p| p.saved.enabled)
                .context(InteractionDenied("このプラグインは停止中か削除済みです。"))?;
            let time = now_ms();
            plugin
                .saved
                .pending
                .retain(|_, item| item.expires_ms > time);
            let result = change(plugin, time)?;
            if plugin.saved.pending != current.plugins[&id].saved.pending {
                next.commit(&app.0.storage, guild)?;
                *current = next;
            }
            Ok(result)
        })
        .await?
    }

    pub async fn interact(
        &self,
        guild: u64,
        actor: Actor,
        custom_id: &str,
        fields: Option<Values>,
    ) -> Result<Reply> {
        let (id, token) = custom_id
            .strip_prefix("nf:")
            .and_then(|s| s.split_once(':'))
            .context("操作 ID が不正です")?;
        let token = token.to_owned();
        let caller = actor.clone();
        let step = self
            .controls(guild, id.to_owned(), move |plugin, _| {
                let item = plugin.saved.pending.get(&token).context(InteractionDenied(
                    "この操作は期限切れか失効済みです。コマンドを再実行してください。",
                ))?;
                ensure!(item.submit == fields.is_some(), "操作の種類が一致しません");
                ensure!(
                    item.actor == actor
                        || (item.everyone
                            && std::mem::discriminant(&item.actor)
                                == std::mem::discriminant(&actor)),
                    InteractionDenied("この操作は本人専用です。")
                );
                let action = plugin
                    .package
                    .manifest
                    .actions
                    .iter()
                    .find(|a| a.name == item.action)
                    .context("この操作は現在利用できません")?;
                if let Some(title) = &action.title {
                    if let Some(values) = &fields {
                        ensure!(
                            values.values().all(|v| v.encode_utf16().count() <= 4000)
                                && action
                                    .fields
                                    .iter()
                                    .filter(|f| f.required)
                                    .all(|f| values.get(&f.name).is_some_and(|s| !s.is_empty())),
                            InteractionDenied("フォームの必須入力または文字数を確認してください。")
                        );
                    } else {
                        let title = title.clone();
                        let fields = action.fields.clone();
                        let custom_id = plugin.issue(Pending {
                            actor: actor.clone(),
                            everyone: false,
                            submit: true,
                            ..item.clone()
                        })?;
                        return Ok(Step::Open(Reply::Form {
                            custom_id,
                            title,
                            fields,
                        }));
                    }
                }
                let command = Command {
                    private: true,
                    name: format!(":{}", action.name),
                    description: String::new(),
                    arguments: action.fields.clone(),
                    uses: action.uses.clone(),
                };
                let mut call = Invocation::new(plugin, command, item.state.clone());
                call.channel = item.channel;
                if item.submit {
                    plugin.saved.pending.remove(&token);
                }
                Ok(Step::Run(Box::new(call), fields.unwrap_or_default()))
            })
            .await?;
        match step {
            Step::Open(form) => Ok(form),
            Step::Run(call, args) => self.invoke(guild, *call, caller, args, None, 0).await,
        }
    }
}

pub(crate) struct RedrawTicket {
    provider: String,
    revision: String,
    token: String,
    previous: Pending,
    replacement: Option<String>,
}

impl RedrawTicket {
    pub(crate) fn filename(&self) -> String {
        format!("image-{}.png", self.token)
    }

    // If Discord refused the PATCH, the visible buttons still name the old state.
    pub(crate) async fn restore(self, app: &App, guild: u64) -> Result<()> {
        app.controls(guild, self.provider, move |plugin, now| {
            if self.revision == plugin.revision && self.previous.expires_ms > now {
                if let Some(token) = self.replacement {
                    ensure!(
                        plugin.saved.pending.remove(&token).is_some(),
                        "画像が更新されました"
                    );
                }
                plugin.reserve(self.token, self.previous)?;
            }
            Ok(())
        })
        .await
    }
}

impl App {
    // Replay only the operation and arguments staged by the image provider,
    // under that provider's installation, even when Chat delivered the file.
    pub(crate) async fn redraw(
        &self,
        guild: u64,
        channel: u64,
        user: u64,
        (custom_id, selection): (&str, Option<&str>),
        http: Arc<twilight_http::Client>,
        limit: usize,
    ) -> Result<(RedrawTicket, Attachment)> {
        let mut parts = custom_id
            .strip_prefix("e:")
            .context("操作 ID が不正です")?
            .splitn(3, ':');
        let id = parts.next().unwrap();
        let token = parts.next().context("操作 ID が不正です")?.to_string();
        let index = parts
            .next()
            .context("操作 ID が不正です")?
            .parse::<usize>()?;
        let expired =
            || InteractionDenied("画像の編集は終了しています。必要ならもう一度生成してください。");
        let (mut call, op, input, deadline) = {
            let state = self.guild(guild)?;
            let plugin = state
                .plugins
                .get(id)
                .filter(|p| p.saved.enabled)
                .context(expired())?;
            let item = plugin
                .saved
                .pending
                .get(&token)
                .filter(|p| p.expires_ms > now_ms())
                .context(expired())?;
            ensure!(
                item.channel == Some(channel),
                InteractionDenied("画像は元のチャンネルでのみ変更できます。")
            );
            ensure!(
                item.everyone || item.actor == Actor::Discord(user),
                InteractionDenied("画像を依頼した本人だけが変更できます。")
            );
            let op = plugin
                .package
                .manifest
                .provides
                .iter()
                .find(|o| o.name == item.action && o.output == crate::runtime::Kind::File)
                .context(expired())?
                .clone();
            let (mut args, field) =
                serde_json::from_str::<Vec<(String, Option<String>)>>(&item.state)?
                    .into_iter()
                    .nth(index)
                    .context(expired())?;
            match (field, selection) {
                (None, None) => {}
                (Some(field), Some(choice)) => {
                    let mut values: serde_json::Value = serde_json::from_str(&args)?;
                    values[field] = choice.into();
                    ensure!(
                        plugin.package.validators[&op.name].input.is_valid(&values),
                        InteractionDenied("指定の選択肢はありません。")
                    );
                    args = values.to_string();
                }
                _ => return Err(InteractionDenied("選択肢を確認してください。").into()),
            }
            let mut call = Invocation::new(
                plugin,
                Command {
                    name: op.name.clone(),
                    uses: op.uses.clone(),
                    arguments: vec![],
                    private: false,
                    description: String::new(),
                },
                String::new(),
            );
            call.channel = Some(channel);
            call.turn = Some(Arc::new(Turn {
                http: Some(http),
                ..Default::default()
            }));
            (call, op, args, item.expires_ms)
        };
        let _permits = self.admit(guild, &call.slots, &op.uses)?;
        let access = Access::new(
            self,
            guild,
            &call,
            &Actor::Discord(user),
            Destination::Attachment(limit.min(crate::services::MAX_FILE)),
            false,
        )
        .context("再描画の実行権限がありません")?;
        let run = self
            .0
            .runtime
            .provide(&call.package, &op, &input, call.settings, access);
        let output = tokio::select! {
            _=call.changed.changed()=>return Err(expired().into()),
            r=tokio::time::timeout(std::time::Duration::from_secs(40),run)=>r.map_err(|_| UserError("再描画がタイムアウトしました。".into()))??,
        };
        let Data::File(File::Attachment(mut file)) = output else {
            anyhow::bail!("再描画の応答が不正です")
        };
        self.controls(guild, id.to_owned(), move |plugin, _| {
            ensure!(plugin.revision == call.revision, expired());
            let previous = plugin.saved.pending.remove(&token).context(expired())?;
            let replacement = if let Some(next) = file.redraw.take() {
                ensure!(
                    next.provider == plugin.package.manifest.id
                        && next.digest == plugin.saved.digest,
                    "画像の提供元が変更されました"
                );
                Some(plugin.issue_redraw(user, channel, &mut file, *next, Some(deadline))?)
            } else {
                None
            };
            Ok((
                RedrawTicket {
                    provider: plugin.package.manifest.id.clone(),
                    revision: call.revision,
                    token,
                    previous,
                    replacement,
                },
                file,
            ))
        })
        .await
    }
}
