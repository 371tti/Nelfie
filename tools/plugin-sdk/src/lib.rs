//! Small typed helpers for writing idiomatic Nelfie Plugins.

use std::collections::BTreeSet;
use std::future::Future;
use std::time::Duration;

#[derive(Debug, Eq, PartialEq)]
pub enum PageError<E> {
    Fetch(E),
    CursorCycle,
    LimitExceeded,
}

pub const DEFAULT_PAGE_SIZE: u16 = 100;
pub const DEFAULT_MAX_PAGES: usize = 64;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PluginId(String);

impl PluginId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PluginId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PluginIdentity {
    pub id: PluginId,
    pub version: String,
    pub wasm_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GuildPlugin {
    pub identity: PluginIdentity,
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub command_root: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeInfo {
    pub version: String,
    pub os: String,
    pub arch: String,
    pub uptime: Duration,
}

macro_rules! snowflake_id {
    ($($name:ident),+ $(,)?) => {$ (
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(u64);

        impl $name {
            pub const fn new(value: u64) -> Self { Self(value) }
            pub const fn get(self) -> u64 { self.0 }
        }

        impl From<u64> for $name {
            fn from(value: u64) -> Self { Self(value) }
        }

        impl From<$name> for u64 {
            fn from(value: $name) -> Self { value.0 }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fmt(formatter)
            }
        }
    )+};
}

snowflake_id!(
    GuildId,
    ChannelId,
    MessageId,
    UserId,
    RoleId,
    AttachmentId,
    StickerId
);

/// Wraps the common WASI clock operations used by Plugins.
#[macro_export]
macro_rules! clock_api {
    ($name:ident, $system_now:path, $monotonic_now:path, $wait_for:path) => {
        pub struct $name;

        impl $name {
            pub fn unix_seconds() -> u64 {
                u64::try_from(($system_now)().seconds).unwrap_or_default()
            }

            pub fn unix_millis() -> u64 {
                let now = ($system_now)();
                u64::try_from(now.seconds)
                    .unwrap_or_default()
                    .saturating_mul(1_000)
                    .saturating_add(u64::from(now.nanoseconds / 1_000_000))
            }

            pub fn monotonic_ns() -> u64 {
                ($monotonic_now)()
            }

            pub fn elapsed_ms(start: u64) -> u64 {
                Self::monotonic_ns().saturating_sub(start) / 1_000_000
            }

            pub async fn sleep(duration: std::time::Duration) {
                let nanos = duration.as_nanos().min(u128::from(u64::MAX)) as u64;
                ($wait_for)(nanos).await
            }
        }
    };
}

/// Builds a bounded, resource-safe WASI HTTP client around standard WASI 0.3 bindings.
#[macro_export]
macro_rules! wasi_http_api {
    ($module:ident) => {
        pub mod $module {
            use wasip3::http::types::{ErrorCode, Fields, Method, Request, Response, Scheme};

            pub struct Reply {
                pub status: u16,
                pub headers: Fields,
                pub bytes: Vec<u8>,
            }

            /// HTTP metadata with a bounded, incremental response-body reader.
            pub struct StreamReply {
                pub status: u16,
                pub headers: Fields,
                pub body: ResponseBody,
            }

            /// Reads response bytes without collecting the full body.
            pub struct ResponseBody {
                stream: Option<wit_bindgen::StreamReader<u8>>,
                trailers: Option<wit_bindgen::FutureReader<Result<Option<Fields>, ErrorCode>>>,
                received: usize,
                limit: usize,
            }

            impl ResponseBody {
                /// Returns the next bounded chunk. EOF also awaits HTTP trailers.
                pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, Error> {
                    let Some(stream) = &mut self.stream else {
                        return Ok(None);
                    };
                    loop {
                        let (result, chunk) = stream.read(Vec::with_capacity(8_192)).await;
                        match result {
                            wit_bindgen::StreamResult::Complete(_) if chunk.is_empty() => continue,
                            wit_bindgen::StreamResult::Complete(_) => {
                                if chunk.len() > self.limit.saturating_sub(self.received) {
                                    return Err(Error::LimitExceeded);
                                }
                                self.received += chunk.len();
                                return Ok(Some(chunk));
                            }
                            wit_bindgen::StreamResult::Dropped => {
                                self.stream = None;
                                if let Some(trailers) = self.trailers.take() {
                                    trailers.await.map_err(Error::Body)?;
                                }
                                return Ok(None);
                            }
                            wit_bindgen::StreamResult::Cancelled => {
                                return Err(Error::Body(ErrorCode::InternalError(None)));
                            }
                        }
                    }
                }

                /// Collects a response only when the caller explicitly needs its full body.
                pub async fn collect(mut self) -> Result<Vec<u8>, Error> {
                    let mut bytes = Vec::new();
                    while let Some(chunk) = self.next_chunk().await? {
                        bytes.extend(chunk);
                    }
                    Ok(bytes)
                }
            }

            pub enum Error {
                Request,
                Send(ErrorCode),
                Body(ErrorCode),
                LimitExceeded,
            }

            pub async fn send_stream(
                method: Method,
                url: $crate::__private::Url,
                headers: Fields,
                body: Option<Vec<u8>>,
                max_request_bytes: Option<usize>,
                max_response_bytes: usize,
            ) -> Result<StreamReply, Error> {
                if body
                    .as_ref()
                    .is_some_and(|body| max_request_bytes.is_some_and(|limit| body.len() > limit))
                {
                    return Err(Error::LimitExceeded);
                }
                let host = url.host_str().ok_or(Error::Request)?;
                let host = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.to_owned()
                };
                let authority = url
                    .port()
                    .map_or(host.clone(), |port| format!("{host}:{port}"));
                let path = match url.query() {
                    Some(query) => format!("{}?{query}", url.path()),
                    None => url.path().to_owned(),
                };
                let body = body
                    .map(|body| {
                        headers
                            .set("content-length", &[body.len().to_string().into_bytes()])
                            .map_err(|_| Error::Request)?;
                        let (mut writer, stream) = crate::wit_stream::new::<u8>();
                        wit_bindgen::spawn_local(async move {
                            let _ = writer.write_all(body).await;
                            drop(writer);
                        });
                        Ok::<_, Error>(stream)
                    })
                    .transpose()?;
                let (_, trailers) = wasip3::wit_future::new(|| Ok(None));
                let (request, sent) = Request::new(headers, body, trailers, None);
                request.set_method(&method).map_err(|_| Error::Request)?;
                let scheme = if url.scheme() == "https" {
                    Scheme::Https
                } else {
                    Scheme::Http
                };
                request
                    .set_scheme(Some(&scheme))
                    .map_err(|_| Error::Request)?;
                request
                    .set_authority(Some(&authority))
                    .map_err(|_| Error::Request)?;
                request
                    .set_path_with_query(Some(&path))
                    .map_err(|_| Error::Request)?;

                let response = wasip3::http::client::send(request)
                    .await
                    .map_err(Error::Send)?;
                let status = response.get_status_code();
                let headers = response.get_headers();
                if headers
                    .get("content-length")
                    .first()
                    .and_then(|value| std::str::from_utf8(value).ok())
                    .and_then(|value| value.parse::<usize>().ok())
                    .is_some_and(|length| length > max_response_bytes)
                {
                    return Err(Error::LimitExceeded);
                }
                let (stream, trailers) = Response::consume_body(response, sent);
                Ok(StreamReply {
                    status,
                    headers,
                    body: ResponseBody {
                        stream: Some(stream),
                        trailers: Some(trailers),
                        received: 0,
                        limit: max_response_bytes,
                    },
                })
            }

            /// Sends a request and collects its bounded response body.
            pub async fn send(
                method: Method,
                url: $crate::__private::Url,
                headers: Fields,
                body: Option<Vec<u8>>,
                max_request_bytes: Option<usize>,
                max_response_bytes: usize,
            ) -> Result<Reply, Error> {
                let response = send_stream(
                    method,
                    url,
                    headers,
                    body,
                    max_request_bytes,
                    max_response_bytes,
                )
                .await?;
                Ok(Reply {
                    status: response.status,
                    headers: response.headers,
                    bytes: response.body.collect().await?,
                })
            }

            pub fn header(headers: &Fields, name: &str) -> Option<String> {
                headers
                    .get(name)
                    .first()
                    .and_then(|value| String::from_utf8(value.clone()).ok())
            }
        }
    };
}

/// A WIT stream reader with an asynchronous next operation.
pub trait StreamRead {
    type Item;

    #[allow(async_fn_in_trait)]
    async fn next(&mut self) -> Option<Self::Item>;
}

/// Wraps a generated WIT stream reader with the SDK's asynchronous stream API.
#[macro_export]
macro_rules! stream_api {
    ($name:ident, $stream:ty, $item:ty) => {
        pub struct $name($stream);

        impl $name {
            pub fn new(stream: $stream) -> Self {
                Self(stream)
            }
        }

        impl $crate::StreamRead for $name {
            type Item = $item;

            async fn next(&mut self) -> Option<Self::Item> {
                self.0.next().await
            }
        }
    };
}

/// Drains a WIT stream while polling its paired completion future.
///
/// If either the completion or item handler fails, dropping the other resource
/// preserves the caller's cancellation behavior.
pub async fn finish_stream<S, C, F, T, E>(stream: S, completion: F, mut consume: C) -> Result<T, E>
where
    S: StreamRead,
    C: AsyncFnMut(S::Item) -> Result<(), E>,
    F: Future<Output = Result<T, E>>,
{
    let consume = async {
        let mut stream = stream;
        while let Some(item) = stream.next().await {
            consume(item).await?;
        }
        Ok::<_, E>(())
    };
    let (_, result) = futures_util::try_join!(consume, completion)?;
    Ok(result)
}

/// Runs work while periodically refreshing a remote typing indicator.
/// Dropping the indicator loop when work completes also drops any pending request.
pub async fn while_typing<T, Work, Trigger, TriggerFuture, Sleep, SleepFuture, E>(
    work: Work,
    mut trigger: Trigger,
    mut sleep: Sleep,
    interval: Duration,
) -> T
where
    Work: Future<Output = T>,
    Trigger: FnMut() -> TriggerFuture,
    TriggerFuture: Future<Output = Result<(), E>>,
    Sleep: FnMut(Duration) -> SleepFuture,
    SleepFuture: Future<Output = ()>,
{
    let indicator = async {
        loop {
            if trigger().await.is_err() {
                break;
            }
            sleep(interval).await;
        }
    };
    futures_util::pin_mut!(work, indicator);
    match futures_util::future::select(indicator, work).await {
        futures_util::future::Either::Left(((), work)) => work.await,
        futures_util::future::Either::Right((result, _)) => result,
    }
}

/// Adds an ID-bound response client around generated Discord Interaction bindings.
#[macro_export]
macro_rules! interaction_api {
    ($name:ident, $api:ident, $draft:ty, $edit:ty, $message:ty, $modal:ty, $error:ty) => {
        pub struct $name(String);

        impl $name {
            pub fn new(id: impl Into<String>) -> Self {
                Self(id.into())
            }

            pub fn id(&self) -> &str {
                &self.0
            }

            pub async fn defer(&self, ephemeral: bool) -> Result<(), $error> {
                $api::defer(self.0.clone(), ephemeral).await
            }

            pub async fn respond(&self, response: $draft, ephemeral: bool) -> Result<(), $error> {
                $api::respond(self.0.clone(), response, ephemeral).await
            }

            pub async fn update(&self, patch: $edit) -> Result<(), $error> {
                $api::update(self.0.clone(), patch).await
            }

            pub async fn modal_open(&self, form: $modal) -> Result<(), $error> {
                $api::modal_open(self.0.clone(), form).await
            }

            pub async fn original_edit(&self, patch: $edit) -> Result<$message, $error> {
                $api::original_edit(self.0.clone(), patch).await
            }

            pub async fn followup_send(
                &self,
                response: $draft,
                ephemeral: bool,
            ) -> Result<$message, $error> {
                $api::followup_send(self.0.clone(), response, ephemeral).await
            }
        }
    };
}

/// Builds common Discord message drafts without repeating empty WIT collections.
#[macro_export]
macro_rules! draft_api {
    ($name:ident, $draft:ident, $embed:ty, $file:ty, $button:ty, $mentions:ty) => {
        #[derive(Default)]
        pub struct $name {
            text: String,
            embeds: Vec<$embed>,
            attachments: Vec<$file>,
            buttons: Vec<Vec<$button>>,
            mentions: Option<$mentions>,
        }

        impl $name {
            pub fn new(text: impl Into<String>) -> Self {
                Self {
                    text: text.into(),
                    ..Self::default()
                }
            }

            pub fn embeds(mut self, embeds: impl IntoIterator<Item = $embed>) -> Self {
                self.embeds.extend(embeds);
                self
            }

            pub fn attachments(mut self, attachments: impl IntoIterator<Item = $file>) -> Self {
                self.attachments.extend(attachments);
                self
            }

            pub fn buttons(mut self, rows: impl IntoIterator<Item = Vec<$button>>) -> Self {
                self.buttons.extend(rows);
                self
            }

            pub fn mentions(mut self, mentions: $mentions) -> Self {
                self.mentions = Some(mentions);
                self
            }

            pub fn build(self) -> $draft {
                let draft: $draft = $draft {
                    text: self.text,
                    embeds: self.embeds,
                    attachments: self.attachments,
                    buttons: self.buttons,
                    mentions: self.mentions,
                };
                draft
            }
        }
    };
}

/// Builds consistently themed Discord cards with optional action and link buttons.
///
/// The resulting draft is sent through the normal Core-authorized Interaction or
/// Message API. Core remains responsible for validating the payload and grants.
#[macro_export]
macro_rules! discord_ui_api {
    ($module:ident, $types:ident, $api:ident) => {
        pub mod $module {
            use super::$api;
            use super::$types;

            pub const BRAND_COLOR: u32 = 0x5865f2;
            pub const SUCCESS_COLOR: u32 = 0x2ecc71;
            pub const WARNING_COLOR: u32 = 0xf1c40f;
            pub const ERROR_COLOR: u32 = 0xed4245;

            pub struct Card {
                embed: $types::Embed,
                buttons: Vec<Vec<$types::Button>>,
            }

            pub struct Interaction(String);

            impl Interaction {
                pub fn new(id: impl Into<String>) -> Self {
                    Self(id.into())
                }

                pub async fn defer(&self, ephemeral: bool) -> Result<(), $types::DiscordError> {
                    $api::defer(self.0.clone(), ephemeral).await
                }

                pub async fn respond(
                    &self,
                    card: Card,
                    ephemeral: bool,
                ) -> Result<(), $types::DiscordError> {
                    $api::respond(self.0.clone(), card.build(), ephemeral).await
                }

                pub async fn update(&self, card: Card) -> Result<(), $types::DiscordError> {
                    $api::update(self.0.clone(), edit(card)).await
                }

                pub async fn original_edit(
                    &self,
                    card: Card,
                ) -> Result<$types::Message, $types::DiscordError> {
                    $api::original_edit(self.0.clone(), edit(card)).await
                }

                pub async fn followup(
                    &self,
                    card: Card,
                    ephemeral: bool,
                ) -> Result<$types::Message, $types::DiscordError> {
                    $api::followup_send(self.0.clone(), card.build(), ephemeral).await
                }
            }

            impl Card {
                pub fn new(title: impl Into<String>) -> Self {
                    Self {
                        embed: $types::Embed {
                            title: Some(title.into()),
                            description: None,
                            url: None,
                            rgb: Some(BRAND_COLOR),
                            fields: Vec::new(),
                        },
                        buttons: Vec::new(),
                    }
                }

                pub fn description(mut self, description: impl Into<String>) -> Self {
                    self.embed.description = Some(description.into());
                    self
                }

                pub fn color(mut self, rgb: u32) -> Self {
                    self.embed.rgb = Some(rgb & 0x00ff_ffff);
                    self
                }

                pub fn field(
                    mut self,
                    name: impl Into<String>,
                    value: impl Into<String>,
                    inline: bool,
                ) -> Self {
                    self.embed.fields.push($types::EmbedField {
                        name: name.into(),
                        value: value.into(),
                        inline,
                    });
                    self
                }

                pub fn button(
                    mut self,
                    label: impl Into<String>,
                    custom_id: impl Into<String>,
                ) -> Self {
                    self.push_button($types::Button {
                        label: label.into(),
                        target: $types::ButtonTarget::CustomId(custom_id.into()),
                        disabled: false,
                    });
                    self
                }

                pub fn link(mut self, label: impl Into<String>, url: impl Into<String>) -> Self {
                    self.push_button($types::Button {
                        label: label.into(),
                        target: $types::ButtonTarget::Url(url.into()),
                        disabled: false,
                    });
                    self
                }

                pub fn button_row(
                    mut self,
                    buttons: impl IntoIterator<Item = $types::Button>,
                ) -> Self {
                    self.buttons.push(buttons.into_iter().collect());
                    self
                }

                pub fn build(self) -> $types::Draft {
                    $types::Draft {
                        text: String::new(),
                        embeds: vec![self.embed],
                        attachments: Vec::new(),
                        buttons: self.buttons,
                        mentions: None,
                    }
                }

                fn push_button(&mut self, button: $types::Button) {
                    if self.buttons.last().is_none_or(|row| row.len() >= 5) {
                        self.buttons.push(Vec::new());
                    }
                    self.buttons
                        .last_mut()
                        .expect("button row exists")
                        .push(button);
                }
            }

            fn edit(card: Card) -> $types::EditMessage {
                let draft = card.build();
                $types::EditMessage {
                    text: Some(String::new()),
                    embeds: Some(draft.embeds),
                    keep_attachments: None,
                    add_attachments: Vec::new(),
                    buttons: Some(draft.buttons),
                    mentions: None,
                    suppress_embeds: None,
                }
            }
        }
    };
}

/// Binds common message REST operations to a typed Channel ID.
#[macro_export]
macro_rules! message_api {
    ($client:ident, $request:ident, $api:ident, $types:ident, $error:ty) => {
        pub struct $client($crate::ChannelId);

        impl $client {
            pub fn new(channel: $crate::ChannelId) -> Self {
                Self(channel)
            }

            pub fn reference(&self, message: $crate::MessageId) -> $types::MessageRef {
                $types::MessageRef {
                    channel: self.0.get(),
                    message: message.get(),
                }
            }

            pub fn request(&self, body: $types::Draft) -> $request<'_> {
                $request {
                    client: self,
                    body,
                    reply: None,
                    tts: false,
                    poll: None,
                    stickers: Vec::new(),
                }
            }

            pub async fn send_draft(&self, body: $types::Draft) -> Result<$types::Message, $error> {
                self.request(body).send().await
            }

            pub async fn get(&self, id: $crate::MessageId) -> Result<$types::Message, $error> {
                $api::get(self.reference(id)).await
            }

            pub async fn list(
                &self,
                page: $types::PageRequest,
            ) -> Result<$types::MessagePage, $error> {
                $api::list(self.0.get(), page).await
            }

            pub async fn edit(
                &self,
                id: $crate::MessageId,
                patch: $types::EditMessage,
            ) -> Result<$types::Message, $error> {
                $api::edit(self.reference(id), patch).await
            }

            pub async fn delete(&self, id: $crate::MessageId) -> Result<(), $error> {
                $api::delete(self.reference(id)).await
            }
        }

        pub struct $request<'a> {
            client: &'a $client,
            body: $types::Draft,
            reply: Option<u64>,
            tts: bool,
            poll: Option<$types::Poll>,
            stickers: Vec<$crate::StickerId>,
        }

        impl $request<'_> {
            pub fn reply_to(mut self, message: $crate::MessageId) -> Self {
                self.reply = Some(message.get());
                self
            }

            pub fn tts(mut self, enabled: bool) -> Self {
                self.tts = enabled;
                self
            }

            pub fn poll(mut self, poll: $types::Poll) -> Self {
                self.poll = Some(poll);
                self
            }

            pub fn stickers(
                mut self,
                stickers: impl IntoIterator<Item = $crate::StickerId>,
            ) -> Self {
                self.stickers.extend(stickers);
                self
            }

            pub fn build(self) -> $types::SendMessage {
                $types::SendMessage {
                    body: self.body,
                    reply: self.reply,
                    tts: self.tts,
                    poll: self.poll,
                    stickers: self.stickers.into_iter().map(Into::into).collect(),
                }
            }

            pub async fn send(self) -> Result<$types::Message, $error> {
                let channel = self.client.0.get();
                $api::send(channel, self.build()).await
            }
        }
    };
}

/// Reads a Channel through its narrow `discord-channel` capability.
#[macro_export]
macro_rules! channel_api {
    ($client:ident, $channel_api:ident, $types:ident, $error:ty) => {
        pub struct $client;

        impl $client {
            pub async fn get(id: $crate::ChannelId) -> Result<$types::Channel, $error> {
                $channel_api::get(id.get()).await
            }
        }
    };
}

/// Binds a typed Channel to Discord's expiring typing indicator and refreshes it during work.
#[macro_export]
macro_rules! discord_typing_api {
    ($client:ident, $api:ident, $error:ty) => {
        pub struct $client($crate::ChannelId);

        impl $client {
            pub fn new(channel: $crate::ChannelId) -> Self {
                Self(channel)
            }

            pub async fn trigger(&self) -> Result<(), $error> {
                $api::trigger(self.0.get()).await
            }

            pub async fn while_working<T, Work, Sleep, SleepFuture>(
                &self,
                work: Work,
                sleep: Sleep,
            ) -> T
            where
                Work: $crate::__private::Future<Output = T>,
                Sleep: FnMut(std::time::Duration) -> SleepFuture,
                SleepFuture: $crate::__private::Future<Output = ()>,
            {
                let channel = self.0.get();
                $crate::while_typing(
                    work,
                    || $api::trigger(channel),
                    sleep,
                    std::time::Duration::from_secs(8),
                )
                .await
            }
        }
    };
}

/// Lists Channels visible in the activation Guild through its separate capability.
#[macro_export]
macro_rules! guild_channels_api {
    ($client:ident, $guild_api:ident, $types:ident, $error:ty) => {
        pub struct $client;

        impl $client {
            pub async fn in_guild() -> Result<Vec<$types::Channel>, $error> {
                $guild_api::list().await
            }
        }
    };
}

/// Reads the Guild scoped to the current Plugin activation.
#[macro_export]
macro_rules! guild_api {
    ($client:ident, $api:ident, $types:ident, $error:ty) => {
        pub struct $client;

        impl $client {
            pub async fn get() -> Result<$types::Guild, $error> {
                $api::get().await
            }
        }
    };
}

/// Searches members in the activation Guild and returns typed Discord records.
#[macro_export]
macro_rules! guild_member_api {
    ($client:ident, $api:ident, $types:ident, $error:ty) => {
        pub struct $client;

        impl $client {
            pub async fn search(
                query: impl Into<String>,
                limit: u16,
            ) -> Result<Vec<$types::Member>, $error> {
                $api::search(query.into(), limit).await
            }
        }
    };
}

/// Returns the bot identity as a typed Snowflake.
#[macro_export]
macro_rules! current_user_api {
    ($client:ident, $api:ident, $error:ty) => {
        pub struct $client;

        impl $client {
            pub async fn get() -> Result<$crate::UserId, $error> {
                $api::get().await.map($crate::UserId::new)
            }
        }
    };
}

/// Binds message attachments to typed IDs and provides a bounded byte read.
#[macro_export]
macro_rules! attachment_api {
    ($client:ident, $api:ident, $types:ident, $binary:ty, $error:ty, $read_binary:ident) => {
        pub struct $client($crate::ChannelId, $crate::MessageId);

        impl $client {
            pub fn new(channel: $crate::ChannelId, message: $crate::MessageId) -> Self {
                Self(channel, message)
            }

            pub fn reference(&self, attachment: $crate::AttachmentId) -> $types::AttachmentRef {
                $types::AttachmentRef {
                    message: $types::MessageRef {
                        channel: self.0.get(),
                        message: self.1.get(),
                    },
                    attachment: attachment.get(),
                }
            }

            pub async fn read(&self, attachment: $crate::AttachmentId) -> Result<$binary, $error> {
                $api::read(self.reference(attachment)).await
            }

            pub async fn read_bytes(
                &self,
                attachment: $crate::AttachmentId,
                max_bytes: usize,
            ) -> Result<$crate::BinaryData, $error> {
                $read_binary(self.read(attachment).await?, max_bytes)
                    .await
                    .map_err(|error| <$error>::Call(error))
            }
        }
    };
}

/// Binds ephemeral interaction attachments to their owning Interaction ID.
#[macro_export]
macro_rules! interaction_attachment_api {
    ($client:ident, $api:ident, $binary:ty, $error:ty, $read_binary:ident) => {
        pub struct $client(String);

        impl $client {
            pub fn new(interaction: impl Into<String>) -> Self {
                Self(interaction.into())
            }

            pub fn id(&self) -> &str {
                &self.0
            }

            pub async fn read(&self, attachment: $crate::AttachmentId) -> Result<$binary, $error> {
                $api::read(self.0.clone(), attachment.get()).await
            }

            pub async fn read_bytes(
                &self,
                attachment: $crate::AttachmentId,
                max_bytes: usize,
            ) -> Result<$crate::BinaryData, $error> {
                $read_binary(self.read(attachment).await?, max_bytes)
                    .await
                    .map_err(|error| <$error>::Call(error))
            }
        }
    };
}

/// Binds global profile reads and image streams to a typed User ID.
#[macro_export]
macro_rules! user_profile_api {
    ($client:ident, $api:ident, $types:ident, $binary:ty, $error:ty, $read_binary:ident) => {
        pub struct $client($crate::UserId);

        impl $client {
            pub fn new(user: $crate::UserId) -> Self {
                Self(user)
            }

            pub async fn get(&self) -> Result<$types::UserProfile, $error> {
                $api::get(self.0.get()).await
            }

            pub async fn read_image(
                &self,
                kind: $types::ProfileImageKind,
            ) -> Result<$binary, $error> {
                $api::image_read(self.0.get(), kind).await
            }

            pub async fn read_image_bytes(
                &self,
                kind: $types::ProfileImageKind,
                max_bytes: usize,
            ) -> Result<$crate::BinaryData, $error> {
                $read_binary(self.read_image(kind).await?, max_bytes)
                    .await
                    .map_err(|error| <$error>::Call(error))
            }
        }
    };
}

/// Binds profile and image reads to a Member in the activation Guild.
#[macro_export]
macro_rules! guild_member_profile_api {
    ($client:ident, $api:ident, $types:ident, $binary:ty, $error:ty, $read_binary:ident) => {
        pub struct $client($crate::UserId);

        impl $client {
            pub fn new(user: $crate::UserId) -> Self {
                Self(user)
            }

            pub async fn get(&self) -> Result<$types::Member, $error> {
                $api::get(self.0.get()).await
            }

            pub async fn read_image(
                &self,
                kind: $types::MemberProfileImageKind,
            ) -> Result<$binary, $error> {
                $api::profile_image_read(self.0.get(), kind).await
            }

            pub async fn read_image_bytes(
                &self,
                kind: $types::MemberProfileImageKind,
                max_bytes: usize,
            ) -> Result<$crate::BinaryData, $error> {
                $read_binary(self.read_image(kind).await?, max_bytes)
                    .await
                    .map_err(|error| <$error>::Call(error))
            }
        }
    };
}

/// Binds Reaction changes to a typed Channel and Message target.
#[macro_export]
macro_rules! reaction_api {
    ($client:ident, $api:ident, $types:ident, $error:ty) => {
        pub struct $client($types::MessageRef);

        impl $client {
            pub fn new(channel: $crate::ChannelId, message: $crate::MessageId) -> Self {
                Self($types::MessageRef {
                    channel: channel.get(),
                    message: message.get(),
                })
            }

            pub async fn add(&self, emoji: $types::Emoji) -> Result<(), $error> {
                $api::add(self.0.clone(), emoji).await
            }

            pub async fn remove_own(&self, emoji: $types::Emoji) -> Result<(), $error> {
                $api::remove_own(self.0.clone(), emoji).await
            }
        }
    };
}

/// Binds Thread creation to its parent Channel with typed optional Message context.
#[macro_export]
macro_rules! thread_api {
    ($client:ident, $api:ident, $types:ident, $error:ty) => {
        pub struct $client($crate::ChannelId);

        impl $client {
            pub fn new(parent: $crate::ChannelId) -> Self {
                Self(parent)
            }

            pub async fn create(
                &self,
                name: impl Into<String>,
                kind: $types::ThreadKind,
            ) -> Result<$types::Channel, $error> {
                $api::create(self.0.get(), None, name.into(), kind).await
            }

            pub async fn from_message(
                &self,
                message: $crate::MessageId,
                name: impl Into<String>,
                kind: $types::ThreadKind,
            ) -> Result<$types::Channel, $error> {
                $api::create(self.0.get(), Some(message.get()), name.into(), kind).await
            }
        }
    };
}

/// Builds a typed Discord event filter while keeping WIT's generated record as the output.
#[macro_export]
macro_rules! event_filter_api {
    ($name:ident, $filter:path, $kind:ty) => {
        #[derive(Default)]
        pub struct $name {
            kinds: Vec<$kind>,
            channels: Vec<$crate::ChannelId>,
        }

        impl $name {
            pub fn new() -> Self {
                Self::default()
            }
            pub fn kind(mut self, kind: $kind) -> Self {
                self.kinds.push(kind);
                self
            }
            pub fn kinds(mut self, kinds: impl IntoIterator<Item = $kind>) -> Self {
                self.kinds.extend(kinds);
                self
            }
            pub fn channel(mut self, channel: $crate::ChannelId) -> Self {
                self.channels.push(channel);
                self
            }
            pub fn channels(
                mut self,
                channels: impl IntoIterator<Item = $crate::ChannelId>,
            ) -> Self {
                self.channels.extend(channels);
                self
            }
            pub fn build(self) -> $filter {
                $filter {
                    kinds: self.kinds,
                    channels: self
                        .channels
                        .into_iter()
                        .map($crate::ChannelId::get)
                        .collect(),
                }
            }
        }
    };
}

/// Creates a typed CBOR client for a declared dynamic extension Scope and Version.
#[macro_export]
macro_rules! dynamic_api {
    ($name:ident, $dispatcher:ident, $request:ident, $error:ty, $scope:literal, $version:literal) => {
        pub struct $name {
            scope: String,
            version: String,
        }

        impl $name {
            pub fn new() -> Self {
                Self {
                    scope: $scope.to_owned(),
                    version: $version.to_owned(),
                }
            }

            pub async fn call<I, O>(&self, input: &I) -> Result<O, $error>
            where
                I: $crate::__private::serde::Serialize,
                O: $crate::__private::serde::de::DeserializeOwned,
            {
                let payload = $crate::encode_cbor(input).map_err(|_| <$error>::InvalidPayload)?;
                let request: $request = $request {
                    scope: self.scope.clone(),
                    version: self.version.clone(),
                    payload,
                };
                let response = $dispatcher::invoke(request).await?;
                $crate::decode_cbor(&response).map_err(|_| <$error>::InvalidResponse)
            }
        }
    };
}

/// Adds typed Voice state lookups around generated Discord bindings.
#[macro_export]
macro_rules! voice_state_api {
    ($name:ident, $api:ident, $state:ty, $error:ty) => {
        pub struct $name;

        impl $name {
            pub async fn get(user: $crate::UserId) -> Result<$state, $error> {
                $api::state_get(user.get()).await
            }

            pub async fn list(channel: $crate::ChannelId) -> Result<Vec<$state>, $error> {
                $api::state_list(channel.get()).await
            }
        }
    };
}

/// Owns a Discord Voice connection ID and exposes typed i16 / f32 audio operations.
#[macro_export]
macro_rules! voice_api {
    ($name:ident, $voice:ident, $audio:ident, $state:ty, $input_i16:ty, $frame_i16:ty, $input_f32:ty, $frame_f32:ty, $error:ty) => {
        pub struct $name {
            id: String,
            channel: Option<$crate::ChannelId>,
        }

        impl $name {
            pub async fn join(channel: $crate::ChannelId) -> Result<Self, $error> {
                let connection = $voice::join(channel.get()).await?;
                Ok(Self {
                    id: connection.id,
                    channel: Some($crate::ChannelId::from(connection.channel)),
                })
            }

            pub fn from_id(id: impl Into<String>) -> Self {
                Self {
                    id: id.into(),
                    channel: None,
                }
            }

            pub fn id(&self) -> &str {
                &self.id
            }
            pub fn channel(&self) -> Option<$crate::ChannelId> {
                self.channel
            }

            pub async fn send_i16(
                &self,
                samples: wit_bindgen::StreamReader<$frame_i16>,
            ) -> Result<wit_bindgen::FutureReader<Result<(), $error>>, $error> {
                $audio::send_i16(self.id.clone(), samples).await
            }

            pub async fn send_f32(
                &self,
                samples: wit_bindgen::StreamReader<$frame_f32>,
            ) -> Result<wit_bindgen::FutureReader<Result<(), $error>>, $error> {
                $audio::send_f32(self.id.clone(), samples).await
            }

            pub async fn receive_i16(&self) -> Result<$input_i16, $error> {
                $audio::receive_i16(self.id.clone()).await
            }

            pub async fn receive_f32(&self) -> Result<$input_f32, $error> {
                $audio::receive_f32(self.id.clone()).await
            }

            pub async fn state(user: $crate::UserId) -> Result<$state, $error> {
                $voice::state_get(user.get()).await
            }

            pub async fn states(channel: $crate::ChannelId) -> Result<Vec<$state>, $error> {
                $voice::state_list(channel.get()).await
            }

            pub async fn leave(self) -> Result<(), $error> {
                $voice::leave(self.id).await
            }

            pub async fn leave_id(id: impl Into<String>) -> Result<(), $error> {
                $voice::leave(id.into()).await
            }
        }
    };
}

/// Adds typed creation, turn, and explicit async close operations around an LM Session API.
#[macro_export]
macro_rules! session_api {
    ($name:ident, $api:ident, $session:ty, $options:ty, $fork:ty, $input:ty, $turn:ty, $error:ty) => {
        #[derive(Clone)]
        pub struct $name {
            id: String,
            idle_ttl_ms: Option<u64>,
        }

        impl $name {
            fn from_session(session: $session) -> Self {
                Self {
                    id: session.id,
                    idle_ttl_ms: Some(session.idle_ttl_ms),
                }
            }

            pub fn from_id(id: impl Into<String>) -> Self {
                Self {
                    id: id.into(),
                    idle_ttl_ms: None,
                }
            }

            pub fn id(&self) -> &str {
                &self.id
            }

            pub fn idle_ttl_ms(&self) -> Option<u64> {
                self.idle_ttl_ms
            }

            pub async fn create(options: $options) -> Result<Self, $error> {
                $api::create(options).await.map(Self::from_session)
            }

            pub async fn fork(source: $fork, options: $options) -> Result<Self, $error> {
                $api::fork(source, options).await.map(Self::from_session)
            }

            pub async fn run_turn(&self, input: $input) -> Result<$turn, $error> {
                $api::run_turn(self.id.clone(), input).await
            }

            pub async fn cancel_turn(&self, turn: impl Into<String>) -> Result<bool, $error> {
                $api::cancel_turn(self.id.clone(), turn.into()).await
            }

            pub async fn close(self) -> Result<(), $error> {
                $api::close(self.id).await
            }

            pub async fn close_id(id: impl Into<String>) -> Result<(), $error> {
                $api::close(id.into()).await
            }
        }
    };
}

pub trait ToolValueView: Sized {
    type Attachment;

    fn into_parts(self) -> (String, Vec<Self::Attachment>);
    fn from_parts(body: String, attachments: Vec<Self::Attachment>) -> Self;
}

pub fn encode_cbor<T: serde::Serialize>(
    value: &T,
) -> Result<Vec<u8>, ciborium::ser::Error<std::io::Error>> {
    let mut bytes = Vec::new();
    ciborium::ser::into_writer(value, &mut bytes)?;
    Ok(bytes)
}

pub fn decode_cbor<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
) -> Result<T, ciborium::de::Error<std::io::Error>> {
    ciborium::de::from_reader(bytes)
}

/// A typed LM tool payload that keeps its attachment ownership alongside the body.
pub struct ToolInput<T, A> {
    pub body: T,
    pub attachments: Vec<A>,
}

pub struct BinaryData {
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Connects a generated WIT `binary` binding to a bounded, verified byte read.
#[macro_export]
macro_rules! binary_api {
    ($name:ident, $binary:ty, $error:ty) => {
        pub async fn $name(
            binary: $binary,
            max_bytes: usize,
        ) -> Result<$crate::BinaryData, $error> {
            let length = binary.length;
            if length.is_some_and(|length| {
                usize::try_from(length).map_or(true, |length| length > max_bytes)
            }) {
                return Err(<$error>::LimitExceeded);
            }
            let capacity = length
                .and_then(|length| usize::try_from(length).ok())
                .unwrap_or_default()
                .min(max_bytes);
            let mime = binary.mime;
            let mut bytes = Vec::with_capacity(capacity);
            let mut stream = binary.bytes;
            while let Some(byte) = stream.next().await {
                if bytes.len() == max_bytes {
                    return Err(<$error>::LimitExceeded);
                }
                bytes.push(byte);
            }
            binary.done.await?;
            if length.is_some_and(|length| length != bytes.len() as u64) {
                return Err(<$error>::InvalidResult);
            }
            Ok($crate::BinaryData { mime, bytes })
        }
    };
}

impl<T: serde::de::DeserializeOwned, A> ToolInput<T, A> {
    pub fn decode<V: ToolValueView<Attachment = A>>(value: V) -> Result<Self, serde_json::Error> {
        let (body, attachments) = value.into_parts();
        Ok(Self {
            body: serde_json::from_str(&body)?,
            attachments,
        })
    }
}

impl<T: serde::Serialize, A> ToolInput<T, A> {
    pub fn encode<V: ToolValueView<Attachment = A>>(self) -> Result<V, serde_json::Error> {
        Ok(V::from_parts(
            serde_json::to_string(&self.body)?,
            self.attachments,
        ))
    }
}

/// Implements typed JSON body and attachment access for a generated WIT `tool-value`.
#[macro_export]
macro_rules! tool_value_api {
    ($value:ty, $attachment:ty) => {
        impl $crate::ToolValueView for $value {
            type Attachment = $attachment;

            fn into_parts(self) -> (String, Vec<Self::Attachment>) {
                (self.body, self.attachments)
            }

            fn from_parts(body: String, attachments: Vec<Self::Attachment>) -> Self {
                Self { body, attachments }
            }
        }
    };
}

async fn walk_pages<T, U, C, E, F, Fut, V>(
    max_items: usize,
    max_pages: usize,
    page_size: u16,
    mut fetch: F,
    mut visit: V,
) -> Result<Option<U>, PageError<E>>
where
    C: Clone + Ord,
    F: FnMut(Option<C>, u16) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<C>), E>>,
    V: FnMut(T) -> Option<U>,
{
    let mut after = None;
    let mut cursors = BTreeSet::new();
    let mut count = 0;
    for _ in 0..max_pages {
        let (items, next) = fetch(after, page_size).await.map_err(PageError::Fetch)?;
        if items.len() > max_items.saturating_sub(count) {
            return Err(PageError::LimitExceeded);
        }
        count += items.len();
        for item in items {
            if let Some(result) = visit(item) {
                return Ok(Some(result));
            }
        }
        let Some(cursor) = next else {
            return Ok(None);
        };
        if !cursors.insert(cursor.clone()) {
            return Err(PageError::CursorCycle);
        }
        after = Some(cursor);
    }
    Err(PageError::LimitExceeded)
}

/// Fetches bounded cursor pages while rejecting repeated cursors.
pub async fn collect_pages<T, C, E, F, Fut>(
    max_items: usize,
    max_pages: usize,
    page_size: u16,
    fetch: F,
) -> Result<Vec<T>, PageError<E>>
where
    C: Clone + Ord,
    F: FnMut(Option<C>, u16) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<C>), E>>,
{
    fold_pages(
        max_items,
        max_pages,
        page_size,
        fetch,
        Vec::new(),
        |mut items, item| {
            items.push(item);
            items
        },
    )
    .await
}

/// Folds bounded cursor pages without retaining every item.
pub async fn fold_pages<T, U, C, E, F, Fut, Fold>(
    max_items: usize,
    max_pages: usize,
    page_size: u16,
    fetch: F,
    initial: U,
    mut fold: Fold,
) -> Result<U, PageError<E>>
where
    C: Clone + Ord,
    F: FnMut(Option<C>, u16) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<C>), E>>,
    Fold: FnMut(U, T) -> U,
{
    let mut result = Some(initial);
    walk_pages(max_items, max_pages, page_size, fetch, |item| {
        result = Some(fold(
            result
                .take()
                .expect("page fold always restores its accumulator"),
            item,
        ));
        None::<()>
    })
    .await?;
    Ok(result.expect("page fold always restores its accumulator"))
}

/// Searches bounded cursor pages and stops at the first matching item.
pub async fn find_page<T, C, E, F, Fut, M>(
    max_items: usize,
    max_pages: usize,
    page_size: u16,
    fetch: F,
    mut matches: M,
) -> Result<Option<T>, PageError<E>>
where
    C: Clone + Ord,
    F: FnMut(Option<C>, u16) -> Fut,
    Fut: Future<Output = Result<(Vec<T>, Option<C>), E>>,
    M: FnMut(&T) -> bool,
{
    walk_pages(max_items, max_pages, page_size, fetch, |item| {
        matches(&item).then_some(item)
    })
    .await
}

/// Returns typed Guild Plugin data while centralizing the cursor paging contract.
#[macro_export]
macro_rules! guild_plugins_api {
    ($client:ident, $api:ident, $types:ident, $error:ty) => {
        impl From<$types::PluginInfo> for $crate::GuildPlugin {
            fn from(info: $types::PluginInfo) -> Self {
                Self {
                    identity: $crate::PluginIdentity {
                        id: $crate::PluginId::new(info.identity.id),
                        version: info.identity.version,
                        wasm_sha256: info.identity.wasm_sha256,
                    },
                    name: info.name,
                    description: info.description,
                    enabled: info.enabled,
                    command_root: info.command_root,
                }
            }
        }

        pub struct $client;

        impl $client {
            pub async fn fold<T, F>(
                max_items: usize,
                initial: T,
                fold: F,
            ) -> Result<T, $crate::PageError<$error>>
            where
                F: FnMut(T, $crate::GuildPlugin) -> T,
            {
                Self::fold_with_page_size(max_items, $crate::DEFAULT_PAGE_SIZE, initial, fold).await
            }

            pub async fn fold_with_page_size<T, F>(
                max_items: usize,
                page_size: u16,
                initial: T,
                mut fold: F,
            ) -> Result<T, $crate::PageError<$error>>
            where
                F: FnMut(T, $crate::GuildPlugin) -> T,
            {
                $crate::fold_pages(
                    max_items,
                    $crate::DEFAULT_MAX_PAGES,
                    page_size,
                    |after, limit| async move {
                        $api::list(after, limit)
                            .await
                            .map(|page| (page.items, page.next))
                    },
                    initial,
                    |value, plugin| fold(value, plugin.into()),
                )
                .await
            }

            pub async fn all(
                max_items: usize,
            ) -> Result<Vec<$crate::GuildPlugin>, $crate::PageError<$error>> {
                Self::all_with_page_size(max_items, $crate::DEFAULT_PAGE_SIZE).await
            }

            pub async fn all_with_page_size(
                max_items: usize,
                page_size: u16,
            ) -> Result<Vec<$crate::GuildPlugin>, $crate::PageError<$error>> {
                Self::fold_with_page_size(
                    max_items,
                    page_size,
                    Vec::new(),
                    |mut plugins, plugin| {
                        plugins.push(plugin);
                        plugins
                    },
                )
                .await
            }
        }
    };
}

/// Converts the low-level runtime uptime into Rust's `Duration` type.
#[macro_export]
macro_rules! runtime_info_api {
    ($client:ident, $api:ident, $types:ident, $error:ty) => {
        impl From<$types::RuntimeInfo> for $crate::RuntimeInfo {
            fn from(info: $types::RuntimeInfo) -> Self {
                Self {
                    version: info.version,
                    os: info.os,
                    arch: info.arch,
                    uptime: std::time::Duration::from_secs(info.uptime_seconds),
                }
            }
        }

        pub struct $client;

        impl $client {
            pub async fn get() -> Result<$crate::RuntimeInfo, $error> {
                $api::get().await.map(Into::into)
            }
        }
    };
}

#[doc(hidden)]
pub mod __private {
    pub use serde;
    pub use serde_json;
    pub use std::future::Future;
    pub use url::Url;
}

pub trait ValueView {
    type AttachmentRef: AttachmentView;

    fn as_text(&self) -> Option<&str> {
        None
    }
    fn as_integer(&self) -> Option<i64> {
        None
    }
    fn as_number(&self) -> Option<f64> {
        None
    }
    fn as_boolean(&self) -> Option<bool> {
        None
    }
    fn as_user(&self) -> Option<u64> {
        None
    }
    fn as_channel(&self) -> Option<u64> {
        None
    }
    fn as_role(&self) -> Option<u64> {
        None
    }
    fn as_attachment(&self) -> Option<&Self::AttachmentRef> {
        None
    }
}

pub trait AttachmentView {
    fn id(&self) -> u64;
    fn attachment_id(&self) -> AttachmentId {
        AttachmentId::new(self.id())
    }
    fn name(&self) -> &str;
    fn length(&self) -> u64;
    fn mime(&self) -> Option<&str>;
}

pub trait ArgumentView {
    type Value: ValueView;

    fn name(&self) -> &str;
    fn value(&self) -> &Self::Value;
}

pub trait InvocationView {
    type Argument: ArgumentView;

    fn id(&self) -> &str;
    fn root(&self) -> &str;
    fn path(&self) -> &[String];
    fn arguments(&self) -> &[Self::Argument];
    fn guild(&self) -> u64;
    fn channel(&self) -> u64;
    fn user(&self) -> u64;
    fn is_guild_admin(&self) -> bool;
    fn is_bot_admin(&self) -> bool;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArgumentError {
    Missing,
    Duplicate,
    Unknown,
    WrongType,
}

impl std::fmt::Display for ArgumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "required argument is missing",
            Self::Duplicate => "argument is duplicated",
            Self::Unknown => "argument is unknown",
            Self::WrongType => "argument has the wrong type",
        })
    }
}

impl std::error::Error for ArgumentError {}

pub struct Command<'a, I: InvocationView> {
    event: &'a I,
}

impl<'a, I: InvocationView> Command<'a, I> {
    pub fn new(event: &'a I) -> Self {
        Self { event }
    }

    pub fn is_path(&self, path: &[&str]) -> bool {
        self.event
            .path()
            .iter()
            .map(String::as_str)
            .eq(path.iter().copied())
    }

    pub fn root(&self) -> &str {
        self.event.root()
    }

    pub fn id(&self) -> &str {
        self.event.id()
    }

    pub fn path(&self) -> &[String] {
        self.event.path()
    }

    pub fn guild(&self) -> u64 {
        self.event.guild()
    }

    pub fn guild_id(&self) -> GuildId {
        GuildId::new(self.guild())
    }

    pub fn channel(&self) -> u64 {
        self.event.channel()
    }

    pub fn channel_id(&self) -> ChannelId {
        ChannelId::new(self.channel())
    }

    pub fn user(&self) -> u64 {
        self.event.user()
    }

    pub fn user_id(&self) -> UserId {
        UserId::new(self.user())
    }

    pub fn is_guild_admin(&self) -> bool {
        self.event.is_guild_admin()
    }

    pub fn is_bot_admin(&self) -> bool {
        self.event.is_bot_admin()
    }

    pub fn args(&self) -> Args<'a, I::Argument> {
        Args::new(self.event.arguments())
    }
}

pub struct Args<'a, A: ArgumentView> {
    arguments: &'a [A],
}

impl<'a, A: ArgumentView> Args<'a, A> {
    pub fn new(arguments: &'a [A]) -> Self {
        Self { arguments }
    }

    pub fn check_only(&self, allowed: &[&str]) -> Result<(), ArgumentError> {
        let mut seen = BTreeSet::new();
        for argument in self.arguments {
            if !allowed.contains(&argument.name()) {
                return Err(ArgumentError::Unknown);
            }
            if !seen.insert(argument.name()) {
                return Err(ArgumentError::Duplicate);
            }
        }
        Ok(())
    }

    pub fn value(&self, name: &str) -> Result<Option<&'a A::Value>, ArgumentError> {
        let mut found = None;
        for argument in self
            .arguments
            .iter()
            .filter(|argument| argument.name() == name)
        {
            if found.is_some() {
                return Err(ArgumentError::Duplicate);
            }
            found = Some(argument.value());
        }
        Ok(found)
    }

    pub fn text(&self, name: &str) -> Result<Option<&'a str>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_text().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn required_text(&self, name: &str) -> Result<&'a str, ArgumentError> {
        self.text(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn integer(&self, name: &str) -> Result<Option<i64>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_integer().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn number(&self, name: &str) -> Result<Option<f64>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_number().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn boolean(&self, name: &str) -> Result<Option<bool>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_boolean().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn user(&self, name: &str) -> Result<Option<u64>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_user().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn user_id(&self, name: &str) -> Result<Option<UserId>, ArgumentError> {
        Ok(self.user(name)?.map(UserId::new))
    }

    pub fn channel(&self, name: &str) -> Result<Option<u64>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_channel().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn channel_id(&self, name: &str) -> Result<Option<ChannelId>, ArgumentError> {
        Ok(self.channel(name)?.map(ChannelId::new))
    }

    pub fn role(&self, name: &str) -> Result<Option<u64>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_role().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn role_id(&self, name: &str) -> Result<Option<RoleId>, ArgumentError> {
        Ok(self.role(name)?.map(RoleId::new))
    }

    pub fn required_integer(&self, name: &str) -> Result<i64, ArgumentError> {
        self.integer(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_number(&self, name: &str) -> Result<f64, ArgumentError> {
        self.number(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_boolean(&self, name: &str) -> Result<bool, ArgumentError> {
        self.boolean(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_user(&self, name: &str) -> Result<u64, ArgumentError> {
        self.user(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_user_id(&self, name: &str) -> Result<UserId, ArgumentError> {
        self.user_id(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_channel(&self, name: &str) -> Result<u64, ArgumentError> {
        self.channel(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_channel_id(&self, name: &str) -> Result<ChannelId, ArgumentError> {
        self.channel_id(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_role(&self, name: &str) -> Result<u64, ArgumentError> {
        self.role(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn required_role_id(&self, name: &str) -> Result<RoleId, ArgumentError> {
        self.role_id(name)?.ok_or(ArgumentError::Missing)
    }

    pub fn attachment(
        &self,
        name: &str,
    ) -> Result<Option<&'a <A::Value as ValueView>::AttachmentRef>, ArgumentError> {
        self.value(name)?
            .map(|value| value.as_attachment().ok_or(ArgumentError::WrongType))
            .transpose()
    }

    pub fn required_attachment(
        &self,
        name: &str,
    ) -> Result<&'a <A::Value as ValueView>::AttachmentRef, ArgumentError> {
        self.attachment(name)?.ok_or(ArgumentError::Missing)
    }
}

pub trait AutocompleteView: InvocationView {
    type Choice: ChoiceFactory;

    fn focused_name(&self) -> &str;
    fn focused_value(&self) -> &str;
    fn choice_kind(&self) -> CommandChoiceKind;
}

pub const MAX_AUTOCOMPLETE_CHOICES: usize = 25;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandChoiceKind {
    Text,
    Integer,
    Number,
    Unsupported,
}

/// Collects Discord autocomplete choices without exceeding its response limit.
pub struct CommandChoices<C: ChoiceFactory> {
    choices: Vec<C>,
    kind: CommandChoiceKind,
}

impl<C: ChoiceFactory> CommandChoices<C> {
    fn for_kind(kind: CommandChoiceKind) -> Self {
        Self {
            choices: Vec::new(),
            kind,
        }
    }

    pub fn len(&self) -> usize {
        self.choices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.choices.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.len() == MAX_AUTOCOMPLETE_CHOICES
    }

    /// Appends choices until the Discord response limit is reached.
    pub fn extend(&mut self, choices: impl IntoIterator<Item = C>) -> usize {
        let remaining = MAX_AUTOCOMPLETE_CHOICES.saturating_sub(self.len());
        let before = self.len();
        let kind = self.kind;
        self.choices.extend(
            choices
                .into_iter()
                .filter(move |choice| kind == choice.kind())
                .take(remaining),
        );
        self.len() - before
    }

    pub fn text(&mut self, name: impl Into<String>, value: impl Into<String>) -> bool {
        self.push(C::text(name.into(), value.into()))
    }

    pub fn integer(&mut self, name: impl Into<String>, value: i64) -> bool {
        self.push(C::integer(name.into(), value))
    }

    pub fn number(&mut self, name: impl Into<String>, value: f64) -> bool {
        self.push(C::number(name.into(), value))
    }

    pub fn into_vec(self) -> Vec<C> {
        self.choices
    }

    fn push(&mut self, choice: C) -> bool {
        if self.is_full() || self.kind != choice.kind() {
            return false;
        }
        self.choices.push(choice);
        true
    }
}

pub struct Autocomplete<'a, I: AutocompleteView> {
    event: &'a I,
}

impl<'a, I: AutocompleteView> Autocomplete<'a, I> {
    pub fn new(event: &'a I) -> Self {
        Self { event }
    }

    pub fn command(&self) -> Command<'a, I> {
        Command::new(self.event)
    }

    pub fn args(&self) -> Args<'a, I::Argument> {
        Args::new(self.event.arguments())
    }

    pub fn choices(&self) -> CommandChoices<I::Choice> {
        CommandChoices::for_kind(self.event.choice_kind())
    }

    pub fn choice_kind(&self) -> CommandChoiceKind {
        self.event.choice_kind()
    }

    pub fn focused_name(&self) -> &str {
        self.event.focused_name()
    }

    pub fn query(&self) -> &str {
        self.event.focused_value()
    }
}

pub trait ChoiceFactory: Sized {
    fn text(name: String, value: String) -> Self;
    fn integer(name: String, value: i64) -> Self;
    fn number(name: String, value: f64) -> Self;
    fn kind(&self) -> CommandChoiceKind;
}

pub fn text_choice<C: ChoiceFactory>(name: impl Into<String>, value: impl Into<String>) -> C {
    C::text(name.into(), value.into())
}

pub fn integer_choice<C: ChoiceFactory>(name: impl Into<String>, value: i64) -> C {
    C::integer(name.into(), value)
}

pub fn number_choice<C: ChoiceFactory>(name: impl Into<String>, value: f64) -> C {
    C::number(name.into(), value)
}

/// Connects a generated WIT `storage-kv` binding to ergonomic byte and JSON operations.
#[macro_export]
macro_rules! storage_api {
    ($name:ident, $api_module:ident, $api:path, $error:path) => {
        use $api as $api_module;
        pub struct $name;

        impl $name {
            pub async fn get(key: impl Into<String>) -> Result<Option<Vec<u8>>, $error> {
                $api_module::get(key.into()).await
            }

            pub async fn set(
                key: impl Into<String>,
                value: impl Into<Vec<u8>>,
            ) -> Result<(), $error> {
                $api_module::set(key.into(), value.into()).await
            }

            pub async fn compare_exchange(
                key: impl Into<String>,
                expected: Option<Vec<u8>>,
                replacement: Option<Vec<u8>>,
            ) -> Result<bool, $error> {
                $api_module::compare_exchange(key.into(), expected, replacement).await
            }

            pub async fn delete(key: impl Into<String>) -> Result<bool, $error> {
                $api_module::delete(key.into()).await
            }

            pub async fn get_json<T: $crate::__private::serde::de::DeserializeOwned>(
                key: impl Into<String>,
            ) -> Result<Option<T>, $error> {
                Self::get(key)
                    .await?
                    .map(|bytes| {
                        $crate::__private::serde_json::from_slice(&bytes)
                            .map_err(|_| <$error>::InvalidResult)
                    })
                    .transpose()
            }

            pub async fn get_json_or_default<
                T: $crate::__private::serde::de::DeserializeOwned + Default,
            >(
                key: impl Into<String>,
            ) -> Result<T, $error> {
                Ok(Self::get_json(key).await?.unwrap_or_default())
            }

            pub async fn set_json<T: $crate::__private::serde::Serialize + ?Sized>(
                key: impl Into<String>,
                value: &T,
            ) -> Result<(), $error> {
                let bytes =
                    $crate::__private::serde_json::to_vec(value).map_err(|_| <$error>::Internal)?;
                Self::set(key, bytes).await
            }

            /// The update closure can run again after a concurrent write; keep it free of side effects.
            pub async fn update_json<T, R>(
                key: impl Into<String>,
                attempts: usize,
                mut update: impl FnMut(&mut T) -> Result<R, $error>,
            ) -> Result<R, $error>
            where
                T: $crate::__private::serde::de::DeserializeOwned
                    + $crate::__private::serde::Serialize
                    + Default,
            {
                let key = key.into();
                for _ in 0..attempts {
                    let expected = Self::get(key.clone()).await?;
                    let mut value = match expected.as_deref() {
                        Some(bytes) => $crate::__private::serde_json::from_slice(bytes)
                            .map_err(|_| <$error>::InvalidResult)?,
                        None => T::default(),
                    };
                    let result = update(&mut value)?;
                    let replacement = $crate::__private::serde_json::to_vec(&value)
                        .map_err(|_| <$error>::Internal)?;
                    if Self::compare_exchange(key.clone(), expected, Some(replacement)).await? {
                        return Ok(result);
                    }
                }
                Err(<$error>::Busy)
            }
        }
    };
}

/// Connects generated WIT `plugin-config` bindings to typed Serde configuration.
#[macro_export]
macro_rules! config_api {
    ($name:ident, $api_module:ident, $api:path, $error:path) => {
        use $api as $api_module;
        pub struct $name;

        impl $name {
            pub async fn raw() -> Result<String, $error> {
                $api_module::get().await
            }

            pub async fn get<T: $crate::__private::serde::de::DeserializeOwned>()
            -> Result<T, $error> {
                let value = Self::raw().await?;
                $crate::__private::serde_json::from_str(&value)
                    .map_err(|_| <$error>::InvalidArgument)
            }

            pub async fn get_or_default<
                T: $crate::__private::serde::de::DeserializeOwned + Default,
            >() -> Result<T, $error> {
                let value = Self::raw().await?;
                if value.trim().is_empty() || value.trim() == "{}" {
                    Ok(T::default())
                } else {
                    $crate::__private::serde_json::from_str(&value)
                        .map_err(|_| <$error>::InvalidArgument)
                }
            }
        }
    };
}

/// Connects generated WIT command types to the SDK's Rust helpers.
#[macro_export]
macro_rules! command_api {
    ($types:ident) => {
        impl $crate::InvocationView for $types::Invocation {
            type Argument = $types::Argument;

            fn id(&self) -> &str {
                &self.id
            }
            fn root(&self) -> &str {
                &self.root
            }
            fn path(&self) -> &[String] {
                &self.path
            }
            fn arguments(&self) -> &[Self::Argument] {
                &self.arguments
            }
            fn guild(&self) -> u64 {
                self.guild
            }
            fn channel(&self) -> u64 {
                self.channel
            }
            fn user(&self) -> u64 {
                self.user
            }
            fn is_guild_admin(&self) -> bool {
                self.guild_admin
            }
            fn is_bot_admin(&self) -> bool {
                self.bot_admin
            }
        }

        impl $crate::InvocationView for $types::AutocompleteInvocation {
            type Argument = $types::Argument;

            fn id(&self) -> &str {
                &self.id
            }
            fn root(&self) -> &str {
                &self.root
            }
            fn path(&self) -> &[String] {
                &self.path
            }
            fn arguments(&self) -> &[Self::Argument] {
                &self.arguments
            }
            fn guild(&self) -> u64 {
                self.guild
            }
            fn channel(&self) -> u64 {
                self.channel
            }
            fn user(&self) -> u64 {
                self.user
            }
            fn is_guild_admin(&self) -> bool {
                self.guild_admin
            }
            fn is_bot_admin(&self) -> bool {
                self.bot_admin
            }
        }

        impl $crate::AutocompleteView for $types::AutocompleteInvocation {
            type Choice = $types::CommandChoice;

            fn focused_name(&self) -> &str {
                &self.focused_name
            }
            fn focused_value(&self) -> &str {
                &self.focused_value
            }

            fn choice_kind(&self) -> $crate::CommandChoiceKind {
                use $types::ArgumentKind;
                match self.focused_kind {
                    ArgumentKind::Text => $crate::CommandChoiceKind::Text,
                    ArgumentKind::Integer => $crate::CommandChoiceKind::Integer,
                    ArgumentKind::Number => $crate::CommandChoiceKind::Number,
                    _ => $crate::CommandChoiceKind::Unsupported,
                }
            }
        }

        impl $crate::ArgumentView for $types::Argument {
            type Value = $types::ArgumentValue;
            fn name(&self) -> &str {
                &self.name
            }
            fn value(&self) -> &Self::Value {
                &self.value
            }
        }

        impl $crate::ValueView for $types::ArgumentValue {
            type AttachmentRef = $types::Attachment;

            fn as_text(&self) -> Option<&str> {
                if let Self::Text(value) = self {
                    Some(value)
                } else {
                    None
                }
            }
            fn as_integer(&self) -> Option<i64> {
                if let Self::Integer(value) = self {
                    Some(*value)
                } else {
                    None
                }
            }
            fn as_number(&self) -> Option<f64> {
                if let Self::Number(value) = self {
                    Some(*value)
                } else {
                    None
                }
            }
            fn as_boolean(&self) -> Option<bool> {
                if let Self::Boolean(value) = self {
                    Some(*value)
                } else {
                    None
                }
            }
            fn as_user(&self) -> Option<u64> {
                if let Self::User(value) = self {
                    Some(*value)
                } else {
                    None
                }
            }
            fn as_channel(&self) -> Option<u64> {
                if let Self::Channel(value) = self {
                    Some(*value)
                } else {
                    None
                }
            }
            fn as_role(&self) -> Option<u64> {
                if let Self::Role(value) = self {
                    Some(*value)
                } else {
                    None
                }
            }
            fn as_attachment(&self) -> Option<&Self::AttachmentRef> {
                if let Self::Attachment(value) = self {
                    Some(value)
                } else {
                    None
                }
            }
        }

        impl $crate::AttachmentView for $types::Attachment {
            fn id(&self) -> u64 {
                self.id
            }
            fn name(&self) -> &str {
                &self.name
            }
            fn length(&self) -> u64 {
                self.length
            }
            fn mime(&self) -> Option<&str> {
                self.mime.as_deref()
            }
        }

        impl $crate::ChoiceFactory for $types::CommandChoice {
            fn text(name: String, value: String) -> Self {
                Self {
                    name,
                    value: $types::CommandChoiceValue::Text(value),
                }
            }
            fn integer(name: String, value: i64) -> Self {
                Self {
                    name,
                    value: $types::CommandChoiceValue::Integer(value),
                }
            }
            fn number(name: String, value: f64) -> Self {
                Self {
                    name,
                    value: $types::CommandChoiceValue::Number(value),
                }
            }
            fn kind(&self) -> $crate::CommandChoiceKind {
                match &self.value {
                    $types::CommandChoiceValue::Text(_) => $crate::CommandChoiceKind::Text,
                    $types::CommandChoiceValue::Integer(_) => $crate::CommandChoiceKind::Integer,
                    $types::CommandChoiceValue::Number(_) => $crate::CommandChoiceKind::Number,
                }
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::{ChoiceFactory, CommandChoiceKind, CommandChoices, MAX_AUTOCOMPLETE_CHOICES};

    struct Choice(String, String, CommandChoiceKind);

    impl ChoiceFactory for Choice {
        fn text(name: String, value: String) -> Self {
            Self(name, value, CommandChoiceKind::Text)
        }

        fn integer(name: String, value: i64) -> Self {
            Self(name, value.to_string(), CommandChoiceKind::Integer)
        }

        fn number(name: String, value: f64) -> Self {
            Self(name, value.to_string(), CommandChoiceKind::Number)
        }

        fn kind(&self) -> CommandChoiceKind {
            self.2
        }
    }

    #[test]
    fn command_choices_stop_at_discord_limit() {
        let mut visited = 0;
        let mut choices = CommandChoices::<Choice>::for_kind(CommandChoiceKind::Text);
        let added = choices.extend((0..100).map(|value| {
            visited += 1;
            Choice::text(value.to_string(), value.to_string())
        }));

        assert_eq!(added, MAX_AUTOCOMPLETE_CHOICES);
        assert_eq!(visited, MAX_AUTOCOMPLETE_CHOICES);
        assert!(choices.is_full());
        assert!(!choices.text("overflow", "ignored"));
        let choices = choices.into_vec();
        assert_eq!(choices.len(), MAX_AUTOCOMPLETE_CHOICES);
        assert_eq!(choices[0].0, "0");
        assert_eq!(choices[0].1, "0");
    }

    #[test]
    fn command_choices_match_the_focused_option_kind() {
        let mut choices = CommandChoices::<Choice>::for_kind(CommandChoiceKind::Text);
        assert!(choices.text("text", "value"));
        assert!(!choices.integer("integer", 1));
        assert_eq!(
            choices.extend([
                Choice::integer("other".into(), 2),
                Choice::text("second".into(), "value".into()),
            ]),
            1
        );
        assert!(
            choices
                .into_vec()
                .iter()
                .all(|choice| choice.kind() == CommandChoiceKind::Text)
        );

        let mut unsupported = CommandChoices::<Choice>::for_kind(CommandChoiceKind::Unsupported);
        assert!(!unsupported.text("text", "value"));
        assert!(unsupported.is_empty());
    }
}
