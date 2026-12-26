wit_bindgen::generate!({
    generate_all,
    path: "../../docs/wasi-api-scopes/wit",
    inline: r#"
        package nelfie:builtin-voice-channel;
        world guest {
            import nelfie:api/plugin-config@0.2.0;
            import nelfie:api/storage-kv@0.2.0;
            import nelfie:api/discord-current-user@0.2.0;
            import nelfie:api/discord-event@0.2.0;
            import nelfie:api/discord-message@0.2.0;
            import nelfie:api/discord-interaction@0.2.0;
            import nelfie:api/discord-voice@0.2.0;
            import nelfie:api/discord-voice-audio@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
            export nelfie:api/command-service@0.2.0;
            export nelfie:api/command-autocomplete-service@0.2.0;
            export nelfie:api/lm-tool-service@0.2.0;
        }
    "#,
});

use exports::nelfie::api::{
    command_autocomplete_service::Guest as CommandAutocompleteGuest,
    command_service::Guest as CommandGuest, lifecycle::Guest as LifecycleGuest,
    lm_tool_service::Guest as ToolGuest,
};
use futures::{
    FutureExt, SinkExt, StreamExt,
    channel::{mpsc, oneshot},
};
use nelfie::api::{
    common::{Binary, CallError, Caller, File},
    discord_current_user, discord_event, discord_interaction, discord_message, discord_types,
    discord_types::{
        ArgumentValue, AutocompleteInvocation, Button, ButtonTarget, CommandChoice, DiscordError,
        Draft, EditMessage, Embed, Event, EventFilter, EventKind, Invocation, MessageRef,
        VoiceState,
    },
    discord_voice, discord_voice_audio,
    lm_types::{ToolContext, ToolDefinition, ToolId, ToolValue},
};
nelfie_plugin_sdk::storage_api!(
    Storage,
    storage_api_binding,
    nelfie::api::storage_kv,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::config_api!(
    PluginConfig,
    config_api_binding,
    nelfie::api::plugin_config,
    nelfie::api::common::CallError
);
nelfie_plugin_sdk::current_user_api!(BotIdentity, discord_current_user, DiscordError);
nelfie_plugin_sdk::voice_api!(
    DiscordVoice,
    discord_voice,
    discord_voice_audio,
    VoiceState,
    discord_types::VoiceInputI16,
    Vec<i16>,
    discord_types::VoiceInputF32,
    Vec<f32>,
    DiscordError
);
nelfie_plugin_sdk::event_filter_api!(VoiceEventFilter, EventFilter, EventKind);
nelfie_plugin_sdk::draft_api!(
    MessageDraft,
    Draft,
    Embed,
    File,
    Button,
    nelfie::api::discord_types::MentionPolicy
);
nelfie_plugin_sdk::message_api!(
    DiscordMessages,
    SendMessageBuilder,
    discord_message,
    discord_types,
    DiscordError
);
nelfie_plugin_sdk::wasi_http_api!(wasi_http);
nelfie_plugin_sdk::command_api!(discord_types);
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use url::Url;
use wasip3::http::types::{ErrorCode, Fields, Method};

const TOOL_NAME: &str = "speak";
const SAMPLE_RATE: u32 = 48_000;
const SAMPLES_PER_FRAME: usize = 1_920;
const BYTES_PER_FRAME: usize = SAMPLES_PER_FRAME * 2;
const MAX_TEXT_CHARS: usize = 2_000;
const MAX_PCM_BYTES: usize = 4 * 1024 * 1024;
const MAX_WAV_BYTES: usize = 4 * 1024 * 1024;
const MAX_DICTIONARY_ENTRIES: usize = 256;
const DICTIONARY_PAGE_SIZE: usize = 10;
const AUDIO_QUEUE_CAPACITY: usize = 4;
const SPEECH_EVENT_QUEUE_CAPACITY: usize = 4;
const BUTTON_EVENT_QUEUE_CAPACITY: usize = 16;
const PCM_FRAME_QUEUE_CAPACITY: usize = 2;
const MAX_PARALLEL_COUNT: u8 = 4;
const MAX_CAS_ATTEMPTS: usize = 16;
const CONNECTION_KEY: &str = "voice/connection";
const CHANNEL_PREFIX: &str = "voice/channel/";
const USER_PREFIX: &str = "voice/user/";
static AUTO_LEAVE_TASKS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

struct Plugin;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    base_url: String,
    speaker: u32,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VoiceSettings {
    speaker: Option<u32>,
    speed: Option<f64>,
    pitch: Option<f64>,
    pan: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
struct ChannelSettings {
    auto_read: bool,
    system_read: bool,
    parallel_count: u8,
}

impl Default for ChannelSettings {
    fn default() -> Self {
        Self {
            auto_read: false,
            system_read: false,
            parallel_count: 1,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DictionaryEntry {
    source: String,
    target: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VoiceConnection {
    id: String,
    channel: u64,
    text_channel: u64,
}

enum JoinError {
    VoiceStateUnavailable,
    Call(CallError),
}

impl From<CallError> for JoinError {
    fn from(error: CallError) -> Self {
        Self::Call(error)
    }
}

impl JoinError {
    fn into_call_error(self) -> CallError {
        match self {
            Self::VoiceStateUnavailable => CallError::NotFound,
            Self::Call(error) => error,
        }
    }
}

struct Playback {
    frames: mpsc::Receiver<Vec<f32>>,
    parallel_count: u8,
    cancel: oneshot::Sender<()>,
}

struct QueuedPcm {
    sender: mpsc::Sender<Vec<f32>>,
    cancelled: ProducerCancellation,
}

type CancelSignal = futures::future::Shared<oneshot::Receiver<()>>;

#[derive(Clone)]
struct QueueCancellation {
    signal: CancelSignal,
    sender: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

impl QueueCancellation {
    fn new() -> Self {
        let (sender, receiver) = oneshot::channel();
        Self {
            signal: receiver.shared(),
            sender: Arc::new(Mutex::new(Some(sender))),
        }
    }

    fn cancel(&self) {
        if let Ok(mut sender) = self.sender.lock()
            && let Some(sender) = sender.take()
        {
            let _ = sender.send(());
        }
    }
}

#[derive(Clone)]
struct ProducerCancellation {
    job: CancelSignal,
    queue: CancelSignal,
}

impl ProducerCancellation {
    async fn cancelled(self) {
        let job = self.job.map(|_| ()).fuse();
        let queue = self.queue.map(|_| ()).fuse();
        futures::pin_mut!(job, queue);
        futures::select! {
            _ = job => {},
            _ = queue => {},
        }
    }
}

type PlaybackStreamWriter = wit_bindgen::rt::async_support::StreamWriter<Vec<f32>>;

struct PlaybackQueue {
    connection: Option<String>,
    pending: VecDeque<Playback>,
    queued: usize,
    audio: Option<Arc<futures::lock::Mutex<PlaybackStreamWriter>>>,
    completed: Option<oneshot::Receiver<Result<(), CallError>>>,
    draining: bool,
    closing: bool,
    drain_waiters: Vec<oneshot::Sender<()>>,
    cancellation: QueueCancellation,
}

struct PlaybackQueueGuard;

impl Drop for PlaybackQueueGuard {
    fn drop(&mut self) {
        if let Some(queue) = PLAYBACK_QUEUE.get()
            && let Ok(mut state) = queue.lock()
        {
            if let Some(queue) = state.as_ref() {
                queue.cancellation.cancel();
            }
            *state = None;
        }
    }
}

fn route_lifecycle_event(
    event: Event,
    speech: &mut mpsc::Sender<Event>,
    buttons: &mut mpsc::Sender<Event>,
) {
    match event {
        Event::MessageCreated(_) | Event::VoiceStateChanged(_) => {
            let _ = speech.try_send(event);
        }
        Event::ButtonInvoked(_) => {
            let _ = buttons.try_send(event);
        }
        _ => {}
    }
}

fn bounded_event_channel(capacity: usize) -> (mpsc::Sender<Event>, mpsc::Receiver<Event>) {
    // futures::mpsc reserves one queue slot for each sender.
    mpsc::channel(capacity - 1)
}

fn pcm_frame_channel() -> (mpsc::Sender<Vec<f32>>, mpsc::Receiver<Vec<f32>>) {
    mpsc::channel(PCM_FRAME_QUEUE_CAPACITY - 1)
}

static PLAYBACK_QUEUE: OnceLock<Mutex<Option<PlaybackQueue>>> = OnceLock::new();

fn default_base_url() -> String {
    "http://127.0.0.1:50021".to_owned()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: default_base_url(),
            speaker: 2,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    channel_id: String,
    text: String,
}

#[derive(Clone, Copy)]
struct SpeechParameters {
    speaker: u32,
    speed: f64,
    pitch: f64,
    pan: f64,
}

struct Synthesized {
    wav: Vec<u8>,
    speaker: u32,
}

#[derive(Deserialize)]
struct VoicevoxSpeaker {
    name: String,
    styles: Vec<VoicevoxStyle>,
}

#[derive(Deserialize)]
struct VoicevoxStyle {
    name: String,
    id: u32,
}

impl Config {
    fn endpoint(&self, path: &str) -> Result<Url, CallError> {
        let mut url = Url::parse(&self.base_url).map_err(|_| CallError::InvalidArgument)?;
        if !matches!(url.scheme(), "http" | "https")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err(CallError::InvalidArgument);
        }
        url.set_path(path);
        Ok(url)
    }
}

fn tool_id() -> ToolId {
    ToolId {
        plugin: "voice-channel".to_owned(),
        name: TOOL_NAME.to_owned(),
    }
}

fn voice_tool_id() -> ToolId {
    ToolId {
        plugin: "voice-channel".to_owned(),
        name: "voicevox".to_owned(),
    }
}

async fn config() -> Result<Config, CallError> {
    let config = PluginConfig::get_or_default::<Config>().await?;
    config.endpoint("audio_query")?;
    Ok(config)
}

fn install_playback_queue() -> Result<(), CallError> {
    let mut state = PLAYBACK_QUEUE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| CallError::Internal)?;
    if state.is_some() {
        return Err(CallError::Conflict);
    }
    *state = Some(PlaybackQueue {
        connection: None,
        pending: VecDeque::new(),
        queued: 0,
        audio: None,
        completed: None,
        draining: false,
        closing: false,
        drain_waiters: Vec::new(),
        cancellation: QueueCancellation::new(),
    });
    Ok(())
}

fn clear_playback_queue() {
    if let Some(queue) = PLAYBACK_QUEUE.get()
        && let Ok(mut queue) = queue.lock()
    {
        *queue = None;
    }
}

async fn connect_playback(id: String) -> Result<(), CallError> {
    let (writer, stream) = wit_stream::new::<Vec<f32>>();
    let completed = DiscordVoice::from_id(id.clone())
        .send_f32(stream)
        .await
        .map_err(map_discord_error)?;
    let (done, completion) = oneshot::channel();
    wit_bindgen::spawn_local(async move {
        let _ = done.send(completed.into_future().await.map_err(map_discord_error));
    });

    let mut state = PLAYBACK_QUEUE
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| CallError::Internal)?;
    let queue = state.as_mut().ok_or(CallError::NotFound)?;
    if queue.audio.is_some() || queue.draining {
        return Err(CallError::Conflict);
    }
    queue.cancellation = QueueCancellation::new();
    queue.connection = Some(id);
    queue.audio = Some(Arc::new(futures::lock::Mutex::new(writer)));
    queue.completed = Some(completion);
    queue.closing = false;
    Ok(())
}

async fn disconnect_playback() -> Result<(), CallError> {
    let (drain, cancellation) = {
        let mut state = PLAYBACK_QUEUE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| CallError::Internal)?;
        let queue = state.as_mut().ok_or(CallError::NotFound)?;
        queue.closing = true;
        let cancellation = queue.cancellation.clone();
        let drain = if queue.draining {
            let (sender, receiver) = oneshot::channel();
            queue.drain_waiters.push(sender);
            Some(receiver)
        } else {
            None
        };
        (drain, cancellation)
    };
    cancellation.cancel();
    if let Some(drain) = drain {
        drain.await.map_err(|_| CallError::Cancelled)?;
    }

    let (audio, completed) = {
        let mut state = PLAYBACK_QUEUE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| CallError::Internal)?;
        let queue = state.as_mut().ok_or(CallError::NotFound)?;
        queue.pending.clear();
        queue.queued = 0;
        queue.connection = None;
        queue.closing = false;
        (queue.audio.take(), queue.completed.take())
    };
    drop(audio);
    if let Some(completed) = completed {
        completed.await.unwrap_or(Err(CallError::Unavailable))?;
    }
    Ok(())
}

fn enqueue_speech(id: String, parallel_count: u8) -> Result<QueuedPcm, CallError> {
    if !(1..=MAX_PARALLEL_COUNT).contains(&parallel_count) {
        return Err(CallError::InvalidArgument);
    }
    let (sender, receiver) = pcm_frame_channel();
    let (cancel, cancelled) = oneshot::channel();
    let (start, queue_cancelled) = {
        let mut state = PLAYBACK_QUEUE
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map_err(|_| CallError::Internal)?;
        let queue = state.as_mut().ok_or(CallError::NotFound)?;
        if queue.closing || queue.connection.as_deref() != Some(id.as_str()) {
            return Err(CallError::NotFound);
        }
        if queue.queued >= AUDIO_QUEUE_CAPACITY {
            return Err(CallError::Busy);
        }
        let audio = queue.audio.as_ref().ok_or(CallError::Unavailable)?.clone();
        let queue_cancelled = queue.cancellation.signal.clone();
        queue.pending.push_back(Playback {
            frames: receiver,
            parallel_count,
            cancel,
        });
        queue.queued += 1;
        let start = if queue.draining {
            None
        } else {
            queue.draining = true;
            Some(audio)
        };
        (start, queue_cancelled)
    };
    if let Some(audio) = start {
        wit_bindgen::spawn_local(async move { drain_playback(audio).await });
    }
    Ok(QueuedPcm {
        sender,
        cancelled: ProducerCancellation {
            job: cancelled.shared(),
            queue: queue_cancelled,
        },
    })
}

async fn drain_playback(audio: Arc<futures::lock::Mutex<PlaybackStreamWriter>>) {
    let mut active = Vec::new();
    loop {
        {
            let Ok(mut state) = PLAYBACK_QUEUE.get_or_init(|| Mutex::new(None)).lock() else {
                return;
            };
            let Some(queue) = state.as_mut() else {
                return;
            };
            if active.is_empty()
                && let Some(next) = queue.pending.pop_front()
            {
                active.push(next);
            }
            if let Some(first) = active.first() {
                let parallel_count = first.parallel_count as usize;
                while active.len() < parallel_count {
                    let Some(next) = queue.pending.front() else {
                        break;
                    };
                    if next.parallel_count as usize != parallel_count {
                        break;
                    }
                    active.push(queue.pending.pop_front().unwrap());
                }
            }
            if active.is_empty() {
                queue.draining = false;
                let waiters = std::mem::take(&mut queue.drain_waiters);
                drop(state);
                for waiter in waiters {
                    let _ = waiter.send(());
                }
                return;
            }
        }

        let mut mixed = vec![0.0_f32; SAMPLES_PER_FRAME];
        let mut has_audio = false;
        let mut ended = 0;
        for index in (0..active.len()).rev() {
            match active[index].frames.next().await {
                Some(frame) if frame.len() == SAMPLES_PER_FRAME => {
                    has_audio = true;
                    for (target, sample) in mixed.iter_mut().zip(frame) {
                        *target += sample;
                    }
                }
                Some(_) => {
                    active.remove(index);
                    ended += 1;
                }
                None => {
                    active.remove(index);
                    ended += 1;
                }
            }
        }
        if ended > 0
            && let Ok(mut state) = PLAYBACK_QUEUE.get_or_init(|| Mutex::new(None)).lock()
            && let Some(queue) = state.as_mut()
        {
            queue.queued = queue.queued.saturating_sub(ended);
        }
        if !has_audio {
            continue;
        }
        let frame = mixed
            .into_iter()
            .map(|sample| sample.clamp(-1.0, 1.0))
            .collect();

        if audio.lock().await.write_one(frame).await.is_some() {
            let waiters = {
                let Ok(mut state) = PLAYBACK_QUEUE.get_or_init(|| Mutex::new(None)).lock() else {
                    return;
                };
                let Some(queue) = state.as_mut() else {
                    return;
                };
                for playback in active.drain(..).chain(queue.pending.drain(..)) {
                    let _ = playback.cancel.send(());
                }
                queue.queued = 0;
                queue.connection = None;
                queue.audio = None;
                queue.draining = false;
                std::mem::take(&mut queue.drain_waiters)
            };
            for waiter in waiters {
                let _ = waiter.send(());
            }
            return;
        }
    }
}
fn channel_key(channel: u64) -> String {
    format!("{CHANNEL_PREFIX}{channel}/settings")
}

fn channel_dictionary_key(channel: u64) -> String {
    format!("{CHANNEL_PREFIX}{channel}/dictionary")
}

fn user_key(user: u64) -> String {
    format!("{USER_PREFIX}{user}/settings")
}

fn user_dictionary_key(user: u64) -> String {
    format!("{USER_PREFIX}{user}/dictionary")
}

async fn kv_json<T>(key: String) -> Result<T, CallError>
where
    T: for<'de> Deserialize<'de> + Default,
{
    Storage::get_json_or_default(key).await
}

async fn kv_json_value<T>(key: String) -> Result<Option<T>, CallError>
where
    T: for<'de> Deserialize<'de>,
{
    Storage::get_json(key).await
}

async fn update_json<T, F>(key: String, mut update: F) -> Result<T, CallError>
where
    T: for<'de> Deserialize<'de> + Serialize + Default + Clone,
    F: FnMut(&mut T) -> Result<(), CallError>,
{
    Storage::update_json(key, MAX_CAS_ATTEMPTS, |value| {
        update(value)?;
        Ok(value.clone())
    })
    .await
}

async fn read_channel_settings(channel: u64) -> Result<ChannelSettings, CallError> {
    kv_json(channel_key(channel)).await
}

async fn read_user_settings(user: u64) -> Result<VoiceSettings, CallError> {
    kv_json(user_key(user)).await
}

async fn read_connection() -> Result<Option<VoiceConnection>, CallError> {
    kv_json_value(CONNECTION_KEY.to_owned()).await
}

async fn write_connection(connection: &VoiceConnection) -> Result<(), CallError> {
    Storage::set_json(CONNECTION_KEY, connection).await
}

async fn read_dictionary(key: String) -> Result<Vec<DictionaryEntry>, CallError> {
    kv_json(key).await
}

async fn change_dictionary(
    key: String,
    source: &str,
    target: Option<&str>,
) -> Result<bool, CallError> {
    Storage::update_json::<Vec<DictionaryEntry>, _>(key, MAX_CAS_ATTEMPTS, |entries| {
        if let Some(index) = entries.iter().position(|entry| entry.source == source) {
            if let Some(target) = target {
                entries[index].target = target.to_owned();
            } else {
                entries.remove(index);
            }
            return Ok(true);
        }
        if let Some(target) = target {
            if entries.len() >= MAX_DICTIONARY_ENTRIES {
                return Err(CallError::LimitExceeded);
            }
            entries.push(DictionaryEntry {
                source: source.to_owned(),
                target: target.to_owned(),
            });
            return Ok(true);
        }
        Ok(false)
    })
    .await
}

async fn apply_dictionaries(user: u64, channel: u64, input: &str) -> Result<String, CallError> {
    let mut dictionary = read_dictionary(channel_dictionary_key(channel)).await?;
    let user_entries = read_dictionary(user_dictionary_key(user)).await?;
    for entry in user_entries {
        if let Some(existing) = dictionary
            .iter_mut()
            .find(|existing| existing.source == entry.source)
        {
            *existing = entry;
        } else {
            dictionary.push(entry);
        }
    }
    dictionary.sort_by(|left, right| {
        right
            .source
            .chars()
            .count()
            .cmp(&left.source.chars().count())
            .then_with(|| left.source.cmp(&right.source))
    });
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while cursor < input.len() {
        let rest = &input[cursor..];
        if let Some(entry) = dictionary
            .iter()
            .find(|entry| rest.starts_with(&entry.source))
        {
            output.push_str(&entry.target);
            cursor += entry.source.len();
        } else {
            let character = rest.chars().next().ok_or(CallError::InvalidResult)?;
            output.push(character);
            cursor += character.len_utf8();
        }
    }
    Ok(output)
}

fn parse_channel_id(value: &str) -> Result<u64, CallError> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(CallError::InvalidArgument);
    }
    let channel = value.parse().map_err(|_| CallError::InvalidArgument)?;
    if channel == 0 {
        return Err(CallError::InvalidArgument);
    }
    Ok(channel)
}

fn speech_parameters(config: &Config, settings: &VoiceSettings) -> SpeechParameters {
    SpeechParameters {
        speaker: settings.speaker.unwrap_or(config.speaker),
        speed: settings.speed.unwrap_or(1.0),
        pitch: settings.pitch.unwrap_or(0.0),
        pan: settings.pan.unwrap_or(0.0),
    }
}

async fn synthesize(
    config: &Config,
    parameters: SpeechParameters,
    text: &str,
) -> Result<Synthesized, CallError> {
    let response = synthesis_response(config, parameters, text).await?;
    let wav = response.body.collect().await.map_err(map_wasi_http_error)?;
    let wav = decode_wav(wav, parameters.pan)?;
    Ok(Synthesized {
        wav,
        speaker: parameters.speaker,
    })
}

async fn synthesis_response(
    config: &Config,
    parameters: SpeechParameters,
    text: &str,
) -> Result<wasi_http::StreamReply, CallError> {
    let mut query_url = config.endpoint("audio_query")?;
    query_url
        .query_pairs_mut()
        .append_pair("speaker", &parameters.speaker.to_string())
        .append_pair("enable_katakana_english", "false")
        .append_pair("text", text);
    let mut query: Value =
        serde_json::from_slice(&request(Method::Post, query_url, Some(Vec::new())).await?)
            .map_err(|_| CallError::InvalidResult)?;
    let query_object = query.as_object_mut().ok_or(CallError::InvalidResult)?;
    query_object.insert("outputSamplingRate".to_owned(), json!(SAMPLE_RATE));
    query_object.insert("outputStereo".to_owned(), json!(true));
    query_object.insert("speedScale".to_owned(), json!(parameters.speed));
    query_object.insert("pitchScale".to_owned(), json!(parameters.pitch));

    let mut synthesis_url = config.endpoint("synthesis")?;
    synthesis_url
        .query_pairs_mut()
        .append_pair("speaker", &parameters.speaker.to_string());
    let body = serde_json::to_vec(&query).map_err(|_| CallError::InvalidResult)?;
    let headers = Fields::new();
    headers
        .set("content-type", &[b"application/json".to_vec()])
        .map_err(|_| CallError::InvalidArgument)?;
    let response = wasi_http::send_stream(
        Method::Post,
        synthesis_url,
        headers,
        Some(body),
        Some(MAX_WAV_BYTES),
        MAX_WAV_BYTES,
    )
    .await
    .map_err(map_wasi_http_error)?;
    if !(200..300).contains(&response.status) {
        return Err(CallError::Unavailable);
    }
    Ok(response)
}

async fn list_speakers(config: &Config) -> Result<Vec<VoicevoxSpeaker>, CallError> {
    let url = config.endpoint("speakers")?;
    serde_json::from_slice(&request(Method::Get, url, None).await?)
        .map_err(|_| CallError::InvalidResult)
}

async fn find_style_id(config: &Config, speaker: &str, style: &str) -> Result<u32, CallError> {
    let speakers = list_speakers(config).await?;
    let voice = speakers
        .into_iter()
        .find(|voice| voice.name.eq_ignore_ascii_case(speaker.trim()))
        .ok_or(CallError::NotFound)?;
    let style = style.trim();
    match style.parse::<u32>() {
        Ok(id) => voice
            .styles
            .into_iter()
            .find(|item| item.id == id)
            .map(|item| item.id),
        Err(_) => voice
            .styles
            .into_iter()
            .find(|item| item.name.eq_ignore_ascii_case(style))
            .map(|item| item.id),
    }
    .ok_or(CallError::NotFound)
}

impl CommandAutocompleteGuest for Plugin {
    async fn autocomplete(event: AutocompleteInvocation) -> Result<Vec<CommandChoice>, CallError> {
        let autocomplete = nelfie_plugin_sdk::Autocomplete::new(&event);
        if autocomplete.choice_kind() != nelfie_plugin_sdk::CommandChoiceKind::Text {
            return Ok(Vec::new());
        }
        let command = autocomplete.command();
        if autocomplete.focused_name() == "source" {
            let kind = if command.is_path(&["dict-delete"]) {
                "c"
            } else if command.is_path(&["dict-user-delete"]) {
                "u"
            } else {
                return Ok(Vec::new());
            };
            let Ok(mut entries) =
                read_dictionary(dictionary_key(kind, event.user, event.channel)).await
            else {
                return Ok(Vec::new());
            };
            let query = autocomplete.query().trim().to_lowercase();
            entries.sort_by(|left, right| left.source.cmp(&right.source));
            let mut choices = autocomplete.choices();
            choices.extend(
                entries
                    .into_iter()
                    .map(|entry| entry.source)
                    .filter(|source| {
                        source.chars().count() <= 100 && source.to_lowercase().contains(&query)
                    })
                    .map(|source| nelfie_plugin_sdk::text_choice(source.clone(), source)),
            );
            return Ok(choices.into_vec());
        }
        if !command.is_path(&["speaker"]) {
            return Ok(Vec::new());
        }
        let Ok(config) = config().await else {
            return Ok(Vec::new());
        };
        let Ok(speakers) = list_speakers(&config).await else {
            return Ok(Vec::new());
        };
        let query = autocomplete.query().trim().to_lowercase();
        let mut choices = autocomplete.choices();
        match autocomplete.focused_name() {
            "speaker" => {
                choices.extend(
                    speakers
                        .into_iter()
                        .map(|speaker| speaker.name)
                        .filter(|name| name.to_lowercase().contains(&query))
                        .map(|name| nelfie_plugin_sdk::text_choice(name.clone(), name)),
                );
            }
            "style" => {
                let Ok(Some(name)) = autocomplete.args().text("speaker") else {
                    return Ok(Vec::new());
                };
                let Some(speaker) = speakers
                    .into_iter()
                    .find(|speaker| speaker.name.eq_ignore_ascii_case(name.trim()))
                else {
                    return Ok(Vec::new());
                };
                choices.extend(
                    speaker
                        .styles
                        .into_iter()
                        .filter(|style| style.name.to_lowercase().contains(&query))
                        .map(|style| {
                            nelfie_plugin_sdk::text_choice(
                                format!("{} (Style {})", style.name, style.id),
                                style.name,
                            )
                        }),
                );
            }
            _ => return Ok(Vec::new()),
        }
        Ok(choices.into_vec())
    }
}

async fn request(method: Method, url: Url, body: Option<Vec<u8>>) -> Result<Vec<u8>, CallError> {
    let headers = Fields::new();
    if body.is_some() {
        headers
            .set("content-type", &[b"application/json".to_vec()])
            .map_err(|_| CallError::InvalidArgument)?;
    }
    let reply = wasi_http::send(
        method,
        url,
        headers,
        body,
        Some(MAX_WAV_BYTES),
        MAX_WAV_BYTES,
    )
    .await
    .map_err(map_wasi_http_error)?;
    if !(200..300).contains(&reply.status) {
        return Err(CallError::Unavailable);
    }
    Ok(reply.bytes)
}

fn map_http_error(error: ErrorCode) -> CallError {
    match error {
        ErrorCode::HttpRequestDenied => CallError::PermissionDenied,
        ErrorCode::ConnectionReadTimeout | ErrorCode::ConnectionWriteTimeout => CallError::Timeout,
        ErrorCode::ConnectionLimitReached => CallError::Busy,
        ErrorCode::HttpResponseBodySize(_) | ErrorCode::HttpRequestBodySize(_) => {
            CallError::LimitExceeded
        }
        _ => CallError::Unavailable,
    }
}

fn map_wasi_http_error(error: wasi_http::Error) -> CallError {
    match error {
        wasi_http::Error::Request => CallError::InvalidArgument,
        wasi_http::Error::Send(error) | wasi_http::Error::Body(error) => map_http_error(error),
        wasi_http::Error::LimitExceeded => CallError::LimitExceeded,
    }
}

trait PcmSink {
    async fn send_frame(&mut self, frame: Vec<f32>) -> Result<(), CallError>;
}

impl PcmSink for mpsc::Sender<Vec<f32>> {
    async fn send_frame(&mut self, frame: Vec<f32>) -> Result<(), CallError> {
        self.send(frame).await.map_err(|_| CallError::Cancelled)
    }
}

impl PcmSink for PlaybackStreamWriter {
    async fn send_frame(&mut self, frame: Vec<f32>) -> Result<(), CallError> {
        if frame.len() != SAMPLES_PER_FRAME || self.write_one(frame).await.is_some() {
            Err(CallError::Cancelled)
        } else {
            Ok(())
        }
    }
}

async fn stream_wav<S: PcmSink>(
    mut body: wasi_http::ResponseBody,
    pan: f64,
    sink: &mut S,
    cancelled: Option<ProducerCancellation>,
) -> Result<(), CallError> {
    let mut decoder = WavStreamDecoder::new(pan);
    loop {
        let next = body.next_chunk().fuse();
        futures::pin_mut!(next);
        let chunk = if let Some(cancelled) = &cancelled {
            let cancelled = cancelled.clone().cancelled().fuse();
            futures::pin_mut!(cancelled);
            futures::select! {
                result = next => result.map_err(map_wasi_http_error)?,
                _ = cancelled => return Err(CallError::Cancelled),
            }
        } else {
            next.await.map_err(map_wasi_http_error)?
        };
        let Some(chunk) = chunk else { break };
        decoder.push(&chunk)?;
        while let Some(frame) = decoder.next_frame()? {
            sink.send_frame(frame).await?;
        }
    }
    while let Some(frame) = decoder.next_frame()? {
        sink.send_frame(frame).await?;
    }
    if let Some(frame) = decoder.finish()? {
        sink.send_frame(frame).await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum WavState {
    Header,
    ChunkHeader,
    Format { size: usize, padded: bool },
    Skip { remaining: usize, padded: bool },
    Data { remaining: usize, padded: bool },
    Padding,
    Done,
}

struct WavStreamDecoder {
    buffer: Vec<u8>,
    buffer_cursor: usize,
    received: usize,
    consumed: usize,
    riff_end: Option<usize>,
    state: WavState,
    format_seen: bool,
    data_seen: bool,
    data_size: usize,
    frame: Vec<f32>,
    pan: (f64, f64),
}

impl WavStreamDecoder {
    fn new(pan: f64) -> Self {
        let pan = pan.clamp(-1.0, 1.0);
        Self {
            buffer: Vec::new(),
            buffer_cursor: 0,
            received: 0,
            consumed: 0,
            riff_end: None,
            state: WavState::Header,
            format_seen: false,
            data_seen: false,
            data_size: 0,
            frame: Vec::with_capacity(SAMPLES_PER_FRAME),
            pan: ((1.0 - pan).clamp(0.0, 1.0), (1.0 + pan).clamp(0.0, 1.0)),
        }
    }

    fn after_chunk(&mut self, padded: bool) {
        self.state = if padded {
            WavState::Padding
        } else {
            WavState::ChunkHeader
        };
    }

    fn push(&mut self, bytes: &[u8]) -> Result<(), CallError> {
        self.received = self
            .received
            .checked_add(bytes.len())
            .filter(|size| *size <= MAX_WAV_BYTES)
            .ok_or(CallError::LimitExceeded)?;
        if self.riff_end.is_some_and(|end| self.received > end) {
            return Err(CallError::InvalidResult);
        }
        if self.buffer_cursor > 0 {
            self.buffer.drain(..self.buffer_cursor);
            self.buffer_cursor = 0;
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    fn next_frame(&mut self) -> Result<Option<Vec<f32>>, CallError> {
        let mut cursor = self.buffer_cursor;
        let frame = loop {
            let available = self.buffer.len() - cursor;
            match self.state {
                WavState::Header => {
                    if available < 12 {
                        break None;
                    }
                    if &self.buffer[cursor..cursor + 4] != b"RIFF"
                        || &self.buffer[cursor + 8..cursor + 12] != b"WAVE"
                    {
                        return Err(CallError::InvalidResult);
                    }
                    let end = read_u32(&self.buffer, cursor + 4)
                        .and_then(|size| (size as usize).checked_add(8))
                        .filter(|end| (12..=MAX_WAV_BYTES).contains(end))
                        .ok_or(CallError::InvalidResult)?;
                    if self.received > end {
                        return Err(CallError::InvalidResult);
                    }
                    self.riff_end = Some(end);
                    self.consumed += 12;
                    cursor += 12;
                    self.state = WavState::ChunkHeader;
                }
                WavState::ChunkHeader => {
                    let end = self.riff_end.ok_or(CallError::InvalidResult)?;
                    if self.consumed == end {
                        self.state = WavState::Done;
                        continue;
                    }
                    if self
                        .consumed
                        .checked_add(8)
                        .is_none_or(|header_end| header_end > end)
                    {
                        return Err(CallError::InvalidResult);
                    }
                    if available < 8 {
                        break None;
                    }
                    let size = read_u32(&self.buffer, cursor + 4).ok_or(CallError::InvalidResult)?
                        as usize;
                    let padded = size % 2 != 0;
                    self.consumed
                        .checked_add(8)
                        .and_then(|offset| offset.checked_add(size))
                        .and_then(|offset| offset.checked_add(usize::from(padded)))
                        .filter(|offset| *offset <= end)
                        .ok_or(CallError::InvalidResult)?;
                    let id = &self.buffer[cursor..cursor + 4];
                    self.consumed += 8;
                    cursor += 8;
                    self.state = match id {
                        b"fmt " if !self.format_seen && size >= 16 => {
                            WavState::Format { size, padded }
                        }
                        b"fmt " => return Err(CallError::InvalidResult),
                        b"data" if !self.data_seen && self.format_seen => {
                            if size == 0 || size > MAX_PCM_BYTES || size % 4 != 0 {
                                return Err(if size > MAX_PCM_BYTES {
                                    CallError::LimitExceeded
                                } else {
                                    CallError::InvalidResult
                                });
                            }
                            let frames = size.div_ceil(BYTES_PER_FRAME);
                            if frames * BYTES_PER_FRAME > MAX_PCM_BYTES {
                                return Err(CallError::LimitExceeded);
                            }
                            self.data_seen = true;
                            self.data_size = size;
                            WavState::Data {
                                remaining: size,
                                padded,
                            }
                        }
                        b"data" => return Err(CallError::InvalidResult),
                        _ => WavState::Skip {
                            remaining: size,
                            padded,
                        },
                    };
                    if size == 0
                        && !matches!(self.state, WavState::Format { .. } | WavState::Data { .. })
                    {
                        self.after_chunk(padded);
                    }
                }
                WavState::Format { size, padded } => {
                    if available < 16 {
                        break None;
                    }
                    let bytes = &self.buffer[cursor..cursor + 16];
                    if read_u16(bytes, 0) != Some(1)
                        || read_u16(bytes, 2) != Some(2)
                        || read_u32(bytes, 4) != Some(SAMPLE_RATE)
                        || read_u32(bytes, 8) != Some(SAMPLE_RATE * 4)
                        || read_u16(bytes, 12) != Some(4)
                        || read_u16(bytes, 14) != Some(16)
                    {
                        return Err(CallError::InvalidResult);
                    }
                    self.format_seen = true;
                    self.consumed += 16;
                    cursor += 16;
                    let remaining = size - 16;
                    if remaining == 0 {
                        self.after_chunk(padded);
                    } else {
                        self.state = WavState::Skip { remaining, padded };
                    }
                }
                WavState::Skip { remaining, padded } => {
                    let skipped = available.min(remaining);
                    if skipped == 0 && remaining > 0 {
                        break None;
                    }
                    self.consumed += skipped;
                    cursor += skipped;
                    if skipped == remaining {
                        self.after_chunk(padded);
                    } else {
                        self.state = WavState::Skip {
                            remaining: remaining - skipped,
                            padded,
                        };
                    }
                }
                WavState::Data { remaining, padded } => {
                    let pairs = available.min(remaining) / 4;
                    let pairs_needed = (SAMPLES_PER_FRAME - self.frame.len()) / 2;
                    let pair_count = pairs.min(pairs_needed);
                    if pair_count == 0 {
                        break None;
                    }
                    let aligned = pair_count * 4;
                    let pcm = &self.buffer[cursor..cursor + aligned];
                    for pair in pcm.chunks_exact(4) {
                        self.frame.push(scale_pcm16_f32(
                            i16::from_le_bytes([pair[0], pair[1]]),
                            self.pan.0,
                        ));
                        self.frame.push(scale_pcm16_f32(
                            i16::from_le_bytes([pair[2], pair[3]]),
                            self.pan.1,
                        ));
                    }
                    self.consumed += aligned;
                    cursor += aligned;
                    let remaining = remaining - aligned;
                    if remaining == 0 {
                        self.after_chunk(padded);
                    } else {
                        self.state = WavState::Data { remaining, padded };
                    }
                    if self.frame.len() == SAMPLES_PER_FRAME {
                        break Some(std::mem::replace(
                            &mut self.frame,
                            Vec::with_capacity(SAMPLES_PER_FRAME),
                        ));
                    }
                    if remaining == 0 && !self.frame.is_empty() {
                        self.frame.resize(SAMPLES_PER_FRAME, 0.0);
                        break Some(std::mem::replace(
                            &mut self.frame,
                            Vec::with_capacity(SAMPLES_PER_FRAME),
                        ));
                    }
                }
                WavState::Padding => {
                    if available == 0 {
                        break None;
                    }
                    self.consumed += 1;
                    cursor += 1;
                    self.state = WavState::ChunkHeader;
                }
                WavState::Done => {
                    if available > 0 {
                        return Err(CallError::InvalidResult);
                    }
                    break None;
                }
            }
        };
        self.buffer_cursor = cursor;
        Ok(frame)
    }

    fn finish(&mut self) -> Result<Option<Vec<f32>>, CallError> {
        if self.buffer_cursor != self.buffer.len()
            || self.riff_end != Some(self.received)
            || !matches!(self.state, WavState::Done)
            || !self.format_seen
            || !self.data_seen
            || self.data_size == 0
        {
            return Err(CallError::InvalidResult);
        }
        if !self.frame.is_empty() {
            self.frame.resize(SAMPLES_PER_FRAME, 0.0);
            return Ok(Some(std::mem::replace(
                &mut self.frame,
                Vec::with_capacity(SAMPLES_PER_FRAME),
            )));
        }
        Ok(None)
    }
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn decode_wav(mut bytes: Vec<u8>, pan: f64) -> Result<Vec<u8>, CallError> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(CallError::InvalidResult);
    }
    let riff_end = read_u32(&bytes, 4)
        .and_then(|size| (size as usize).checked_add(8))
        .filter(|end| *end == bytes.len())
        .ok_or(CallError::InvalidResult)?;
    let mut cursor = 12usize;
    let mut format = None;
    let mut data = None;
    while cursor < riff_end {
        let header_end = cursor.checked_add(8).ok_or(CallError::InvalidResult)?;
        if header_end > riff_end {
            return Err(CallError::InvalidResult);
        }
        let size = read_u32(&bytes, cursor + 4).ok_or(CallError::InvalidResult)? as usize;
        let chunk_end = header_end
            .checked_add(size)
            .filter(|end| *end <= riff_end)
            .ok_or(CallError::InvalidResult)?;
        match &bytes[cursor..cursor + 4] {
            b"fmt " if format.is_none() && size >= 16 => {
                format = Some((
                    read_u16(&bytes, header_end).ok_or(CallError::InvalidResult)?,
                    read_u16(&bytes, header_end + 2).ok_or(CallError::InvalidResult)?,
                    read_u32(&bytes, header_end + 4).ok_or(CallError::InvalidResult)?,
                    read_u32(&bytes, header_end + 8).ok_or(CallError::InvalidResult)?,
                    read_u16(&bytes, header_end + 12).ok_or(CallError::InvalidResult)?,
                    read_u16(&bytes, header_end + 14).ok_or(CallError::InvalidResult)?,
                ));
            }
            b"data" if data.is_none() => data = Some((header_end, chunk_end)),
            b"fmt " | b"data" => return Err(CallError::InvalidResult),
            _ => {}
        }
        cursor = chunk_end
            .checked_add(size % 2)
            .filter(|end| *end <= riff_end)
            .ok_or(CallError::InvalidResult)?;
    }

    let (encoding, channels, rate, byte_rate, block_align, bits_per_sample) =
        format.ok_or(CallError::InvalidResult)?;
    if encoding != 1
        || channels != 2
        || rate != SAMPLE_RATE
        || byte_rate != SAMPLE_RATE * 4
        || block_align != 4
        || bits_per_sample != 16
    {
        return Err(CallError::InvalidResult);
    }
    let (data_start, data_end) = data.ok_or(CallError::InvalidResult)?;
    let pcm = &bytes[data_start..data_end];
    if pcm.is_empty() || pcm.len() > MAX_PCM_BYTES || pcm.len() % 4 != 0 {
        return Err(if pcm.len() > MAX_PCM_BYTES {
            CallError::LimitExceeded
        } else {
            CallError::InvalidResult
        });
    }
    let frame_count = pcm.len().div_ceil(BYTES_PER_FRAME);
    if frame_count * BYTES_PER_FRAME > MAX_PCM_BYTES {
        return Err(CallError::LimitExceeded);
    }
    apply_pan(&mut bytes[data_start..data_end], pan);
    Ok(bytes)
}

fn apply_pan(pcm: &mut [u8], pan: f64) {
    let pan = pan.clamp(-1.0, 1.0);
    if pan.abs() < 0.0001 {
        return;
    }
    let left_gain = (1.0 - pan).clamp(0.0, 1.0);
    let right_gain = (1.0 + pan).clamp(0.0, 1.0);
    for pair in pcm.chunks_exact_mut(4) {
        let left = i16::from_le_bytes([pair[0], pair[1]]);
        let right = i16::from_le_bytes([pair[2], pair[3]]);
        pair[..2].copy_from_slice(&scale_pcm16(left, left_gain).to_le_bytes());
        pair[2..].copy_from_slice(&scale_pcm16(right, right_gain).to_le_bytes());
    }
}

fn scale_pcm16(sample: i16, gain: f64) -> i16 {
    (f64::from(sample) * gain)
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX))
        .round() as i16
}

fn scale_pcm16_f32(sample: i16, gain: f64) -> f32 {
    (f64::from(sample) / 32_768.0 * gain).clamp(-1.0, 1.0) as f32
}

fn map_discord_error(error: DiscordError) -> CallError {
    match error {
        DiscordError::Call(error) => error,
        DiscordError::ContentUnavailable | DiscordError::Upstream(_) => CallError::Unavailable,
        DiscordError::InteractionExpired | DiscordError::AlreadyResponded => {
            CallError::InvalidResult
        }
    }
}

async fn send_audio_once(
    channel: u64,
    body: wasi_http::ResponseBody,
    pan: f64,
) -> Result<(), CallError> {
    let connection = DiscordVoice::join(channel.into())
        .await
        .map_err(map_discord_error)?;
    let result = async {
        let (mut writer, stream) = wit_stream::new::<Vec<f32>>();
        let completed = connection
            .send_f32(stream)
            .await
            .map_err(map_discord_error)?;
        let streamed = stream_wav(body, pan, &mut writer, None).await;
        drop(writer);
        let sent = completed.await.map_err(map_discord_error);
        streamed?;
        sent
    }
    .await;
    let leave = connection.leave().await.map_err(map_discord_error);
    result?;
    leave
}

async fn speech_input(
    user: u64,
    channel: u64,
    text: &str,
) -> Result<(Config, SpeechParameters, String), CallError> {
    if text.trim().is_empty() || text.chars().count() > MAX_TEXT_CHARS {
        return Err(CallError::InvalidArgument);
    }
    let config = config().await?;
    let user_settings = read_user_settings(user).await?;
    let text = apply_dictionaries(user, channel, text).await?;
    let parameters = speech_parameters(&config, &user_settings);
    Ok((config, parameters, text))
}

async fn synthesize_with_fallback(
    config: &Config,
    parameters: SpeechParameters,
    text: &str,
) -> Result<Synthesized, CallError> {
    match synthesize(&config, parameters, &text).await {
        Err(CallError::Unavailable) if parameters.speaker != config.speaker => {
            synthesize(
                &config,
                SpeechParameters {
                    speaker: config.speaker,
                    ..parameters
                },
                &text,
            )
            .await
        }
        result => result,
    }
}

async fn speech_response_with_fallback(
    config: &Config,
    parameters: SpeechParameters,
    text: &str,
) -> Result<(wasi_http::StreamReply, u32), CallError> {
    match synthesis_response(config, parameters, text).await {
        Err(CallError::Unavailable) if parameters.speaker != config.speaker => Ok((
            synthesis_response(
                config,
                SpeechParameters {
                    speaker: config.speaker,
                    ..parameters
                },
                text,
            )
            .await?,
            config.speaker,
        )),
        Ok(response) => Ok((response, parameters.speaker)),
        Err(error) => Err(error),
    }
}

async fn prepare_speech(user: u64, channel: u64, text: &str) -> Result<Synthesized, CallError> {
    let (config, parameters, text) = speech_input(user, channel, text).await?;
    synthesize_with_fallback(&config, parameters, &text).await
}

async fn queue_speech(user: u64, text_channel: u64, text: &str) -> Result<u32, CallError> {
    let connection = read_connection().await?.ok_or(CallError::NotFound)?;
    let channel_settings = read_channel_settings(text_channel).await?;
    if !(1..=MAX_PARALLEL_COUNT).contains(&channel_settings.parallel_count) {
        return Err(CallError::InvalidArgument);
    }
    let (config, parameters, text) = speech_input(user, text_channel, text).await?;
    let QueuedPcm {
        mut sender,
        cancelled,
    } = enqueue_speech(connection.id, channel_settings.parallel_count)?;
    let (response, speaker) = speech_response_with_fallback(&config, parameters, &text).await?;
    stream_wav(response.body, parameters.pan, &mut sender, Some(cancelled)).await?;
    Ok(speaker)
}

async fn queue_speech_in(
    connection: VoiceConnection,
    channel_settings: ChannelSettings,
    user: u64,
    text_channel: u64,
    text: &str,
) -> Result<u32, CallError> {
    if !(1..=MAX_PARALLEL_COUNT).contains(&channel_settings.parallel_count) {
        return Err(CallError::InvalidArgument);
    }
    let (config, parameters, text) = speech_input(user, text_channel, text).await?;
    let queued = enqueue_speech(connection.id, channel_settings.parallel_count)?;
    let speaker = parameters.speaker;
    spawn_speech_producer(queued, config, parameters, text, true);
    Ok(speaker)
}

async fn maybe_system_speak(user: u64, text_channel: u64, text: &str) {
    let Ok(settings) = read_channel_settings(text_channel).await else {
        return;
    };
    if settings.system_read {
        let Ok(Some(connection)) = read_connection().await else {
            return;
        };
        let Ok((config, parameters, text)) = prepare_system_speech(user, text_channel, text).await
        else {
            return;
        };
        let Ok(QueuedPcm {
            mut sender,
            cancelled,
        }) = enqueue_speech(connection.id, settings.parallel_count)
        else {
            return;
        };
        if let Ok(response) = synthesis_response(&config, parameters, &text).await {
            let _ = stream_wav(response.body, parameters.pan, &mut sender, Some(cancelled)).await;
        }
    }
}

async fn prepare_system_speech(
    user: u64,
    text_channel: u64,
    text: &str,
) -> Result<(Config, SpeechParameters, String), CallError> {
    let config = config().await?;
    let text = apply_dictionaries(user, text_channel, text).await?;
    let parameters = speech_parameters(&config, &VoiceSettings::default());
    Ok((config, parameters, text))
}

async fn queue_system_speech_in(
    connection: VoiceConnection,
    channel_settings: ChannelSettings,
    user: u64,
    text_channel: u64,
    text: &str,
) -> Result<(), CallError> {
    let (config, parameters, text) = prepare_system_speech(user, text_channel, text).await?;
    let queued = enqueue_speech(connection.id, channel_settings.parallel_count)?;
    spawn_speech_producer(queued, config, parameters, text, false);
    Ok(())
}

fn spawn_speech_producer(
    QueuedPcm {
        mut sender,
        cancelled,
    }: QueuedPcm,
    config: Config,
    parameters: SpeechParameters,
    text: String,
    fallback: bool,
) {
    wit_bindgen::spawn_local(async move {
        let synthesis = async {
            if fallback {
                speech_response_with_fallback(&config, parameters, &text).await
            } else {
                synthesis_response(&config, parameters, &text)
                    .await
                    .map(|response| (response, parameters.speaker))
            }
        }
        .fuse();
        let cancellation = cancelled.clone().cancelled().fuse();
        futures::pin_mut!(synthesis, cancellation);
        let (response, _) = futures::select! {
            result = synthesis => match result {
                Ok(response) => response,
                Err(_) => return,
            },
            _ = cancellation => return,
        };
        let _ = stream_wav(response.body, parameters.pan, &mut sender, Some(cancelled)).await;
    });
}

async fn cleanup_connection() -> Result<(), CallError> {
    if let Some(connection) = read_connection().await? {
        let stop_result = disconnect_playback().await;
        let leave_result = release_connection(connection.id).await;
        stop_result.and(leave_result)
    } else {
        Ok(())
    }
}

async fn release_connection(id: String) -> Result<(), CallError> {
    match DiscordVoice::leave_id(id).await {
        Ok(()) | Err(DiscordError::Call(CallError::NotFound)) => {}
        Err(error) => return Err(map_discord_error(error)),
    }
    Storage::delete(CONNECTION_KEY).await.map(|_| ())
}

async fn join_voice(
    user: u64,
    text_channel: u64,
    auto_read: bool,
) -> Result<VoiceConnection, JoinError> {
    let user_state = match DiscordVoice::state(user.into()).await {
        Ok(state) => state,
        Err(DiscordError::Call(CallError::NotFound)) => {
            return Err(JoinError::VoiceStateUnavailable);
        }
        Err(error) => return Err(JoinError::Call(map_discord_error(error))),
    };
    let channel = user_state.channel.ok_or(JoinError::VoiceStateUnavailable)?;
    let bot = BotIdentity::get()
        .await
        .map_err(map_discord_error)
        .map_err(JoinError::Call)?;

    if let Some(existing) = read_connection().await? {
        let bot_state = DiscordVoice::state(bot.into()).await;
        if bot_state.is_ok_and(|state| state.channel == Some(existing.channel))
            && existing.channel == channel
        {
            let connection = VoiceConnection {
                text_channel,
                ..existing
            };
            write_connection(&connection).await?;
            update_json::<ChannelSettings, _>(channel_key(text_channel), |settings| {
                settings.auto_read = auto_read;
                Ok(())
            })
            .await?;
            return Ok(connection);
        }
        cleanup_connection().await?;
    }

    let connection = DiscordVoice::join(channel.into())
        .await
        .map_err(map_discord_error)
        .map_err(JoinError::Call)?;
    let id = connection.id().to_owned();
    if let Err(error) = connect_playback(id.clone()).await {
        let _ = DiscordVoice::leave_id(id).await;
        return Err(error.into());
    }
    let stored = VoiceConnection {
        id,
        channel,
        text_channel,
    };
    if let Err(error) = write_connection(&stored).await {
        let _ = disconnect_playback().await;
        let _ = DiscordVoice::leave_id(stored.id.clone()).await;
        return Err(error.into());
    }
    if let Err(error) = update_json::<ChannelSettings, _>(channel_key(text_channel), |settings| {
        settings.auto_read = auto_read;
        Ok(())
    })
    .await
    {
        let _ = cleanup_connection().await;
        return Err(error.into());
    }
    Ok(stored)
}

async fn leave_voice(text_channel: u64) -> Result<(), CallError> {
    update_json::<ChannelSettings, _>(channel_key(text_channel), |settings| {
        settings.auto_read = false;
        Ok(())
    })
    .await?;
    cleanup_connection().await
}

async fn voice_channel_has_other_users(channel: u64, bot_user: u64) -> Result<bool, CallError> {
    DiscordVoice::states(channel.into())
        .await
        .map(|states| states.into_iter().any(|state| state.user != bot_user))
        .map_err(map_discord_error)
}

async fn auto_leave_if_empty(connection: VoiceConnection, bot_user: u64) {
    wasip3::clocks::monotonic_clock::wait_for(1_000_000_000).await;
    if !read_connection()
        .await
        .is_ok_and(|current| current.is_some_and(|current| current.id == connection.id))
        || voice_channel_has_other_users(connection.channel, bot_user)
            .await
            .unwrap_or(true)
    {
        return;
    }

    wasip3::clocks::monotonic_clock::wait_for(1_000_000_000).await;
    if !read_connection()
        .await
        .is_ok_and(|current| current.is_some_and(|current| current.id == connection.id))
        || voice_channel_has_other_users(connection.channel, bot_user)
            .await
            .unwrap_or(true)
    {
        return;
    }

    let _ = disconnect_playback().await;
    if release_connection(connection.id).await.is_err() {
        return;
    }
    let _ = update_json::<ChannelSettings, _>(channel_key(connection.text_channel), |settings| {
        settings.auto_read = false;
        Ok(())
    })
    .await;
    let _ = DiscordMessages::new(connection.text_channel.into())
        .send_draft(response(
            "ボイスチャンネルに誰もいなくなったため、自動でVCから切断しました。",
            Vec::new(),
            Vec::new(),
        ))
        .await;
}

fn schedule_auto_leave_check(connection: VoiceConnection, bot_user: u64) {
    let tasks = AUTO_LEAVE_TASKS.get_or_init(|| Mutex::new(HashSet::new()));
    let Ok(mut tasks) = tasks.lock() else {
        return;
    };
    if !tasks.insert(connection.id.clone()) {
        return;
    }
    drop(tasks);
    wit_bindgen::spawn_local(async move {
        auto_leave_if_empty(connection.clone(), bot_user).await;
        if let Some(tasks) = AUTO_LEAVE_TASKS.get()
            && let Ok(mut tasks) = tasks.lock()
        {
            tasks.remove(&connection.id);
        }
    });
}

fn start_auto_leave_monitor(bot_user: u64) {
    wit_bindgen::spawn_local(async move {
        loop {
            wasip3::clocks::monotonic_clock::wait_for(15_000_000_000).await;
            if let Ok(Some(connection)) = read_connection().await
                && voice_channel_has_other_users(connection.channel, bot_user)
                    .await
                    .is_ok_and(|has_others| !has_others)
            {
                schedule_auto_leave_check(connection, bot_user);
            }
        }
    });
}

async fn set_channel_settings(
    channel: u64,
    system_read: Option<bool>,
    auto_read: Option<bool>,
    parallel_count: Option<i64>,
) -> Result<ChannelSettings, CallError> {
    if parallel_count.is_some_and(|count| !(1..=i64::from(MAX_PARALLEL_COUNT)).contains(&count)) {
        return Err(CallError::InvalidArgument);
    }
    update_json::<ChannelSettings, _>(channel_key(channel), |settings| {
        if let Some(system_read) = system_read {
            settings.system_read = system_read;
        }
        if let Some(auto_read) = auto_read {
            settings.auto_read = auto_read;
        }
        if let Some(parallel_count) = parallel_count {
            settings.parallel_count = parallel_count as u8;
        }
        Ok(())
    })
    .await
}

async fn update_voice_settings(
    user: u64,
    speaker: Option<u32>,
    speed: Option<f64>,
    pitch: Option<f64>,
    pan: Option<f64>,
) -> Result<VoiceSettings, CallError> {
    if speed.is_some_and(|value| !value.is_finite() || !(0.5..=2.0).contains(&value))
        || pitch.is_some_and(|value| !value.is_finite() || !(-1.0..=1.0).contains(&value))
        || pan.is_some_and(|value| !value.is_finite() || !(-1.0..=1.0).contains(&value))
    {
        return Err(CallError::InvalidArgument);
    }
    update_json::<VoiceSettings, _>(user_key(user), |settings| {
        if let Some(speaker) = speaker {
            settings.speaker = Some(speaker);
        }
        if let Some(speed) = speed {
            settings.speed = Some(speed);
        }
        if let Some(pitch) = pitch {
            settings.pitch = Some(pitch);
        }
        if let Some(pan) = pan {
            settings.pan = Some(pan);
        }
        Ok(())
    })
    .await
}

fn strip_voice_markup(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut previous_space = true;
    for token in input.split_whitespace() {
        if token.starts_with("http://") || token.starts_with("https://") {
            continue;
        }
        let token = token
            .replace("```", " ")
            .replace('`', " ")
            .replace("**", "")
            .replace("__", "")
            .replace("||", "")
            .replace('*', "")
            .replace('_', "");
        let mut chars = token.chars().peekable();
        while let Some(character) = chars.next() {
            if character == '<' {
                let mut candidate = String::new();
                let mut is_discord_tag = false;
                while let Some(next) = chars.peek().copied() {
                    candidate.push(next);
                    chars.next();
                    if next == '>' {
                        is_discord_tag = candidate.starts_with('@')
                            || candidate.starts_with('#')
                            || candidate.starts_with("t:")
                            || candidate.starts_with("a:");
                        break;
                    }
                }
                if !is_discord_tag {
                    output.push('<');
                    output.push_str(&candidate);
                    previous_space = candidate.ends_with('>');
                } else {
                    previous_space = true;
                }
                continue;
            }
            if character == '[' || character == ']' || character == '(' || character == ')' {
                continue;
            }
            if character.is_whitespace() {
                if !previous_space {
                    output.push(' ');
                }
                previous_space = true;
            } else {
                output.push(character);
                previous_space = false;
            }
        }
        if !previous_space {
            output.push(' ');
            previous_space = true;
        }
    }
    output.trim().to_owned()
}

async fn process_message(bot_user: u64, reference: MessageRef) -> Result<(), CallError> {
    let channel = reference.channel;
    let Some(connection) = read_connection().await? else {
        return Ok(());
    };
    let settings = read_channel_settings(channel).await?;
    if connection.text_channel != channel || !settings.auto_read {
        return Ok(());
    }
    let message = discord_message::get(reference)
        .await
        .map_err(map_discord_error)?;
    if message.author.bot || message.author.id == bot_user {
        return Ok(());
    }
    let Some(body) = message.body else {
        return Ok(());
    };
    let text = strip_voice_markup(&body.text);
    if text.is_empty() {
        return Ok(());
    }
    queue_speech_in(connection, settings, message.author.id, channel, &text)
        .await
        .map(|_| ())
}

fn dictionary_key(kind: &str, user: u64, channel: u64) -> String {
    if kind == "c" {
        channel_dictionary_key(channel)
    } else {
        user_dictionary_key(user)
    }
}

fn dictionary_text(entries: &[DictionaryEntry], owner: u64, kind: &str, page: usize) -> String {
    let page_count = entries.len().max(1).div_ceil(DICTIONARY_PAGE_SIZE);
    let start = page * DICTIONARY_PAGE_SIZE;
    let mut lines = vec![format!(
        "{}読み辞書 — {}/{} ページ（{}件）",
        if kind == "c" { "Channel" } else { "User" },
        page + 1,
        page_count,
        entries.len()
    )];
    for entry in entries.iter().skip(start).take(DICTIONARY_PAGE_SIZE) {
        let source = entry.source.replace('@', "@\u{200b}").replace('\n', " ");
        let target = entry.target.replace('@', "@\u{200b}").replace('\n', " ");
        lines.push(format!("• {source} → {target}"));
    }
    if entries.is_empty() {
        lines.push("登録されていません。".to_owned());
    }
    let _ = owner;
    lines.join("\n")
}

fn dictionary_buttons(kind: &str, owner: u64, page: usize, count: usize) -> Vec<Vec<Button>> {
    let page_count = count.max(1).div_ceil(DICTIONARY_PAGE_SIZE);
    if page_count <= 1 {
        return Vec::new();
    }
    let make = |label: &str, target_page: usize, disabled: bool| Button {
        label: label.to_owned(),
        target: ButtonTarget::CustomId(format!("voice-dict:{kind}:{owner}:{target_page}")),
        disabled,
    };
    vec![vec![
        make("◀ 前へ", page.saturating_sub(1), page == 0),
        make(
            "次へ ▶",
            (page + 1).min(page_count - 1),
            page + 1 >= page_count,
        ),
    ]]
}

fn response(text: impl Into<String>, buttons: Vec<Vec<Button>>, attachments: Vec<File>) -> Draft {
    MessageDraft::new(text)
        .attachments(attachments)
        .buttons(buttons)
        .build()
}

fn binary(mime: &str, bytes: Vec<u8>) -> Binary {
    let length = bytes.len() as u64;
    let (mut writer, stream) = wit_stream::new::<u8>();
    let (completion, done) = wit_future::new(|| Err(CallError::Cancelled));
    wit_bindgen::spawn_local(async move {
        let result = if writer.write_all(bytes).await.is_empty() {
            Ok(())
        } else {
            Err(CallError::Cancelled)
        };
        drop(writer);
        let _ = completion.write(result).await;
    });
    Binary {
        mime: mime.to_owned(),
        length: Some(length),
        bytes: stream,
        done,
    }
}

async fn dispatch_command(event: &Invocation) -> Result<Draft, CallError> {
    if event.root != "voice-channel" {
        return Err(CallError::InvalidArgument);
    }
    match event.path.as_slice() {
        [path] if path == "join" => {
            check_arguments(event, &["auto_read"])?;
            let auto_read = bool_argument(event, "auto_read")?.unwrap_or(true);
            let connection = match join_voice(event.user, event.channel, auto_read).await {
                Ok(connection) => connection,
                Err(JoinError::VoiceStateUnavailable) => {
                    return Ok(response(
                        "あなたのVoice Channel状態をBotから確認できません。Botに`ADMINISTRATOR`がない場合、Voice ChannelでBot RoleとPlugin専用Roleの両方に`VIEW_CHANNEL`を許可し、Channel権限の上書きも確認してください。Bot管理者かつGuild Administratorは`/plugin settings voice-channel`からPlugin専用Role権限を設定できます。権限を変更した後、VCを一度退出して再参加してから再実行してください。",
                        Vec::new(),
                        Vec::new(),
                    ));
                }
                Err(JoinError::Call(CallError::NotFound)) => {
                    return Ok(response(
                        "参加先のVoice ChannelをこのGuild内で確認できません。VCとコマンドが同じGuildか確認してください。Botに`ADMINISTRATOR`がない場合は、BotとPlugin RoleにChannelの閲覧・接続権限が必要です。Plugin Role権限はBot管理者かつGuild Administratorが`/plugin settings voice-channel`で設定できます。",
                        Vec::new(),
                        Vec::new(),
                    ));
                }
                Err(JoinError::Call(error)) => return Err(error),
            };
            maybe_system_speak(
                event.user,
                event.channel,
                if auto_read {
                    "ボイスチャンネルに接続しました。自動読み上げは有効です。"
                } else {
                    "ボイスチャンネルに接続しました。自動読み上げは無効です。"
                },
            )
            .await;
            Ok(response(
                format!(
                    "VC <#{}> に接続しました。自動読上げ: {auto_read}",
                    connection.channel
                ),
                Vec::new(),
                Vec::new(),
            ))
        }
        [path] if path == "leave" => {
            check_arguments(event, &[])?;
            maybe_system_speak(
                event.user,
                event.channel,
                "ボイスチャンネルから切断します。",
            )
            .await;
            leave_voice(event.channel).await?;
            Ok(response("VCから切断しました。", Vec::new(), Vec::new()))
        }
        [path] if path == "say" => {
            check_arguments(event, &["text"])?;
            let text = required_text_argument(event, "text")?;
            let speaker = queue_speech(event.user, event.channel, text).await?;
            Ok(response(
                format!("読み上げQueueへ追加しました（話者Style {speaker}）。"),
                Vec::new(),
                Vec::new(),
            ))
        }
        [path] if path == "download" => {
            check_arguments(event, &["text"])?;
            let text = required_text_argument(event, "text")?;
            let speech = prepare_speech(event.user, event.channel, text).await?;
            let speaker = speech.speaker;
            Ok(response(
                format!("現在の話者設定でWAVを生成しました（Style {speaker}）。"),
                Vec::new(),
                vec![File {
                    name: "nelfie_tts.wav".to_owned(),
                    data: binary("audio/wav", speech.wav),
                }],
            ))
        }
        [path] if path == "config" => {
            check_arguments(event, &["system_read", "auto_read", "parallel_count"])?;
            let settings = set_channel_settings(
                event.channel,
                bool_argument(event, "system_read")?,
                bool_argument(event, "auto_read")?,
                integer_argument(event, "parallel_count")?,
            )
            .await?;
            if settings.system_read {
                let changed = event.arguments.iter().any(|argument| {
                    argument.name == "system_read"
                        || argument.name == "auto_read"
                        || argument.name == "parallel_count"
                });
                maybe_system_speak(
                    event.user,
                    event.channel,
                    if changed {
                        "VC関連設定を更新しました。"
                    } else {
                        "現在のVC設定です。"
                    },
                )
                .await;
            }
            Ok(response(
                format!(
                    "このChannelの設定: system_read={}、auto_read={}、parallel_count={}",
                    settings.system_read, settings.auto_read, settings.parallel_count
                ),
                Vec::new(),
                Vec::new(),
            ))
        }
        [path] if path == "autoread" => {
            check_arguments(event, &["enabled"])?;
            let enabled = bool_argument(event, "enabled")?.ok_or(CallError::InvalidArgument)?;
            let settings = set_channel_settings(event.channel, None, Some(enabled), None).await?;
            maybe_system_speak(
                event.user,
                event.channel,
                if enabled {
                    "このチャンネルの自動読み上げを有効にしました。"
                } else {
                    "このチャンネルの自動読み上げを無効にしました。"
                },
            )
            .await;
            Ok(response(
                format!(
                    "このChannelの自動読上げを{}にしました。",
                    settings.auto_read
                ),
                Vec::new(),
                Vec::new(),
            ))
        }
        [path] if path == "dict" || path == "dict-user" => {
            check_arguments(event, &["source", "target"])?;
            let source = required_text_argument(event, "source")?;
            let target = required_text_argument(event, "target")?;
            validate_dictionary_entry(source, target)?;
            let kind = if path == "dict" { "c" } else { "u" };
            change_dictionary(
                dictionary_key(kind, event.user, event.channel),
                source,
                Some(target),
            )
            .await?;
            Ok(response("読み辞書へ登録しました。", Vec::new(), Vec::new()))
        }
        [path] if path == "dict-list" || path == "dict-user-list" => {
            check_arguments(event, &[])?;
            let kind = if path == "dict-list" { "c" } else { "u" };
            let mut entries =
                read_dictionary(dictionary_key(kind, event.user, event.channel)).await?;
            entries.sort_by(|left, right| left.source.cmp(&right.source));
            Ok(response(
                dictionary_text(&entries, event.user, kind, 0),
                dictionary_buttons(kind, event.user, 0, entries.len()),
                Vec::new(),
            ))
        }
        [path] if path == "dict-delete" || path == "dict-user-delete" => {
            check_arguments(event, &["source"])?;
            let source = required_text_argument(event, "source")?;
            if source.trim().is_empty() || source.chars().count() > 128 {
                return Err(CallError::InvalidArgument);
            }
            let kind = if path == "dict-delete" { "c" } else { "u" };
            let removed = change_dictionary(
                dictionary_key(kind, event.user, event.channel),
                source,
                None,
            )
            .await?;
            Ok(response(
                if removed {
                    "読み辞書から削除しました."
                } else {
                    "登録されていません。"
                },
                Vec::new(),
                Vec::new(),
            ))
        }
        [path] if path == "styles" => {
            check_arguments(event, &[])?;
            let speakers = list_speakers(&config().await?).await?;
            let mut output =
                "利用可能なVOICEVOX話者・Style（speaker名とStyle IDを指定できます）:\n".to_owned();
            for speaker in speakers {
                let styles = speaker
                    .styles
                    .into_iter()
                    .map(|style| format!("{} (Style {})", style.name, style.id))
                    .collect::<Vec<_>>()
                    .join("、");
                let line = format!("{}: {}\n", speaker.name, styles);
                if output.chars().count() + line.chars().count() > 1_850 {
                    output.push_str("候補が多いため一部を省略しました。`/voice-channel speaker`の候補から選択してください。\n");
                    break;
                }
                output.push_str(&line);
            }
            Ok(response(output, Vec::new(), Vec::new()))
        }
        [path] if path == "speaker" => {
            check_arguments(event, &["speaker", "style", "speed", "pitch", "pan"])?;
            let config = config().await?;
            let speaker = required_text_argument(event, "speaker")?;
            let style = required_text_argument(event, "style")?;
            let style_id = match find_style_id(&config, speaker, style).await {
                Ok(id) => id,
                Err(CallError::NotFound) => {
                    return Ok(response(
                        "VOICEVOX話者またはStyleが見つかりません。`/voice-channel styles`で候補を確認してください。",
                        Vec::new(),
                        Vec::new(),
                    ));
                }
                Err(error) => return Err(error),
            };
            let speed = number_argument(event, "speed")?;
            let pitch = number_argument(event, "pitch")?;
            let pan = number_argument(event, "pan")?;
            let settings =
                update_voice_settings(event.user, Some(style_id), speed, pitch, pan).await?;
            Ok(response(
                format!(
                    "話者を{} / {}（Style {style_id}）に設定しました。speed={} pitch={} pan={}",
                    speaker.trim(),
                    style.trim(),
                    settings.speed.unwrap_or(1.0),
                    settings.pitch.unwrap_or(0.0),
                    settings.pan.unwrap_or(0.0)
                ),
                Vec::new(),
                Vec::new(),
            ))
        }
        [path] if path == "status" => {
            check_arguments(event, &[])?;
            let connection = read_connection().await?;
            let channel = read_channel_settings(event.channel).await?;
            let speaker =
                speech_parameters(&config().await?, &read_user_settings(event.user).await?);
            Ok(response(
                format!(
                    "VC: {}\nauto_read: {}\nsystem_read: {}\nparallel_count: {}\nStyle: {}\nspeed: {:.2} pitch: {:.2} pan: {:.2}",
                    connection
                        .map(|value| format!("<#{}>", value.channel))
                        .unwrap_or_else(|| "未接続".to_owned()),
                    channel.auto_read,
                    channel.system_read,
                    channel.parallel_count,
                    speaker.speaker,
                    speaker.speed,
                    speaker.pitch,
                    speaker.pan
                ),
                Vec::new(),
                Vec::new(),
            ))
        }
        _ => Err(CallError::InvalidArgument),
    }
}

fn validate_dictionary_entry(source: &str, target: &str) -> Result<(), CallError> {
    if source.trim().is_empty()
        || target.trim().is_empty()
        || source.chars().count() > 128
        || target.chars().count() > 128
    {
        return Err(CallError::InvalidArgument);
    }
    Ok(())
}

fn argument_value<'a>(event: &'a Invocation, name: &str) -> Option<&'a ArgumentValue> {
    event
        .arguments
        .iter()
        .find(|argument| argument.name == name)
        .map(|argument| &argument.value)
}

fn check_arguments(event: &Invocation, allowed: &[&str]) -> Result<(), CallError> {
    for (index, argument) in event.arguments.iter().enumerate() {
        if !allowed.contains(&argument.name.as_str())
            || event.arguments[..index]
                .iter()
                .any(|previous| previous.name == argument.name)
        {
            return Err(CallError::InvalidArgument);
        }
    }
    Ok(())
}

fn required_text_argument<'a>(event: &'a Invocation, name: &str) -> Result<&'a str, CallError> {
    match argument_value(event, name) {
        Some(ArgumentValue::Text(value)) if !value.trim().is_empty() => Ok(value),
        _ => Err(CallError::InvalidArgument),
    }
}

fn bool_argument(event: &Invocation, name: &str) -> Result<Option<bool>, CallError> {
    match argument_value(event, name) {
        Some(ArgumentValue::Boolean(value)) => Ok(Some(*value)),
        None => Ok(None),
        _ => Err(CallError::InvalidArgument),
    }
}

fn integer_argument(event: &Invocation, name: &str) -> Result<Option<i64>, CallError> {
    match argument_value(event, name) {
        Some(ArgumentValue::Integer(value)) => Ok(Some(*value)),
        None => Ok(None),
        _ => Err(CallError::InvalidArgument),
    }
}

fn number_argument(event: &Invocation, name: &str) -> Result<Option<f64>, CallError> {
    match argument_value(event, name) {
        Some(ArgumentValue::Number(value)) => Ok(Some(*value)),
        None => Ok(None),
        _ => Err(CallError::InvalidArgument),
    }
}

async fn process_dictionary_button(event: nelfie::api::discord_types::ComponentInvocation) {
    let parts = event.custom_id.split(':').collect::<Vec<_>>();
    if parts.len() != 4 || parts[0] != "voice-dict" {
        return;
    }
    let kind = parts[1];
    let owner = match parts[2].parse::<u64>() {
        Ok(owner) if owner == event.user => owner,
        _ => return,
    };
    let page = match parts[3].parse::<usize>() {
        Ok(page) => page,
        Err(_) => return,
    };
    if kind != "c" && kind != "u" {
        return;
    }
    let mut entries =
        match read_dictionary(dictionary_key(kind, owner, event.message.channel)).await {
            Ok(entries) => entries,
            Err(_) => return,
        };
    entries.sort_by(|left, right| left.source.cmp(&right.source));
    let page_count = entries.len().max(1).div_ceil(DICTIONARY_PAGE_SIZE);
    let page = page.min(page_count - 1);
    let _ = discord_interaction::update(
        event.id,
        EditMessage {
            text: Some(dictionary_text(&entries, owner, kind, page)),
            embeds: None,
            keep_attachments: None,
            add_attachments: Vec::new(),
            buttons: Some(dictionary_buttons(kind, owner, page, entries.len())),
            mentions: None,
            suppress_embeds: None,
        },
    )
    .await;
}

async fn process_speech_event(bot_user: u64, event: Event) -> bool {
    match event {
        Event::MessageCreated(reference) => {
            let _ = process_message(bot_user, reference).await;
            false
        }
        Event::VoiceStateChanged(state) => {
            if state.user == bot_user {
                return state.current.channel.is_none();
            }
            if state.bot == Some(true) {
                return false;
            }
            let Ok(Some(connection)) = read_connection().await else {
                return false;
            };
            let previous_channel = state.previous.as_ref().and_then(|state| state.channel);
            let current_channel = state.current.channel;
            let joined = current_channel == Some(connection.channel)
                && previous_channel != Some(connection.channel);
            let left = previous_channel == Some(connection.channel)
                && current_channel != Some(connection.channel);
            if !joined && !left {
                return false;
            }
            if left {
                schedule_auto_leave_check(connection.clone(), bot_user);
                if !voice_channel_has_other_users(connection.channel, bot_user)
                    .await
                    .unwrap_or(true)
                {
                    return false;
                }
            }
            let display_name = if state.display_name == state.user.to_string() {
                format!("ユーザー{}", state.user)
            } else {
                state.display_name
            };
            let phrase = if joined {
                format!("{} がボイスチャンネルに参加しました。", display_name)
            } else {
                format!("{} がボイスチャンネルから退出しました。", display_name)
            };
            if let Ok(settings) = read_channel_settings(connection.text_channel).await
                && settings.system_read
            {
                let text_channel = connection.text_channel;
                let _ =
                    queue_system_speech_in(connection, settings, state.user, text_channel, &phrase)
                        .await;
            }
            false
        }
        _ => false,
    }
}

impl LifecycleGuest for Plugin {
    async fn run() -> Result<(), CallError> {
        let bot_user = BotIdentity::get().await.map_err(map_discord_error)?;
        if let Some(connection) = read_connection().await? {
            release_connection(connection.id).await?;
        } else {
            Storage::delete(CONNECTION_KEY).await?;
        }
        install_playback_queue()?;
        let _playback_queue = PlaybackQueueGuard;
        let mut subscription = discord_event::subscribe(
            VoiceEventFilter::new()
                .kinds([
                    EventKind::MessageCreated,
                    EventKind::ButtonInvoked,
                    EventKind::VoiceStateChanged,
                ])
                .build(),
        )
        .await
        .map_err(map_discord_error)?;
        let (mut speech_sender, mut speech_events) =
            bounded_event_channel(SPEECH_EVENT_QUEUE_CAPACITY);
        let (mut button_sender, mut button_events) =
            bounded_event_channel(BUTTON_EVENT_QUEUE_CAPACITY);
        let (speech_done, speech_finished) = oneshot::channel();
        let (button_done, button_finished) = oneshot::channel();
        let bot_user_id = bot_user.get();
        wit_bindgen::spawn_local(async move {
            while let Some(event) = speech_events.next().await {
                if process_speech_event(bot_user_id, event).await
                    && let Ok(Some(connection)) = read_connection().await
                {
                    let _ = disconnect_playback().await;
                    let _ = release_connection(connection.id).await;
                }
            }
            let _ = speech_done.send(());
        });
        wit_bindgen::spawn_local(async move {
            while let Some(event) = button_events.next().await {
                if let Event::ButtonInvoked(event) = event {
                    process_dictionary_button(event).await;
                }
            }
            let _ = button_done.send(());
        });
        start_auto_leave_monitor(bot_user.get());
        while let Some(event) = subscription.events.next().await {
            route_lifecycle_event(event, &mut speech_sender, &mut button_sender);
        }
        drop(speech_sender);
        drop(button_sender);
        let _ = speech_finished.await;
        let _ = button_finished.await;
        let _ = disconnect_playback().await;
        clear_playback_queue();
        if let Some(connection) = read_connection().await? {
            release_connection(connection.id).await?;
        }
        Ok(())
    }
}

impl CommandGuest for Plugin {
    async fn execute(event: Invocation) -> Result<(), CallError> {
        discord_interaction::defer(event.id.clone(), false)
            .await
            .map_err(map_discord_error)?;
        let result = dispatch_command(&event).await;
        let result = match result {
            Ok(result) => result,
            Err(error) => response(voice_error_message(error), Vec::new(), Vec::new()),
        };
        let original = discord_interaction::original_edit(
            event.id,
            EditMessage {
                text: Some(result.text),
                embeds: Some(result.embeds),
                keep_attachments: None,
                add_attachments: result.attachments,
                buttons: Some(result.buttons),
                mentions: result.mentions,
                suppress_embeds: None,
            },
        )
        .await
        .map_err(map_discord_error)?;
        if original.channel != event.channel {
            return Err(CallError::InvalidResult);
        }
        Ok(())
    }
}

fn tool_definition(
    id: ToolId,
    description: &str,
    schema: Value,
) -> Result<ToolDefinition, CallError> {
    Ok(ToolDefinition {
        id,
        description: description.to_owned(),
        input_schema: serde_json::to_string(&schema).map_err(|_| CallError::Internal)?,
        accepts_attachments: false,
    })
}

fn tool_value(value: Value) -> Result<ToolValue, CallError> {
    Ok(ToolValue {
        body: serde_json::to_string(&value).map_err(|_| CallError::Internal)?,
        attachments: Vec::new(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VoiceToolInput {
    action: String,
    text: Option<String>,
    auto_read: Option<bool>,
    speaker: Option<String>,
    style: Option<String>,
    speed: Option<f64>,
    pitch: Option<f64>,
    pan: Option<f64>,
    source: Option<String>,
    target: Option<String>,
}

async fn invoke_voice_tool(
    requester: Caller,
    arguments: &str,
    context: Option<ToolContext>,
) -> Result<ToolValue, CallError> {
    let input: VoiceToolInput =
        serde_json::from_str(arguments).map_err(|_| CallError::InvalidArgument)?;
    let context = context.ok_or(CallError::InvalidArgument)?;
    let channel = context.channel.ok_or(CallError::InvalidArgument)?;
    let user = context.user.ok_or(CallError::InvalidArgument)?;
    let value = match input.action.as_str() {
        "join" => {
            let connection = join_voice(user, channel, input.auto_read.unwrap_or(true))
                .await
                .map_err(JoinError::into_call_error)?;
            json!({"status":"connected", "channel_id":connection.channel})
        }
        "leave" => {
            leave_voice(channel).await?;
            json!({"status":"disconnected"})
        }
        "say" => {
            let text = input.text.as_deref().ok_or(CallError::InvalidArgument)?;
            let speaker = queue_speech(user, channel, text).await?;
            json!({"status":"queued", "speaker":speaker})
        }
        "speaker" => {
            let config = config().await?;
            let name = input.speaker.as_deref().ok_or(CallError::InvalidArgument)?;
            let style = input.style.as_deref().ok_or(CallError::InvalidArgument)?;
            let style_id = find_style_id(&config, name, style).await?;
            let settings =
                update_voice_settings(user, Some(style_id), input.speed, input.pitch, input.pan)
                    .await?;
            json!({"speaker":settings.speaker, "speed":settings.speed, "pitch":settings.pitch, "pan":settings.pan})
        }
        "dictionary-add" => {
            let source = input.source.as_deref().ok_or(CallError::InvalidArgument)?;
            let target = input.target.as_deref().ok_or(CallError::InvalidArgument)?;
            validate_dictionary_entry(source, target)?;
            change_dictionary(user_dictionary_key(user), source, Some(target)).await?;
            json!({"status":"added"})
        }
        "dictionary-delete" => {
            let source = input.source.as_deref().ok_or(CallError::InvalidArgument)?;
            let removed = change_dictionary(user_dictionary_key(user), source, None).await?;
            json!({"status":if removed {"deleted"} else {"not-found"}})
        }
        "dictionary-list" => {
            let entries = read_dictionary(user_dictionary_key(user)).await?;
            json!({"entries":entries})
        }
        "status" => {
            let connection = read_connection().await?;
            let channel_settings = read_channel_settings(channel).await?;
            let user_settings = read_user_settings(user).await?;
            json!({
                "guild_id": requester.guild,
                "connected_channel_id": connection.map(|connection| connection.channel),
                "auto_read": channel_settings.auto_read,
                "system_read": channel_settings.system_read,
                "parallel_count": channel_settings.parallel_count,
                "speaker": user_settings.speaker,
                "speed": user_settings.speed,
                "pitch": user_settings.pitch,
                "pan": user_settings.pan
            })
        }
        "styles" => {
            let speakers = list_speakers(&config().await?).await?;
            json!({"speakers":speakers.into_iter().map(|speaker| json!({"name":speaker.name,"styles":speaker.styles.into_iter().map(|style| json!({"name":style.name,"id":style.id})).collect::<Vec<_>>()})).collect::<Vec<_>>()})
        }
        _ => return Err(CallError::InvalidArgument),
    };
    tool_value(value)
}

impl ToolGuest for Plugin {
    async fn list() -> Result<Vec<ToolDefinition>, CallError> {
        Ok(vec![
            tool_definition(
                tool_id(),
                "VOICEVOXでテキストを合成し、指定GuildのVCで読み上げます。VC未接続時は一度だけ接続・再生・切断します。",
                json!({
                    "type":"object",
                    "properties":{
                        "channel_id":{"type":"string","pattern":"^[0-9]{1,20}$"},
                        "text":{"type":"string","minLength":1,"maxLength":MAX_TEXT_CHARS}
                    },
                    "required":["channel_id","text"],
                    "additionalProperties":false
                }),
            )?,
            tool_definition(
                voice_tool_id(),
                "GuildのVC接続、読み上げ、話者・個人辞書、設定状態を管理します。",
                json!({
                    "type":"object",
                    "properties":{
                        "action":{"type":"string","enum":["join","leave","say","speaker","dictionary-add","dictionary-delete","dictionary-list","status","styles"]},
                        "text":{"type":"string","maxLength":MAX_TEXT_CHARS},
                        "auto_read":{"type":"boolean"},
                        "speaker":{"type":"string"},
                        "style":{"type":"string"},
                        "speed":{"type":"number","minimum":0.5,"maximum":2.0},
                        "pitch":{"type":"number","minimum":-1.0,"maximum":1.0},
                        "pan":{"type":"number","minimum":-1.0,"maximum":1.0},
                        "source":{"type":"string","maxLength":128},
                        "target":{"type":"string","maxLength":128}
                    },
                    "required":["action"],
                    "additionalProperties":false
                }),
            )?,
        ])
    }

    async fn invoke(
        requester: Caller,
        id: ToolId,
        arguments: ToolValue,
        context: Option<ToolContext>,
    ) -> Result<ToolValue, CallError> {
        if !arguments.attachments.is_empty() || id.plugin != "voice-channel" {
            return Err(CallError::InvalidArgument);
        }
        if id.name == "voicevox" {
            return invoke_voice_tool(requester, &arguments.body, context).await;
        }
        if id.name != TOOL_NAME {
            return Err(CallError::InvalidArgument);
        }
        let input: Input =
            serde_json::from_str(&arguments.body).map_err(|_| CallError::InvalidArgument)?;
        let channel = parse_channel_id(&input.channel_id)?;
        if input.text.trim().is_empty() || input.text.chars().count() > MAX_TEXT_CHARS {
            return Err(CallError::InvalidArgument);
        }
        let user = context.and_then(|context| context.user).unwrap_or_default();
        let config = config().await?;
        let user_settings = read_user_settings(user).await?;
        let text = apply_dictionaries(user, channel, &input.text).await?;
        let parameters = speech_parameters(&config, &user_settings);
        let response = synthesis_response(&config, parameters, &text).await?;
        if let Some(connection) = read_connection().await? {
            if connection.channel != channel {
                return Err(CallError::Busy);
            }
            let QueuedPcm {
                mut sender,
                cancelled,
            } = enqueue_speech(connection.id, 1)?;
            stream_wav(response.body, parameters.pan, &mut sender, Some(cancelled)).await?;
        } else {
            send_audio_once(channel, response.body, parameters.pan).await?;
        }
        tool_value(json!({
            "status":"queued",
            "channel_id":input.channel_id,
            "speaker":parameters.speaker,
            "sample_rate":SAMPLE_RATE
        }))
    }
}

fn voice_error_message(error: CallError) -> String {
    match error {
        CallError::PermissionDenied => {
            "VOICEVOX EngineのHTTP OriginまたはVoice API Scopeが承認されていません。".to_owned()
        }
        CallError::NotFound => {
            "必要なVoice Stateまたは接続が見つかりません。Voice Channelへの参加と接続状態を確認してください。".to_owned()
        }
        CallError::Timeout | CallError::Unavailable => {
            "音声を生成または送信できませんでした。VOICEVOX EngineとVC接続を確認してください。"
                .to_owned()
        }
        CallError::Busy => "VCの接続処理中です。少し待ってから再試行してください。".to_owned(),
        CallError::LimitExceeded => "読み上げ可能な音声サイズの上限を超えました。".to_owned(),
        CallError::InvalidArgument => {
            "読み上げ設定または引数が不正です。Engine Originと話者IDを確認してください。".to_owned()
        }
        _ => "読み上げに失敗しました。Engine接続と必要なScope承認を確認してください。".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;

    use super::{
        BUTTON_EVENT_QUEUE_CAPACITY, BYTES_PER_FRAME, SAMPLE_RATE, SAMPLES_PER_FRAME,
        SPEECH_EVENT_QUEUE_CAPACITY, WavStreamDecoder, bounded_event_channel,
        nelfie::api::discord_types::{ComponentInvocation, Event, MessageRef},
        route_lifecycle_event,
    };

    fn wav(pcm: &[i16]) -> Vec<u8> {
        let data = pcm
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<_>>();
        let mut wav = Vec::with_capacity(44 + data.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        wav.extend_from_slice(&(SAMPLE_RATE * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data.len() as u32).to_le_bytes());
        wav.extend(data);
        wav
    }

    #[test]
    fn wav_decoder_emits_bounded_frames_across_arbitrary_chunks() {
        let samples = SAMPLES_PER_FRAME * 2 + 6;
        let wav = wav(&vec![16; samples]);
        let mut decoder = WavStreamDecoder::new(0.0);
        let first_frame_end = 44 + BYTES_PER_FRAME;
        decoder.push(&wav[..first_frame_end]).unwrap();

        let first = decoder.next_frame().unwrap().unwrap();
        assert_eq!(first.len(), SAMPLES_PER_FRAME);
        assert_eq!(first[0], 16.0 / 32_768.0);
        assert!(decoder.next_frame().unwrap().is_none());

        let mut frames = vec![first];
        for chunk in wav[first_frame_end..].chunks(7) {
            decoder.push(chunk).unwrap();
            while let Some(frame) = decoder.next_frame().unwrap() {
                frames.push(frame);
            }
        }
        while let Some(frame) = decoder.next_frame().unwrap() {
            frames.push(frame);
        }
        assert!(decoder.finish().unwrap().is_none());
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1].len(), SAMPLES_PER_FRAME);
        assert!(
            frames[2][..6]
                .iter()
                .all(|sample| *sample == 16.0 / 32_768.0)
        );
        assert!(frames[2][6..].iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn lifecycle_lanes_drop_newest_when_their_bounded_queue_is_full() {
        let (mut speech_sender, speech_receiver) =
            bounded_event_channel(SPEECH_EVENT_QUEUE_CAPACITY);
        let (mut button_sender, button_receiver) =
            bounded_event_channel(BUTTON_EVENT_QUEUE_CAPACITY);
        for message in 0..=SPEECH_EVENT_QUEUE_CAPACITY {
            route_lifecycle_event(
                Event::MessageCreated(MessageRef {
                    channel: 10,
                    message: message as u64,
                }),
                &mut speech_sender,
                &mut button_sender,
            );
        }
        for button in 0..=BUTTON_EVENT_QUEUE_CAPACITY {
            route_lifecycle_event(
                Event::ButtonInvoked(ComponentInvocation {
                    id: button.to_string(),
                    user: 100,
                    message: MessageRef {
                        channel: 10,
                        message: button as u64,
                    },
                    custom_id: "probe".to_owned(),
                }),
                &mut speech_sender,
                &mut button_sender,
            );
        }
        drop(speech_sender);
        drop(button_sender);

        let speech = futures::executor::block_on(speech_receiver.collect::<Vec<_>>());
        let buttons = futures::executor::block_on(button_receiver.collect::<Vec<_>>());
        assert_eq!(speech.len(), SPEECH_EVENT_QUEUE_CAPACITY);
        assert_eq!(buttons.len(), BUTTON_EVENT_QUEUE_CAPACITY);
        assert!(matches!(
            speech.first(),
            Some(Event::MessageCreated(MessageRef { message: 0, .. }))
        ));
        match speech.last().unwrap() {
            Event::MessageCreated(message) => {
                assert_eq!(message.message, (SPEECH_EVENT_QUEUE_CAPACITY - 1) as u64)
            }
            event => panic!("unexpected speech event: {event:?}"),
        }
        match buttons.first().unwrap() {
            Event::ButtonInvoked(button) => assert_eq!(button.id, "0"),
            event => panic!("unexpected button event: {event:?}"),
        }
        match buttons.last().unwrap() {
            Event::ButtonInvoked(button) => {
                assert_eq!(button.id, (BUTTON_EVENT_QUEUE_CAPACITY - 1).to_string())
            }
            event => panic!("unexpected button event: {event:?}"),
        }
    }
}

export!(Plugin);
