//! Each Discord scope has one writer, including the application-wide commands.
use crate::App;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;
use twilight_http::Client;
use twilight_model::{
    application::command::{Command, CommandOption},
    id::{Id, marker::ApplicationMarker},
};

#[derive(Clone, Default)]
pub(crate) struct Routes {
    pub(super) registered: HashMap<u64, String>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Registration {
    Ready,
    Pending,
    Retrying,
}

impl Routes {
    pub(crate) fn status(&self, name: &str, phase: Registration) -> Registration {
        if matches!(phase, Registration::Retrying) {
            Registration::Retrying
        } else if self.registered.values().any(|n| n == name) {
            Registration::Ready
        } else {
            Registration::Pending
        }
    }

    pub(crate) fn retain_unchanged(&mut self, old: &[Command], new: &[Command]) {
        let unchanged = |name: &str| {
            old.iter()
                .find(|c| c.name == name)
                .is_some_and(|c| new.contains(c))
        };
        self.registered.retain(|_, name| unchanged(name));
    }
}

// Discord omits false flags, empty choices and empty subcommand options.
pub(super) fn normalize(command: &mut Command) {
    fn normalize_options(options: &mut [CommandOption]) {
        for option in options {
            option.autocomplete = option.autocomplete.filter(|b| *b);
            option.required = option.required.filter(|b| *b);
            if option.choices.as_ref().is_some_and(Vec::is_empty) {
                option.choices = None;
            }
            if let Some(children) = &mut option.options {
                if children.is_empty() {
                    option.options = None;
                } else {
                    normalize_options(children);
                }
            }
        }
    }
    normalize_options(&mut command.options);
}

fn matches_definition(actual: &Command, expected: &Command) -> bool {
    actual.kind == expected.kind
        && actual.name == expected.name
        && actual.description == expected.description
        && actual.options == expected.options
        && expected
            .contexts
            .as_ref()
            .is_none_or(|v| actual.contexts.as_ref() == Some(v))
        && expected
            .integration_types
            .as_ref()
            .is_none_or(|v| actual.integration_types.as_ref() == Some(v))
        && actual.default_member_permissions == expected.default_member_permissions
        && actual.nsfw.unwrap_or_default() == expected.nsfw.unwrap_or_default()
        && actual.name_localizations == expected.name_localizations
        && actual.description_localizations == expected.description_localizations
}

async fn reconcile(
    http: &Client,
    app: Id<ApplicationMarker>,
    guild: Option<u64>,
    desired: &[Command],
) -> Result<Routes> {
    let api = http.interaction(app);
    let mut remote = match guild {
        Some(id) => api.guild_commands(Id::new(id)).await?.models().await?,
        None => api.global_commands().await?.models().await?,
    };
    for cmd in &mut remote {
        normalize(cmd);
    }
    if remote.len() != desired.len()
        || desired
            .iter()
            .any(|d| !remote.iter().any(|c| matches_definition(c, d)))
    {
        remote = match guild {
            Some(id) => {
                api.set_guild_commands(Id::new(id), desired)
                    .await?
                    .models()
                    .await?
            }
            None => api.set_global_commands(desired).await?.models().await?,
        };
        for cmd in &mut remote {
            normalize(cmd);
        }
    }
    let mut routes = Routes::default();
    let mut missing: BTreeMap<_, _> = desired.iter().map(|c| (c.name.as_str(), c)).collect();
    for command in remote {
        let id = command.id.context("Discord コマンド ID がありません")?;
        let expected = missing
            .remove(command.name.as_str())
            .context("予期しない Discord コマンドです")?;
        ensure!(
            command.guild_id.map(Id::get) == guild && matches_definition(&command, expected),
            "Discord の登録内容が一致しません: /{}",
            command.name
        );
        ensure!(
            routes.registered.insert(id.get(), command.name).is_none(),
            "Discord コマンド ID が重複しています"
        );
    }
    ensure!(missing.is_empty(), "Discord の登録結果が不足しています");
    Ok(routes)
}

pub(super) fn worker(
    app: App,
    http: Arc<Client>,
    id: Id<ApplicationMarker>,
    guild: Option<u64>,
    test: bool,
    mut shutdown: watch::Receiver<()>,
) -> impl Future<Output = Result<()>> {
    // Subscribe before spawning so a quick leave/rejoin cannot attach two writers
    // to the new installation of the same guild.
    let (globals, mut updates) = match guild {
        Some(id) => (None, app.command_updates(id)),
        None => {
            let (tx, rx) = watch::channel(super::global::definitions());
            (Some(tx), rx)
        }
    };
    async move {
        let _globals = globals;
        let mut retry = 1;
        loop {
            if updates.has_changed().is_err() {
                return Ok(());
            }
            let target = updates.borrow_and_update().clone();
            let result = reconcile(&http, id, guild, &target).await;
            let delay = match result {
                Ok(routes) => {
                    if let Some(guild) = guild {
                        app.finish_sync(guild, &target, Some(routes));
                    }
                    retry = 1;
                    300
                }
                Err(error) => {
                    let scope =
                        guild.map_or_else(|| "グローバル".to_string(), |id| format!("Guild {id}"));
                    eprintln!(
                        "{scope} のコマンド同期に失敗しました。{retry} 秒後に再試行します。{error}"
                    );
                    if let Some(guild) = guild {
                        app.finish_sync(guild, &target, None);
                    }
                    let delay = retry;
                    retry = (retry * 2).min(30);
                    delay
                }
            };
            tokio::select! {
                biased;
                _ = shutdown.changed() => break,
                changed = updates.changed() => {
                    if changed.is_err() { return Ok(()) }
                    retry = 1;
                }
                _ = tokio::time::sleep(Duration::from_secs(delay)) => {}
            }
        }
        if test {
            reconcile(&http, id, guild, &[]).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
