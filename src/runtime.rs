use std::collections::{BTreeMap, HashSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use wasmtime::{
    Config, Engine, Store, StoreLimits, StoreLimitsBuilder,
    component::{Component, HasSelf, Linker},
};

use crate::app::Access;
use crate::resources::{BASE_FUEL, Limits, MAX_PREFERENCE, MAX_RECORD, Request};
use crate::services::{Attachment, Data, Playback, UserError};
use wasmtime::component::{Resource, ResourceTable};

wasmtime::component::bindgen!({
    path: "crates/sdk/wit",
    world: "plugin",
    imports: { "nelfie:plugin/services.call": async },
    exports: { default: async },
    with: {"nelfie:plugin/services.file": crate::services::File},
});
use self::nelfie::plugin::{interactions::EmbedField, services};
use twilight_model::channel::message::Embed;
use twilight_util::builder::embed::{EmbedBuilder, EmbedFieldBuilder};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    #[serde(default, skip_serializing_if = "Request::is_empty")]
    pub resources: Request,
    #[serde(default)]
    pub requires: Vec<Requirement>,
    #[serde(default)]
    pub provides: Vec<Export>,
    pub id: String,
    pub version: semver::Version,
    pub description: String,
    pub commands: Vec<Command>,
    #[serde(default)]
    pub actions: Vec<Action>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private: bool,
    pub description: String,
    pub arguments: Vec<Argument>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
}

mod api;
pub(crate) use api::{Definitions, Validators};
pub use api::{Export, Kind, Requirement};
mod options;
pub use options::Argument;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Action {
    pub name: String,
    pub fixed: bool,
    pub title: Option<String>,
    pub fields: Vec<Argument>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
}

pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn check_name(seen: &mut HashSet<String>, name: &str, description: &str) -> Result<()> {
    ensure!(
        valid_id(name) && name.len() <= 32,
        "コマンド名または引数名が不正です: {name}"
    );
    ensure!(seen.insert(name.into()), "名前が重複しています: {name}");
    ensure!(
        !description.trim().is_empty() && description.chars().count() <= 100,
        "{name} の説明を1〜100文字で指定してください"
    );
    Ok(())
}

impl Manifest {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            valid_id(&self.id) && self.version.to_string().len() <= 64,
            "パッケージの ID またはバージョンが不正です"
        );
        ensure!(
            !self.description.trim().is_empty() && self.description.chars().count() <= 500,
            "パッケージの説明を1〜500文字で指定してください"
        );
        ensure!(
            !self.commands.is_empty() || !self.provides.is_empty(),
            "コマンドか API を1件以上宣言してください"
        );
        self.validate_apis()?;
        ensure!(
            self.resources.storage_kib.is_none() || self.uses_storage(),
            "保存容量の指定には保存領域の権限が必要です"
        );
        let mut names = HashSet::new();
        for cmd in &self.commands {
            ensure!(
                !cmd.uses.iter().any(|s| s == crate::policy::TYPING)
                    || cmd.uses.iter().any(|s| s == crate::policy::MENTIONS),
                "typing にはメンション購読が必要です"
            );
            ensure!(
                !cmd.uses.iter().any(|s| s == crate::policy::ATTACHMENT_URLS)
                    || cmd.uses.iter().any(|s| s == crate::policy::CONTEXT),
                "添付画像の署名付き URL を取得するには同じコマンドに discord.context が必要です"
            );
            if cmd.uses.iter().any(|id| id == crate::policy::HISTORY) {
                ensure!(
                    !cmd.private_reply()
                        && [
                            crate::policy::MENTIONS,
                            crate::policy::CONTEXT,
                            crate::policy::CHANNEL
                        ]
                        .iter()
                        .all(|required| cmd.uses.iter().any(|s| s == required)),
                    "会話の記録には公開チャンネルのメンション購読、発言情報、チャンネル保存が必要です"
                );
            }
            if cmd.uses.iter().any(|id| id == crate::policy::WATCH) {
                ensure!(
                    !cmd.uses.iter().any(|id| matches!(
                        id.as_str(),
                        crate::policy::MENTIONS | crate::policy::VOICE
                    )),
                    "通常投稿の検知はメンション・VC と別のコマンドにしてください"
                );
            }
            let mut parts = cmd.name.split(' ');
            ensure!(
                parts.clone().count() <= 3 && parts.all(|part| valid_id(part) && part.len() <= 32),
                "コマンドのパスが不正です: /{}",
                cmd.name
            );
            ensure!(
                names.insert(&cmd.name),
                "コマンドが重複しています: /{}",
                cmd.name
            );
            ensure!(
                !cmd.description.trim().is_empty() && cmd.description.chars().count() <= 100,
                "/{} の説明を1〜100文字で指定してください",
                cmd.name
            );
            ensure!(cmd.arguments.len() <= 25, "引数が多すぎます");
            let mut args = HashSet::new();
            for arg in &cmd.arguments {
                check_name(&mut args, &arg.name, &arg.description)?;
                arg.validate_definition()?;
            }
        }
        let mut actions = HashSet::new();
        for action in &self.actions {
            ensure!(
                (1..=64).contains(&action.name.len())
                    && action
                        .name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
                    && actions.insert(&action.name),
                "操作 ID が不正または重複しています: {}",
                action.name
            );
            let mut scopes = HashSet::new();
            for id in &action.uses {
                ensure!(
                    matches!(id.as_str(), crate::policy::CHANNEL | crate::policy::ACTOR)
                        && scopes.insert(id),
                    "ボタン・フォームの権限が不正または重複しています: {id}"
                );
            }
            if let Some(title) = &action.title {
                ensure!(
                    !title.trim().is_empty()
                        && title.encode_utf16().count() <= 45
                        && (1..=5).contains(&action.fields.len()),
                    "フォームのタイトルは1〜45文字、入力欄は1〜5件です"
                );
                let mut fields = HashSet::new();
                for field in &action.fields {
                    check_name(&mut fields, &field.name, &field.description)?;
                    field.validate_definition()?;
                    ensure!(
                        !field.autocomplete
                            && field.choices.is_empty()
                            && field.kind == "string"
                            && field.description.encode_utf16().count() <= 45,
                        "フォームの入力欄には文字列と45文字以内のラベルを指定してください"
                    );
                }
            } else {
                ensure!(
                    action.fields.is_empty(),
                    "ボタンの処理には Context のみ指定できます"
                );
            }
        }
        crate::discord::definitions(&self.commands, &BTreeMap::new())?;
        Ok(())
    }
}

impl Command {
    pub(crate) fn private_reply(&self) -> bool {
        self.private || self.uses.iter().any(|op| op == crate::policy::PERSONAL)
    }

    pub fn root(&self) -> &str {
        self.name.split(' ').next().unwrap()
    }

    pub fn registered_name(&self, aliases: &BTreeMap<String, String>) -> String {
        let root = self.root();
        match aliases.get(root) {
            Some(alias) => format!("{alias}{}", &self.name[root.len()..]),
            None => self.name.clone(),
        }
    }

    fn validate(&self, args: &BTreeMap<String, String>) -> Result<()> {
        for (name, value) in args {
            let arg = self
                .arguments
                .iter()
                .find(|a| &a.name == name)
                .with_context(|| format!("未定義の引数: {name}"))?;
            arg.validate_value(value)?;
        }
        for arg in self.arguments.iter().filter(|a| a.required) {
            ensure!(args.contains_key(&arg.name), "必須の引数: {}", arg.name);
        }
        Ok(())
    }
}

pub use self::nelfie::plugin::interactions::{Button, Presentation};

pub type DisplayHint = std::sync::Arc<std::sync::OnceLock<Presentation>>;

pub enum VoiceAction {
    Listen { announcements: bool, replies: bool },
    Leave,
}

pub enum Output {
    Embed(Box<Embed>, Vec<Button>),
    Text(String, Vec<Button>),
    Attachments(Vec<Attachment>),
    Playback(Playback),
    Choices(Vec<(String, String)>),
    Preference(String, String),
    SavePersonal(String, Box<Output>, Option<String>),
    SaveChannel(String, Box<Output>, Option<String>),
    Mentions(bool, String),
    Watch(bool, String),
    Voice(VoiceAction),
    Ignore,
}

#[derive(Default)]
pub struct Input {
    pub actor: Option<u64>,
    pub args: BTreeMap<String, String>,
    pub settings: BTreeMap<String, String>,
    pub ms: Option<u64>,
    pub preference: Option<String>,
    pub message: Option<String>,
    pub personal: Option<String>,
    pub channel: Option<String>,
    pub can_manage: bool,
    pub mentions_enabled: bool,
    pub watching: bool,
    pub passive: bool,
    pub focused: Option<String>,
    pub state: String,
    pub display: Option<DisplayHint>,
}

struct Host {
    actor: Option<u64>,
    display: Option<DisplayHint>,
    announcements: bool,
    replies: bool,
    watching: bool,
    watch_change: Option<bool>,
    passive: bool,
    record: Option<String>,
    embed: Option<Box<Embed>>,
    buttons: Vec<Button>,
    state: String,
    limits: StoreLimits,
    started: std::time::Instant,
    files: ResourceTable,
    access: Option<Access>,
    allowed: Vec<String>,
    preference: Option<String>,
    failure: Option<UserError>,
}

fn guest_error(host: &mut Host, message: String) -> anyhow::Error {
    if let Some(failure) = host.failure.take().filter(|e| e.0 == message) {
        return failure.into();
    }
    if message.trim().is_empty() || message.len() > 8192 {
        return anyhow::anyhow!("プラグインが不正なエラーを返しました");
    }
    anyhow::Error::msg(message)
}

impl Host {
    // Preserve the original provider across nested calls and Chat draft selection.
    fn validate_creation(&self, attachment: bool) -> Result<()> {
        if self.access.as_ref().is_some_and(|a| a.append.is_some()) {
            ensure!(
                attachment && !self.buttons.is_empty(),
                "作成記録には編集可能な画像が必要です"
            );
        }
        Ok(())
    }

    fn take_output(
        &mut self,
        file: Resource<File>,
        package: &crate::package::Package,
        operation: Option<&str>,
    ) -> Result<File> {
        let mut output = self.files.delete(file)?;
        if !self.buttons.is_empty() {
            let File::Attachment(image) = &mut output else {
                anyhow::bail!("音声は再描画できません")
            };
            ensure!(
                image.media == "image/png" && image.expression.is_none() && image.redraw.is_none(),
                "編集できるのは通常の PNG だけです"
            );
            let name = self.buttons[0].action.split('#').next().unwrap();
            let op = package
                .manifest
                .provides
                .iter()
                .find(|op| op.name == name && op.output == Kind::File)
                .context("再描画には自分のファイル API が必要です")?;
            ensure!(
                operation.is_none_or(|n| n == name)
                    && op.uses.iter().all(|s| self.allowed.contains(s)),
                "再描画で別の API や追加権限を指定できません"
            );
            for b in &self.buttons {
                ensure!(
                    b.everyone == self.buttons[0].everyone
                        && b.ttl_seconds == 300
                        && b.action.split('#').next() == Some(name)
                        && package.validators[name]
                            .input
                            .is_valid(&serde_json::from_str(&b.state)?),
                    "再描画の操作または引数が不正です"
                );
            }
            let access = self
                .access
                .as_mut()
                .context("再描画の実行権限がありません")?;
            image.redraw = Some(Box::new(crate::services::Redraw {
                provider: package.manifest.id.clone(),
                revision: access.revision.clone(),
                append: access.append.take(),
                buttons: std::mem::take(&mut self.buttons),
            }));
        }
        Ok(output)
    }
}

impl services::HostFile for Host {
    fn drop(&mut self, file: Resource<File>) -> wasmtime::Result<()> {
        self.files.delete(file)?;
        Ok(())
    }
}

impl Host {
    fn optional(&self, name: &str) -> bool {
        name.split_once('.')
            .is_some_and(|(api, method)| api::valid_api(api) && valid_id(method))
            && self
                .allowed
                .iter()
                .any(|s| s == crate::policy::OPTIONAL_API)
    }

    fn exchange(&self) -> Result<&Access, String> {
        if !self.allowed.iter().any(|id| id == crate::policy::EXCHANGE) {
            return Err("ファイル交換が許可されていません。".into());
        }
        self.access
            .as_ref()
            .ok_or("ファイル交換を利用できません。".into())
    }
}

impl services::Host for Host {
    fn put_file(
        &mut self,
        filename: String,
        media: String,
        bytes: Vec<u8>,
    ) -> Result<String, String> {
        self.exchange()?.put_file(filename, media, bytes)
    }
    fn read_file(&mut self, reference: String) -> Result<Vec<u8>, String> {
        self.exchange()?.read_file(&reference)
    }
    fn file_ref(&mut self, file: Resource<File>) -> Result<String, String> {
        let File::Attachment(file) = self.files.get(&file).map_err(|_| "添付がありません")?
        else {
            return Err("添付ではありません".into());
        };
        self.exchange()?.put_file(
            file.filename.clone(),
            file.media.clone(),
            file.bytes.clone(),
        )
    }

    fn image_ref(&mut self, file: Resource<File>) -> Result<Option<String>, String> {
        let File::Attachment(image) = self.files.get(&file).map_err(|_| "添付がありません")?
        else {
            return Err("添付ではありません".into());
        };
        self.access
            .as_ref()
            .ok_or("連携先がありません")?
            .image_ref(image)
    }

    fn caption(&mut self, file: Resource<File>, text: String) -> Result<(), String> {
        let File::Attachment(attachment) =
            self.files.get_mut(&file).map_err(|_| "添付がありません")?
        else {
            return Err("添付ではありません".into());
        };
        if text.trim().is_empty() || text.encode_utf16().count() > 2000 {
            return Err("添付の本文は 1〜2000 文字で入力してください。".into());
        }
        attachment.caption = Some(text);
        Ok(())
    }

    fn stage_preference(&mut self, value: String) -> Result<(), String> {
        if !self.allowed.iter().any(|op| op == crate::policy::SETTINGS) {
            return Err("個人設定の利用が許可されていません。".into());
        }
        if value.len() > MAX_PREFERENCE || self.preference.is_some() {
            let message = "個人設定は 16 KiB 以内で 1 回だけ保存できます。";
            self.failure = Some(UserError(message.into()));
            return Err(message.into());
        }
        self.preference = Some(value);
        Ok(())
    }

    fn describe(&mut self, operation: String) -> Result<Option<String>, String> {
        let optional = !self.allowed.contains(&operation);
        if !operation.contains('/') || (optional && !self.optional(&operation)) {
            return Ok(None);
        }
        self.access
            .as_ref()
            .ok_or("連携先がありません")?
            .describe(&operation, optional)
            .map_err(|e| e.to_string())
    }

    fn provider_id(&mut self, api: String) -> Result<String, String> {
        if !self
            .allowed
            .iter()
            .any(|op| op.split_once('.').is_some_and(|(name, _)| name == api))
        {
            return Err("この API は許可されていません".into());
        }
        self.access
            .as_ref()
            .ok_or("連携先がありません")?
            .provider_id(&api)
            .map_err(|e| e.to_string())
    }

    async fn call(&mut self, operation: String, input: String) -> Result<services::Output, String> {
        let optional = !self.allowed.contains(&operation);
        if optional && !self.optional(&operation) {
            return Err("この操作は許可されていません".into());
        }
        let Some(access) = &mut self.access else {
            return Err(format!(
                "ローカル試行では API を呼び出せません ({operation})"
            ));
        };
        match access.call(&operation, input, optional).await {
            Ok(Data::Json(text)) => Ok(services::Output::Json(text)),
            Ok(Data::File(file)) => self
                .files
                .push(file)
                .map(services::Output::Attachment)
                .map_err(|_| "ファイルを保持できません".into()),
            Err(error) => {
                let public = error.downcast::<UserError>().unwrap_or_else(|e| {
                    eprintln!("API {operation} の実行に失敗しました。{e}");
                    UserError(format!("API `{operation}` の処理に失敗しました。"))
                });
                let message = public.to_string();
                self.failure = Some(public);
                Err(message)
            }
        }
    }
}

impl self::nelfie::plugin::interactions::Host for Host {
    fn watch_messages(&mut self, enabled: Option<bool>) -> Result<bool, String> {
        if !self.allowed.iter().any(|id| id == crate::policy::WATCH) {
            return Err("通常投稿の検知権限がありません".into());
        }
        if let Some(enabled) = enabled {
            self.watch_change = Some(enabled);
        }
        Ok(self.watch_change.unwrap_or(self.watching))
    }

    fn actor_id(&mut self) -> Result<Option<u64>, String> {
        if !self.allowed.iter().any(|id| id == crate::policy::ACTOR) {
            return Err("操作したユーザーの ID を取得する権限がありません".into());
        }
        Ok(self.actor)
    }

    fn state(&mut self) -> String {
        self.state.clone()
    }

    fn present(&mut self, style: Presentation) -> Result<(), String> {
        let (Presentation::Subtext(text) | Presentation::Notice(text)) = &style;
        if text.trim().is_empty()
            || text.chars().any(char::is_control)
            || text.encode_utf16().count() > 160
        {
            return Err("表示用の文は改行を含まない1〜160文字で指定してください".into());
        }
        if let Some(display) = &self.display {
            display
                .set(style)
                .map_err(|_| "応答形式は1回だけ指定できます")?;
        }
        Ok(())
    }

    fn record_channel(&mut self, value: String) -> Result<(), String> {
        if !self.passive || self.record.is_some() {
            return Err("通常投稿の記録時に1回だけ保存できます。".into());
        }
        check_record(&value).map_err(|e| e.to_string())?;
        self.record = Some(value);
        Ok(())
    }

    fn enable_replies(&mut self) {
        // Only consumed by Listen, after checking discord.voice and discord.messages.read.
        self.replies = true;
    }

    fn enable_announcements(&mut self) -> Result<(), String> {
        if !self
            .allowed
            .iter()
            .any(|s| s == crate::policy::ANNOUNCEMENTS)
        {
            return Err("VC 通知の読み上げが許可されていません".into());
        }
        self.announcements = true;
        Ok(())
    }

    fn set_embed(
        &mut self,
        title: String,
        color: u32,
        fields: Vec<EmbedField>,
    ) -> Result<(), String> {
        if self.embed.is_some()
            || title.trim().is_empty()
            || fields
                .iter()
                .any(|f| f.name.trim().is_empty() || f.value.trim().is_empty())
        {
            return Err("埋め込みは1件のみ指定でき、タイトル・項目名・値は必須です".into());
        }
        let mut embed = EmbedBuilder::new().title(title).color(color);
        for field in fields {
            let item = EmbedFieldBuilder::new(field.name, field.value);
            embed = embed.field(if field.inline { item.inline() } else { item });
        }
        self.embed = Some(Box::new(embed.build()));
        Ok(())
    }

    fn add_button(&mut self, item: Button) -> Result<(), String> {
        if self.buttons.len() >= 5
            || item.label.trim().is_empty()
            || item.label.encode_utf16().count() > 80
            || item.state.len() > 1024
            || item.action.len() > 64
            || item.ttl_seconds == 0
        {
            return Err("ボタンの数、表示名、状態または有効期限が不正です".into());
        }
        self.buttons.push(item);
        Ok(())
    }
}

impl wasi::clocks::wall_clock::Host for Host {
    fn now(&mut self) -> wasi::clocks::wall_clock::Datetime {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system clock before Unix epoch");
        wasi::clocks::wall_clock::Datetime {
            seconds: elapsed.as_secs(),
            nanoseconds: elapsed.subsec_nanos(),
        }
    }
}
impl wasi::clocks::monotonic_clock::Host for Host {
    fn now(&mut self) -> u64 {
        self.started.elapsed().as_nanos() as u64
    }
}

impl wasi::random::random::Host for Host {
    fn get_random_u64(&mut self) -> u64 {
        rand::random()
    }
}

#[derive(Clone)]
pub struct Runtime(Engine, Limits);

fn check_record(data: &str) -> Result<()> {
    ensure!(
        data.len() <= MAX_RECORD,
        UserError("保存データは 1 件 512 KiB までです。".into())
    );
    Ok(())
}

fn execution_error(error: wasmtime::Error) -> anyhow::Error {
    if matches!(
        error.downcast_ref::<wasmtime::Trap>(),
        Some(wasmtime::Trap::OutOfFuel)
    ) {
        UserError("プラグインの計算量が上限に達しました。".into()).into()
    } else {
        error.into()
    }
}

impl Runtime {
    pub fn new() -> Result<Self> {
        Self::with_limits(Limits::default())
    }

    pub(crate) fn with_limits(limits: Limits) -> Result<Self> {
        let mut config = Config::new();
        config
            .consume_fuel(true)
            .wasm_component_model(true)
            .wasm_multi_memory(false);
        Ok(Self(Engine::new(&config)?, limits))
    }

    async fn instance(&self, component: &Component, fuel: u64) -> Result<(Store<Host>, Plugin)> {
        let limits = StoreLimitsBuilder::new()
            .memory_size(32 << 20)
            .table_elements(16384)
            .instances(16)
            .memories(1)
            .tables(4)
            .build();
        let mut store = Store::new(
            &self.0,
            Host {
                limits,
                files: ResourceTable::new(),
                access: None,
                display: None,
                announcements: false,
                replies: false,
                watching: false,
                watch_change: None,
                passive: false,
                record: None,
                actor: None,
                allowed: Vec::new(),
                preference: None,
                failure: None,
                buttons: Vec::new(),
                embed: None,
                state: String::new(),
                started: std::time::Instant::now(),
            },
        );
        store.limiter(|s| &mut s.limits);
        store.set_fuel(fuel)?;
        store.fuel_async_yield_interval(Some(100_000))?;
        let mut linker = Linker::new(&self.0);
        Plugin::add_to_linker::<_, HasSelf<_>>(&mut linker, |host| host)?;
        let guest = Plugin::instantiate_async(&mut store, component, &linker)
            .await
            .map_err(execution_error)?;
        Ok((store, guest))
    }

    pub fn load(&self, bytes: &[u8]) -> Result<(Component, Manifest)> {
        let component = Component::new(&self.0, bytes)?;
        // Package inspection is synchronous. Instantiation and manifest have no I/O access.
        let json = pollster::block_on(async {
            let (mut store, guest) = self.instance(&component, BASE_FUEL).await?;
            Ok::<_, anyhow::Error>(guest.call_manifest(&mut store).await?)
        })?;
        ensure!(json.len() <= 65536, "マニフェストが大きすぎます");
        let manifest: Manifest = serde_json::from_str(&json)?;
        manifest.validate()?;
        Ok((component, manifest))
    }

    pub(crate) async fn provide(
        &self,
        package: &crate::package::Package,
        op: &Export,
        input: &str,
        settings: BTreeMap<String, String>,
        access: Access,
    ) -> Result<Data> {
        let budget = self.1.budget(&package.manifest);
        ensure!(!budget.exceeded(), "Bot のリソース上限を超えています");
        let fuel = budget.execution_fuel(access.completing, 0, input.len());
        let (mut store, guest) = self.instance(&package.component, fuel).await?;
        store.data_mut().allowed = op.uses.clone();
        store.data_mut().access = Some(access);
        let output = guest
            .call_provide(
                &mut store,
                &op.name,
                input,
                &settings.into_iter().collect::<Vec<_>>(),
            )
            .await
            .map_err(execution_error)?
            .map_err(|message| guest_error(store.data_mut(), message))?;
        store
            .data()
            .validate_creation(matches!(output, services::Output::Attachment(_)))?;
        match (op.output, output) {
            (Kind::Json, services::Output::Json(value)) => {
                ensure!(
                    value.len() <= crate::services::MAX_JSON,
                    "連携先の応答が大きすぎます"
                );
                let schema = package.validators[&op.name].result.as_ref().unwrap();
                ensure!(
                    schema.is_valid(&serde_json::from_str(&value)?),
                    UserError(format!("{} の応答が API の定義と一致しません。", op.name))
                );
                Ok(Data::Json(value))
            }
            (Kind::File, services::Output::Attachment(file)) => Ok(Data::File(
                store
                    .data_mut()
                    .take_output(file, package, Some(&op.name))?,
            )),
            _ => anyhow::bail!("連携先の応答形式が宣言と一致しません"),
        }
    }

    pub async fn invoke(
        &self,
        package: &crate::package::Package,
        command: &Command,
        input: Input,
        access: Option<Access>,
    ) -> Result<Output> {
        let focused = if let Some(field) = &input.focused {
            let arg = command
                .arguments
                .iter()
                .find(|a| a.name == *field && a.autocomplete)
                .context("この引数は補完できません")?;
            ensure!(
                input.args.contains_key(field)
                    && input.args.iter().all(|(k, v)| v.chars().count() <= 6000
                        && command.arguments.iter().any(|a| &a.name == k)),
                "補完対象が不正です"
            );
            Some(arg)
        } else {
            command.validate(&input.args)?;
            None
        };
        let request = CommandRequest {
            command: command.name.clone(),
            arguments: input.args.into_iter().collect(),
            settings: input.settings.into_iter().collect(),
            initial_response_ms: input.ms,
            preference: input.preference,
            message: input.message,
            personal: input.personal,
            channel: input.channel,
            can_manage: input.can_manage,
            mentions_enabled: input.mentions_enabled,
        };
        let budget = self.1.budget(&package.manifest);
        ensure!(!budget.exceeded(), "Bot のリソース上限を超えています");
        let chars = request
            .message
            .iter()
            .chain(request.arguments.iter().map(|(_, v)| v))
            .flat_map(|s| s.chars())
            .take(4000)
            .count();
        let loaded = [&request.personal, &request.channel, &request.preference]
            .into_iter()
            .flatten()
            .map(String::len)
            .sum();
        let fuel = budget.execution_fuel(focused.is_some(), chars as u64, loaded);
        let (mut store, guest) = self.instance(&package.component, fuel).await?;
        let host = store.data_mut();
        host.actor = input.actor;
        host.watching = input.watching;
        host.passive = input.passive;
        host.state = input.state;
        host.display = input.display;
        host.allowed = command.uses.clone();
        host.access = access;
        if let Some(arg) = focused {
            let choices = guest
                .call_complete(&mut store, &request, &arg.name)
                .await
                .map_err(execution_error)?
                .map_err(anyhow::Error::msg)?;
            ensure!(choices.len() <= 25, "補完候補は25件までです");
            for (name, value) in &choices {
                ensure!(
                    !name.trim().is_empty() && name.chars().count() <= 100,
                    "補完候補の名前が不正です"
                );
                arg.validate_choice(value)?;
            }
            return Ok(Output::Choices(choices));
        }
        let output = guest
            .call_handle(&mut store, &request)
            .await
            .map_err(execution_error)?
            .map_err(|message| guest_error(store.data_mut(), message))?;
        let host = store.data_mut();
        host.validate_creation(matches!(output, CommandResponse::Attachment(_)))?;
        let allowed = |op: &str| command.uses.iter().any(|id| id == op);
        ensure!(
            request.message.is_none() || host.buttons.is_empty(),
            "投稿への応答にはボタンを付けられません"
        );
        if host.passive {
            ensure!(
                allowed(crate::policy::HISTORY)
                    && matches!(output, CommandResponse::Ignore)
                    && host.preference.is_none()
                    && host.embed.is_none(),
                "通常投稿の記録中は応答できません"
            );
            return Ok(match host.record.take() {
                Some(record) => Output::SaveChannel(record, Box::new(Output::Ignore), None),
                None => Output::Ignore,
            });
        }
        let preference = host.preference.take();
        ensure!(
            preference.is_none()
                || matches!(
                    output,
                    CommandResponse::SavePersonal(_) | CommandResponse::SaveChannel(_)
                ),
            "個人設定の同時保存には保存対象の応答が必要です"
        );
        if request.message.is_some() && allowed(crate::policy::WATCH) {
            ensure!(
                matches!(
                    output,
                    CommandResponse::Text(_)
                        | CommandResponse::Ignore
                        | CommandResponse::SaveChannel((_, SavedReply::Text(_)))
                ),
                "投稿の検知にはテキスト・埋め込み・無応答のいずれかを指定してください"
            );
        }
        let valid_text = |s: &str| !s.trim().is_empty() && s.encode_utf16().count() <= 2000;
        if let Some(enabled) = host.watch_change {
            ensure!(
                request.can_manage
                    && request.message.is_none()
                    && command.arguments.is_empty()
                    && host.embed.is_none()
                    && host.buttons.is_empty(),
                "通常投稿の検知設定は管理者用コマンドで変更してください"
            );
            let CommandResponse::Text(text) = output else {
                anyhow::bail!("検知の設定にはテキストで応答してください")
            };
            ensure!(valid_text(&text), "応答が不正です");
            return Ok(Output::Watch(enabled, text));
        }
        if let Some(mut embed) = host.embed.take() {
            let (text, record) = match output {
                CommandResponse::Text(text) => (text, None),
                CommandResponse::SaveChannel((data, SavedReply::Text(text)))
                    if allowed(crate::policy::CHANNEL) =>
                {
                    check_record(&data)?;
                    (text, Some(data))
                }
                _ => anyhow::bail!("埋め込みの応答形式または保存データが不正です"),
            };
            if !text.is_empty() {
                embed.description = Some(text);
            }
            twilight_validate::embed::embed(&embed)?;
            let reply = Output::Embed(embed, std::mem::take(&mut host.buttons));
            return Ok(match record {
                Some(data) => Output::SaveChannel(data, Box::new(reply), preference),
                None => reply,
            });
        }
        let mut saved_reply = |value: &str, reply: SavedReply| -> Result<Box<Output>> {
            check_record(value)?;
            ensure!(host.buttons.is_empty(), "保存時の応答が不正です");
            Ok(Box::new(match reply {
                SavedReply::Text(text) if valid_text(&text) => Output::Text(text, vec![]),
                SavedReply::Attachments(files) if (1..=8).contains(&files.len()) => {
                    Output::Attachments(
                        files
                            .into_iter()
                            .map(|file| match host.files.delete(file)? {
                                File::Attachment(file) => Ok(file),
                                File::Playback(_) => {
                                    anyhow::bail!("音声ストリームは添付できません")
                                }
                            })
                            .collect::<Result<_, _>>()?,
                    )
                }
                _ => anyhow::bail!("応答が不正です"),
            }))
        };
        match output {
            CommandResponse::Preference((value, text)) if allowed(crate::policy::SETTINGS) => {
                ensure!(
                    value.len() <= MAX_PREFERENCE,
                    UserError("個人設定は 16 KiB までです。".into())
                );
                ensure!(valid_text(&text), "応答が不正です");
                Ok(Output::Preference(value, text))
            }
            CommandResponse::SavePersonal((value, reply)) if allowed(crate::policy::PERSONAL) => {
                let result = saved_reply(&value, reply)?;
                Ok(Output::SavePersonal(value, result, preference))
            }
            CommandResponse::SaveChannel((value, reply)) if allowed(crate::policy::CHANNEL) => {
                let result = saved_reply(&value, reply)?;
                Ok(Output::SaveChannel(value, result, preference))
            }
            CommandResponse::Mentions((enabled, text))
                if allowed(crate::policy::MENTIONS)
                    && request.can_manage
                    && request.message.is_none()
                    && command.arguments.is_empty() =>
            {
                ensure!(valid_text(&text), "応答が不正です");
                Ok(Output::Mentions(enabled, text))
            }
            CommandResponse::Listen
                if allowed(crate::policy::VOICE)
                    && allowed(crate::policy::READ)
                    && command.arguments.is_empty() =>
            {
                Ok(Output::Voice(VoiceAction::Listen {
                    announcements: host.announcements,
                    replies: host.replies,
                }))
            }
            CommandResponse::Leave if allowed(crate::policy::VOICE) => {
                Ok(Output::Voice(VoiceAction::Leave))
            }
            CommandResponse::Ignore if request.message.is_some() => Ok(Output::Ignore),
            CommandResponse::Text(text) => {
                ensure!(valid_text(&text), "応答は1〜2000文字で返してください");
                Ok(Output::Text(text, std::mem::take(&mut host.buttons)))
            }
            CommandResponse::Attachment(file) => {
                Ok(match host.take_output(file, package, None)? {
                    File::Attachment(file) => Output::Attachments(vec![file]),
                    File::Playback(audio) => Output::Playback(audio),
                })
            }
            _ => anyhow::bail!("この操作は許可されていません"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_unregistrable_command_trees() {
        let validate = |paths: Vec<&str>| {
            Manifest {
                resources: Request::default(),
                actions: vec![],
                requires: vec![],
                provides: vec![],
                id: "test".into(),
                version: semver::Version::new(1, 0, 0),
                description: "test".into(),
                commands: paths
                    .iter()
                    .map(|name| Command {
                        private: false,
                        name: name.to_string(),
                        description: "test".into(),
                        arguments: vec![],
                        uses: vec![],
                    })
                    .collect(),
            }
            .validate()
        };
        for paths in [
            vec!["chat", "chat ask"],
            vec!["chat model", "chat model list"],
            vec!["chat model list all"],
            vec!["chat  ask"],
            vec!["chat ask", "chat ask"],
        ] {
            assert!(validate(paths.clone()).is_err(), "{paths:?}");
        }
        let many: Vec<_> = (0..26).map(|i| format!("chat model item{i}")).collect();
        assert!(validate(many.iter().map(String::as_str).collect()).is_err());
    }

    #[test]
    fn signed_attachment_urls_require_context_on_the_same_command() {
        use crate::policy;

        let mut m: Manifest = serde_json::from_value(serde_json::json!({
            "id":"reader","version":"1.0.0","description":"reader",
            "commands":[
                {"name":"ask","description":"ask","arguments":[],"uses":[policy::ATTACHMENT_URLS]},
                {"name":"info","description":"info","arguments":[],"uses":[policy::CONTEXT]}
            ],
            "provides":[{"name":"reader/text@1.generate","description":"generate",
                "parameters":{"type":"object"},"result":{"type":"object"},
                "uses":[policy::RESPONSES],"discoverable":false,"output":"json"}]
        }))
        .unwrap();
        assert!(m.validate().is_err());
        m.commands[0].uses.push(policy::CONTEXT.into());
        m.validate().unwrap();
        assert_eq!(policy::permissions(&m).scopes[policy::ATTACHMENT_URLS], 3);
        m.provides[0].uses.push(policy::ATTACHMENT_URLS.into());
        assert!(m.validate().is_err());
    }

    #[test]
    fn an_export_cannot_claim_another_plugins_id_or_shadow_a_binding() {
        let mut m: Manifest = serde_json::from_value(serde_json::json!({
            "id":"synth","version":"1.0.0","description":"synth","commands":[],
            "provides":[{"name":"voicevox/speech@1.speakers","description":"List voices",
                "parameters":{"type":"object"},"result":{"type":"array"},
                "uses":[],"discoverable":false,"output":"json"}]
        }))
        .unwrap();
        assert!(m.validate().is_err());
        m.provides[0].name = "synth/speech@1.speakers".into();
        m.provides[0].implements = Some("voicevox/speech@1".into());
        m.validate().unwrap();
        let mut duplicate = m.provides[0].clone();
        duplicate.name = "synth/alternate@1.speakers".into();
        m.provides.push(duplicate);
        assert!(m.validate().is_err());
    }

    #[test]
    fn validate_at_host_boundary() {
        let arg = Argument {
            name: "n".into(),
            description: "個数".into(),
            kind: "integer".into(),
            required: true,
            ..Default::default()
        };
        let c = Command {
            private: false,
            name: "roll".into(),
            description: "振る".into(),
            arguments: vec![arg],
            uses: vec![],
        };
        assert!(c.validate(&BTreeMap::new()).is_err());
        assert!(
            c.validate(&BTreeMap::from([("n".into(), "1.5".into())]))
                .is_err()
        );
        assert!(
            c.validate(&BTreeMap::from([("n".into(), "42".into())]))
                .is_ok()
        );
        let m = Manifest {
            resources: Request::default(),
            actions: vec![],
            requires: vec![],
            provides: vec![],
            id: "roll".into(),
            version: semver::Version::new(1, 0, 0),
            description: "test".into(),
            commands: vec![c.clone(), c],
        };
        assert!(m.validate().is_err());
    }
}
