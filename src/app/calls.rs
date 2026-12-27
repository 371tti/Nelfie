use super::{Actor, App, Installed, Invocation};
mod optional;
use crate::{
    policy,
    runtime::Kind,
    services::{Data, Destination, UserError, valid_operation},
};
use anyhow::{Context, Result, ensure};
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use tokio::sync::Semaphore;

impl App {
    // Every nested Wasm invocation reserves the same resources as a top-level
    // command. Never wait for a slot while holding another plugin's permit.
    pub(super) fn admit(
        &self,
        guild: u64,
        plugin: &Arc<Semaphore>,
        uses: &[String],
    ) -> Result<impl Send + use<'_>> {
        let busy = |_| UserError("同時実行数の上限に達しました。".into());
        let total = self.0.slots.try_acquire().map_err(busy)?;
        let guild = self
            .guild(guild)?
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(busy)?;
        let local = plugin.clone().try_acquire_owned().map_err(busy)?;
        let external = uses
            .iter()
            .any(|id| valid_operation(id) || id == policy::RESPONSES)
            .then(|| self.0.external.try_acquire())
            .transpose()
            .map_err(busy)?;
        Ok((total, guild, local, external))
    }
}

// Owned by the store. A nested invocation has its own identity and grants,
// but shares the initiator's limits and cancellation.
pub struct Access {
    app: App,
    guild: u64,
    caller: String,
    actor: Actor,
    revision: String,
    files: Arc<Semaphore>,
    destination: Destination,
    completing: bool,
    optional_left: AtomicU8,
    budget: Arc<AtomicU8>,
}

impl Access {
    pub(super) fn new(
        app: &App,
        guild: u64,
        call: &Invocation,
        actor: &Actor,
        destination: Destination,
        completing: bool,
    ) -> Option<Self> {
        call.command
            .uses
            .iter()
            .any(|id| !policy::builtin(id))
            .then(|| Self {
                app: app.clone(),
                guild,
                actor: actor.clone(),
                caller: call.package.manifest.id.clone(),
                revision: call.revision.clone(),
                files: call.files.clone(),
                destination,
                completing,
                optional_left: AtomicU8::new(8),
                budget: Arc::new(AtomicU8::new(
                    if call.command.uses.iter().any(|s| s == policy::OPTIONAL_API) {
                        32
                    } else {
                        4
                    },
                )),
            })
    }

    fn nested(&self, target: &Installed) -> Self {
        Self {
            app: self.app.clone(),
            guild: self.guild,
            actor: self.actor.clone(),
            caller: target.package.manifest.id.clone(),
            revision: target.revision.clone(),
            files: target.files.clone(),
            destination: self.destination,
            completing: self.completing,
            optional_left: AtomicU8::new(8),
            budget: self.budget.clone(),
        }
    }

    fn current<'a>(&self, state: &'a super::Guild) -> Result<&'a Installed> {
        state
            .plugins
            .get(&self.caller)
            .filter(|p| p.saved.enabled && p.revision == self.revision)
            .context("呼び出し元の構成が変更されました")
    }

    fn provider<'a>(&self, state: &'a super::Guild, api: &str) -> Result<&'a Installed> {
        let id = self
            .current(state)?
            .saved
            .providers
            .get(api)
            .context("この API への接続は許可されていません")?;
        state
            .plugins
            .get(id)
            .filter(|p| p.saved.enabled)
            .context("提供元が停止しています")
    }

    pub(crate) fn provider_id(&self, api: &str) -> Result<String> {
        let state = self.app.guild(self.guild)?;
        Ok(self.provider(&state, api)?.saved.installation.clone())
    }

    fn charge(&self) -> Result<()> {
        ensure!(
            self.budget
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok(),
            UserError("1 回の実行で使える API 呼び出しの上限に達しました。".into())
        );
        Ok(())
    }

    pub(crate) fn describe(&self, name: &str, optional: bool) -> Result<Option<String>> {
        self.charge()?;
        let state = self.app.guild(self.guild)?;
        let op = if optional {
            self.current(&state)?;
            state
                .approved_apis(&self.caller)
                .remove(name)
                .map(|(_, op)| op)
        } else {
            let (api, _) = name.split_once('.').context("API 操作が不正です")?;
            self.provider(&state, api)?
                .package
                .manifest
                .provides
                .iter()
                .find(|op| op.matches(name))
        };
        // Compatible providers can have a different namespace. Return the callable name.
        Ok(op.map(|op| optional::contract(name, op).to_string()))
    }

    pub(crate) async fn call(
        &self,
        operation: &str,
        input: String,
        optional: bool,
    ) -> Result<Data> {
        self.charge()?;
        if valid_operation(operation) {
            let api = &self
                .app
                .0
                .host
                .official
                .as_ref()
                .context("公式 API が利用できません")?
                .api;
            ensure!(
                !self.completing || api.operations[operation].autocomplete,
                "補完中には利用できない操作です"
            );
            return api
                .call(
                    self.guild,
                    &self.caller,
                    operation,
                    input,
                    self.destination,
                    &self.files,
                )
                .await;
        }
        ensure!(input.len() <= 65536, "API の入力は 64 KiB までです");
        let arguments: serde_json::Value = serde_json::from_str(&input)?;
        ensure!(
            arguments.is_object(),
            "API の入力には JSON オブジェクトが必要です"
        );
        if operation == policy::OPTIONAL_API {
            let state = self.app.guild(self.guild)?;
            self.current(&state)?;
            return state.catalog(&self.caller);
        }
        if operation == policy::RESPONSES {
            ensure!(!self.completing, "補完中に生成はできません");
            return self
                .app
                .post_responses(self.guild, &self.caller, &self.revision, &self.actor, input)
                .await;
        }
        let (api, _) = operation.split_once('.').context("API 操作が不正です")?;
        let (package, slots, settings, access, mut changed) = {
            let state = self.app.guild(self.guild)?;
            let target = if optional {
                ensure!(!self.completing, "補完中は任意 API を実行できません");
                self.current(&state)?;
                let (provider, _) = state
                    .approved_apis(&self.caller)
                    .remove(operation)
                    .context(UserError("許可された API が見つかりません。".into()))?;
                ensure!(
                    self.optional_left
                        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                        .is_ok(),
                    UserError("任意 API の呼び出しは 8 回までです。".into())
                );
                provider
            } else {
                self.provider(&state, api)?
            };
            (
                target.package.clone(),
                target.slots.clone(),
                target.saved.settings.clone(),
                self.nested(target),
                target.changed.subscribe(),
            )
        };
        let op = package
            .manifest
            .provides
            .iter()
            .find(|op| op.matches(operation))
            .context("未提供の API 操作です")?;
        ensure!(
            !self.completing || op.output == Kind::Json,
            "補完中にファイルは利用できません"
        );
        ensure!(
            package.validators[&op.name].input.is_valid(&arguments),
            UserError(format!("{} の引数が API の定義と一致しません。", op.name))
        );
        let _permits = self.app.admit(self.guild, &slots, &op.uses)?;
        tokio::select! {
            biased;
            _=changed.changed()=> anyhow::bail!(UserError("API 提供元の設定が変更されました。".into())),
            result=self.app.0.runtime.provide(&package, op, &input, settings, access)=>result,
        }
    }
}
