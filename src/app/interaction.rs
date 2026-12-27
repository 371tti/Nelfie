use super::{App, Installed, Invocation, revision};
use crate::{Command, Reply, config::Values, runtime::Button};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize)]
pub struct Control {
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

    fn issue(&mut self, item: Pending) -> Result<String> {
        ensure!(
            self.saved.pending.len() < 1024,
            InteractionDenied("操作数の上限に達しました。時間を置いてからお試しください。")
        );
        let token = revision();
        let custom_id = format!("nf:{}:{token}", self.package.manifest.id);
        self.saved.pending.insert(token, item);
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

    pub(super) async fn issue_buttons(
        &self,
        guild: u64,
        id: String,
        source: String,
        actor: Actor,
        buttons: Vec<Button>,
    ) -> Result<Vec<Control>> {
        self.controls(guild, id, move |plugin, time| {
            ensure!(
                plugin.revision == source,
                "実行中にプラグインが変更されました"
            );
            buttons
                .into_iter()
                .map(|button| {
                    // An enabled installation has exact grants for its verified actions.
                    ensure!(
                        plugin
                            .package
                            .manifest
                            .actions
                            .iter()
                            .any(|a| a.name == button.action),
                        "未宣言のボタンです"
                    );
                    let custom_id = plugin.issue(Pending {
                        action: button.action,
                        state: button.state,
                        expires_ms: time + 1000 * u64::from(button.ttl_seconds),
                        actor: actor.clone(),
                        everyone: button.everyone,
                        submit: false,
                    })?;
                    Ok(Control {
                        label: button.label,
                        custom_id,
                    })
                })
                .collect()
        })
        .await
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
                    name: format!(":{}", action.name),
                    description: String::new(),
                    arguments: action.fields.clone(),
                    uses: vec![],
                };
                let call = Invocation::new(plugin, command, item.state.clone());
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
