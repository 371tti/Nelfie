use super::{Actor, App, Installed, Invocation, Turn, turn::Scope};
mod discord;
mod exchange;
mod optional;
use crate::{
    policy,
    runtime::Kind,
    services::{ChannelAppend, Data, Destination, UserError, valid_operation},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU8, Ordering},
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

// Keep the counters that span the entire call tree together. Passing a
// child its own budget would let a provider reset the caller's limits.
struct CallBudget {
    calls_left: AtomicU8,
    optional_left: AtomicU8,
}

// Owned by the store. A nested invocation has its own identity and grants,
// but shares the initiator's limits and cancellation.
pub struct Access {
    app: App,
    guild: u64,
    channel: Option<u64>,
    caller: String,
    pub(crate) revision: String,
    pub(crate) append: Option<ChannelAppend>,
    files: Arc<Semaphore>,
    destination: Destination,
    turn: Option<Arc<Turn>>,
    scope: Option<Scope>,
    http: Option<Arc<twilight_http::Client>>,
    exchange: exchange::Exchange,
    progress: AtomicU8,
    context_read: AtomicBool,
    expose_urls: bool,
    image_urls: Arc<BTreeMap<String, String>>,
    batch_read: AtomicBool,
    previews: AtomicU8,
    pub(crate) completing: bool,
    budget: Arc<CallBudget>,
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
            .any(|id| {
                !policy::builtin(id) || matches!(id.as_str(), policy::CONTEXT | policy::PROGRESS)
            })
            .then(|| Self {
                app: app.clone(),
                guild,
                channel: call.channel,
                caller: call.package.manifest.id.clone(),
                revision: call.revision.clone(),
                append: None,
                files: call.files.clone(),
                destination,
                turn: call.turn.clone(),
                scope: (!completing && call.command.uses.iter().any(|s| s == policy::CONTEXT))
                    .then(|| Scope::new(guild, call, actor)),
                http: call.turn.as_ref().and_then(|t| t.http.clone()),
                exchange: Default::default(),
                progress: AtomicU8::new(4),
                context_read: Default::default(),
                expose_urls: call
                    .command
                    .uses
                    .iter()
                    .any(|s| s == policy::ATTACHMENT_URLS),
                image_urls: Default::default(),
                batch_read: Default::default(),
                previews: AtomicU8::new(8),
                completing,
                budget: Arc::new(CallBudget {
                    calls_left: AtomicU8::new(
                        if call.command.uses.iter().any(|s| s == policy::OPTIONAL_API) {
                            32
                        } else {
                            4
                        },
                    ),
                    optional_left: AtomicU8::new(8),
                }),
            })
    }

    fn nested(&self, target: &Installed, optional: bool) -> Self {
        Self {
            app: self.app.clone(),
            guild: self.guild,
            channel: self.channel,
            caller: target.package.manifest.id.clone(),
            revision: target.revision.clone(),
            append: None,
            files: target.files.clone(),
            destination: self.destination,
            turn: None,
            scope: if optional { None } else { self.scope.clone() },
            http: self.http.clone(),
            exchange: Default::default(),
            progress: AtomicU8::new(0),
            context_read: Default::default(),
            expose_urls: false,
            image_urls: if optional {
                Default::default()
            } else {
                self.image_urls.clone()
            },
            batch_read: Default::default(),
            previews: AtomicU8::new(8),
            completing: self.completing,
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
                .calls_left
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

    pub(crate) fn image_ref(
        &self,
        file: &crate::services::Attachment,
    ) -> Result<Option<String>, String> {
        let scope = self
            .scope
            .as_ref()
            .ok_or("画像の利用が許可されていません。")?;
        self.previews
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .map_err(|_| "画像のプレビューは8回までです")?;
        Ok(self.app.0.images.insert(scope, &file.media, &file.bytes))
    }

    pub(crate) async fn call(
        &mut self,
        operation: &str,
        input: String,
        optional: bool,
    ) -> Result<Data> {
        ensure!(
            !self.turn.as_ref().is_some_and(|turn| turn.passive) || operation == policy::CONTEXT,
            "通常投稿の記録中は発言情報だけ取得できます"
        );
        // Staging an append is local and limited to one. Channel reads charge below.
        if !matches!(
            operation,
            policy::CONTEXT | policy::PROGRESS | policy::CHANNEL
        ) {
            self.charge()?;
        }
        if valid_operation(operation) {
            return self.call_official(operation, input).await;
        }
        // Large histories can cross a required API boundary and the Responses
        // transport. Optional tools and completion keep the smaller input budget.
        let kib = if !self.completing
            && !optional
            && (operation == policy::RESPONSES || operation.contains('/'))
        {
            1024
        } else {
            64
        };
        ensure!(input.len() <= kib << 10, "API の入力は {kib} KiB までです");
        let arguments: Value = serde_json::from_str(&input)?;
        ensure!(
            arguments.is_object(),
            "API の入力には JSON オブジェクトが必要です"
        );
        match operation {
            policy::MESSAGE | policy::PROFILE | policy::UPLOADS => {
                ensure!(!self.completing, "補完時には利用できません");
                self.discord(operation, arguments).await
            }
            policy::EXCHANGE => {
                self.attach(arguments["file"].as_str().context("file がありません")?)
            }
            policy::EXPRESSIONS => self.expression(arguments).await,
            policy::CHANNEL => self.channel_record(arguments),
            policy::CONTEXT => self.conversation_context(arguments).await,
            policy::PROGRESS => self.report_progress(arguments),
            policy::OPTIONAL_API => {
                let state = self.app.guild(self.guild)?;
                self.current(&state)?;
                state.catalog(&self.caller)
            }
            policy::RESPONSES => self.generate(arguments).await,
            _ => {
                self.call_plugin(operation, &input, arguments, optional)
                    .await
            }
        }
    }

    async fn call_official(&self, operation: &str, input: String) -> Result<Data> {
        ensure!(input.len() <= 65536, "公式 API の入力が大きすぎます");
        let input = if crate::services::is_typst(operation) {
            self.document(&input)?
        } else {
            ensure!(
                serde_json::from_str::<serde_json::Value>(&input)?.is_object(),
                "公式 API の入力が不正です"
            );
            input.into_bytes()
        };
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
        api.call(
            self.guild,
            &self.caller,
            operation,
            input,
            self.destination,
            &self.files,
        )
        .await
    }

    async fn expression(&self, arguments: Value) -> Result<Data> {
        ensure!(!self.completing, "補完中に画像は作成できません");
        let draft: super::expressions::Draft = serde_json::from_value(arguments)
            .map_err(|_| UserError("画像の変換条件が不正です。".into()))?;
        let scope = self
            .image_scope(&draft.image)
            .context(UserError("この画像の利用は許可されていません。".into()))?;
        self.app
            .0
            .images
            .materialize(&self.app.0.responses.client, scope, &draft.image)
            .await?;
        self.app
            .prepare_expression(scope, &self.revision, draft, self.destination, &self.files)
            .await
    }

    fn channel_record(&mut self, arguments: Value) -> Result<Data> {
        ensure!(!self.completing, "補完中は記録を利用できません");
        // The origin fixes the channel. The nested caller owns the records,
        // even when a different plugin initiated the request.
        let channel = self.channel.context(UserError(
            "チャンネルの記録は Discord からのみ参照できます。".into(),
        ))?;
        let state = self.app.guild(self.guild)?;
        let owner = self.current(&state)?;
        if arguments != serde_json::json!({}) {
            ensure!(
                self.append.is_none(),
                "画像の作成記録は一度だけ指定できます"
            );
            self.append = Some(serde_json::from_value(arguments)?);
            return Ok(Data::Json("null".into()));
        }
        self.charge()?;
        let record = owner.saved.records.channel(channel);
        Ok(Data::Json(serde_json::to_string(&record)?))
    }

    async fn conversation_context(&mut self, arguments: Value) -> Result<Data> {
        let scope = self.scope.as_ref().context("会話の情報を利用できません")?;
        ensure!(
            !self.context_read.swap(true, Ordering::Relaxed),
            "会話の情報は一度だけ取得できます"
        );
        let options: super::turn::ImageOptions = serde_json::from_value(arguments)?;
        if let Some(ids) = &options.history_images {
            ensure!(
                ids.len() <= super::turn::MAX_INPUT_IMAGES,
                "履歴画像が多すぎます"
            );
        }
        let mut context = if let Some(turn) = &self.turn {
            let previous = if options.restore_images && scope.private.is_none() {
                let state = self.app.guild(self.guild)?;
                self.current(&state)?
                    .saved
                    .records
                    .images
                    .get(&scope.channel)
                    .cloned()
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            self.app
                .0
                .images
                .context(scope, turn, &options, previous)
                .await?
        } else {
            serde_json::json!({"metadata":"","images":[],"omitted":[]})
        };
        let current = context["images"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str);
        let history = options.history_images.as_deref().unwrap_or_default();
        let (available, urls) = if context["passive"] == true {
            (Vec::new(), BTreeMap::new())
        } else {
            self.app
                .0
                .images
                .available(scope, current.chain(history.iter().map(String::as_str)))
        };
        let available = serde_json::to_value(available)?;
        context["available_images"] = available;
        if self.expose_urls {
            context["image_urls"] = serde_json::to_value(&urls)?;
        }
        self.image_urls = Arc::new(urls);
        Ok(Data::Json(context.to_string()))
    }

    fn report_progress(&self, arguments: Value) -> Result<Data> {
        ensure!(
            !self.completing
                && self
                    .progress
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                    .is_ok(),
            "進捗の表示は4回までです"
        );
        let text = arguments["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.chars().count() <= 200)
            .context("進捗の本文が不正です")?;
        if let Some(sender) = self.turn.as_ref().and_then(|t| t.progress.as_ref()) {
            // Progress is best-effort. A slow Discord connection must not block the final answer.
            let _ = sender.try_send(text.to_owned());
        }
        Ok(Data::Json("null".into()))
    }

    async fn generate(&self, input: Value) -> Result<Data> {
        ensure!(!self.completing, "補完中に生成はできません");
        let key = {
            let state = self.app.guild(self.guild)?;
            let provider = self.current(&state)?;
            self.app
                .0
                .storage
                .unseal(&provider.context(self.guild), &provider.saved.secrets)?
                .remove("api_key")
                .context(UserError("提供元に API キーを設定してください。".into()))?
        };
        self.app
            .post_responses(
                self.guild,
                key,
                self.scope.as_ref(),
                &self.image_urls,
                input,
            )
            .await
    }

    async fn call_plugin(
        &self,
        operation: &str,
        input: &str,
        mut arguments: Value,
        optional: bool,
    ) -> Result<Data> {
        let (api, _) = operation.split_once('.').context("API 操作が不正です")?;
        let (package, slots, settings, mut access, mut changed) = {
            let state = self.app.guild(self.guild)?;
            let target = if optional {
                ensure!(!self.completing, "補完中は任意 API を実行できません");
                self.current(&state)?;
                let (provider, _) = state
                    .approved_apis(&self.caller)
                    .remove(operation)
                    .context(UserError("許可された API が見つかりません。".into()))?;
                ensure!(
                    self.budget
                        .optional_left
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
                self.nested(target, optional),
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
        nelfie_file_refs::visit(&op.parameters, &mut arguments, &mut |id, image| {
            self.delegate(&mut access, id, image)
        })?;
        // Binary tool arguments are the sole reason to download Discord
        // images here. Provider requests carry strings, not file arguments.
        for (id, scope) in &access.exchange.images {
            self.app
                .0
                .images
                .materialize(&self.app.0.responses.client, scope, id)
                .await?;
        }
        let _permits = self.app.admit(self.guild, &slots, &op.uses)?;
        tokio::select! {
            biased;
            _ = changed.changed() => anyhow::bail!(UserError("API 提供元の設定が変更されました。".into())),
            result = self.app.0.runtime.provide(&package, op, input, settings, access) => result,
        }
    }
}
