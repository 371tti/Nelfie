use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use wasmtime::component::{
    Accessor, FutureReader, Lift, Linker, Lower, Source, StreamConsumer, StreamProducer,
    StreamReader, StreamResult,
};
use wasmtime::{AsContextMut, StoreContextMut};

use super::discord_api::{ensure_guild_channel, run};
use super::discord_voice::{
    PCM_FRAME_SAMPLES, VoiceAudioFrame, VoiceBackend, VoiceOwner, VoiceSendPipe,
};
use super::execution::{State, wit};
use super::{Access, DiscordBackend};

use twilight_model::guild::Permissions;
use wit::nelfie::api::common::CallError;
use wit::nelfie::api::discord_types::{
    ChannelKind, DiscordError, ReceivedAudioF32, ReceivedAudioI16, VoiceConnection, VoiceState,
};

pub(super) fn add_to_linker(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    let mut voice = linker.instance("nelfie:api/discord-voice@0.2.0")?;
    voice.func_wrap_concurrent("join", |accessor: &Accessor<State>, (channel,): (u64,)| {
        Box::pin(async move { Ok((voice_join(accessor, channel).await,)) })
    })?;
    voice.func_wrap_concurrent("leave", |accessor: &Accessor<State>, (id,): (String,)| {
        Box::pin(async move { Ok((voice_leave(accessor, id).await,)) })
    })?;
    voice.func_wrap_concurrent(
        "state-get",
        |accessor: &Accessor<State>, (user,): (u64,)| {
            Box::pin(async move { Ok((voice_state_get(accessor, user).await,)) })
        },
    )?;
    voice.func_wrap_concurrent(
        "state-list",
        |accessor: &Accessor<State>, (channel,): (u64,)| {
            Box::pin(async move { Ok((voice_state_list(accessor, channel).await,)) })
        },
    )?;

    let mut audio = linker.instance("nelfie:api/discord-voice-audio@0.2.0")?;
    audio.func_wrap_concurrent(
        "send-i16",
        |accessor: &Accessor<State>, (id, samples): (String, StreamReader<Vec<i16>>)| {
            Box::pin(async move {
                Ok((voice_audio_send::<i16>(
                    accessor,
                    id,
                    samples,
                    "core.discord.voice.audio.send-i16",
                )
                .await,))
            })
        },
    )?;
    audio.func_wrap_concurrent(
        "send-f32",
        |accessor: &Accessor<State>, (id, samples): (String, StreamReader<Vec<f32>>)| {
            Box::pin(async move {
                Ok((voice_audio_send::<f32>(
                    accessor,
                    id,
                    samples,
                    "core.discord.voice.audio.send-f32",
                )
                .await,))
            })
        },
    )?;
    audio.func_wrap_concurrent(
        "receive-i16",
        |accessor: &Accessor<State>, (id,): (String,)| {
            Box::pin(async move {
                Ok((voice_audio_receive::<ReceivedAudioI16>(
                    accessor,
                    id,
                    "core.discord.voice.audio.receive-i16",
                )
                .await,))
            })
        },
    )?;
    audio.func_wrap_concurrent(
        "receive-f32",
        |accessor: &Accessor<State>, (id,): (String,)| {
            Box::pin(async move {
                Ok((voice_audio_receive::<ReceivedAudioF32>(
                    accessor,
                    id,
                    "core.discord.voice.audio.receive-f32",
                )
                .await,))
            })
        },
    )?;
    Ok(())
}

async fn voice_join(
    accessor: &Accessor<State>,
    channel: u64,
) -> Result<VoiceConnection, DiscordError> {
    let (backend, guild, role, access, caller) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.voice.join"))?;
    let channel_access = match ensure_guild_channel(
        &backend,
        &access,
        guild,
        role,
        channel,
        Permissions::VIEW_CHANNEL | Permissions::CONNECT,
    )
    .await
    {
        Ok(access) => access,
        Err(error) => {
            tracing::warn!(
                guild,
                channel,
                ?error,
                "voice join channel validation failed"
            );
            return Err(error);
        }
    };
    if !matches!(
        channel_access.channel.kind,
        ChannelKind::Voice | ChannelKind::Stage
    ) {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let voice = voice_backend(&backend)?;
    let owner = owner(&caller);
    let session_access = access.for_plugin_lifetime(&caller);
    let connection = tokio::select! {
        biased;
        _ = access.cancelled() => return Err(DiscordError::Call(CallError::Cancelled)),
        result = voice.join(guild, channel, owner, access.clone(), session_access) => result?,
    };
    accessor.with(|mut store| store.data_mut().signal_lifecycle_ready());
    Ok(VoiceConnection {
        id: connection.id,
        channel: connection.channel,
    })
}

async fn voice_leave(accessor: &Accessor<State>, id: String) -> Result<(), DiscordError> {
    let (backend, _, _, access, caller) =
        accessor.with(|mut store| store.data_mut().discord_call("core.discord.voice.leave"))?;
    let voice = voice_backend(&backend)?;
    run(access.clone(), voice.leave(&id, &owner(&caller))).await
}

async fn voice_state_get(
    accessor: &Accessor<State>,
    user: u64,
) -> Result<VoiceState, DiscordError> {
    let (backend, guild, role, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.voice.state.get")
    })?;
    if user == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let voice = voice_backend(&backend)?;
    let state = match run(access.clone(), async move { voice.state_get(guild, user) }).await {
        Ok(state) => state,
        Err(error) => {
            tracing::warn!(guild, user, ?error, "voice state lookup failed");
            return Err(error);
        }
    };
    if let Some(channel) = state.channel {
        if let Err(error) = ensure_guild_channel(
            &backend,
            &access,
            guild,
            role,
            channel,
            Permissions::VIEW_CHANNEL,
        )
        .await
        {
            tracing::warn!(
                guild,
                user,
                channel,
                ?error,
                "voice state channel validation failed"
            );
            return Err(error);
        }
    }
    Ok(state)
}

async fn voice_state_list(
    accessor: &Accessor<State>,
    channel: u64,
) -> Result<Vec<VoiceState>, DiscordError> {
    let (backend, guild, role, access, _) = accessor.with(|mut store| {
        store
            .data_mut()
            .discord_call("core.discord.voice.state.list")
    })?;
    if channel == 0 {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let channel_access = ensure_guild_channel(
        &backend,
        &access,
        guild,
        role,
        channel,
        Permissions::VIEW_CHANNEL,
    )
    .await?;
    if !matches!(
        channel_access.channel.kind,
        ChannelKind::Voice | ChannelKind::Stage
    ) {
        return Err(DiscordError::Call(CallError::InvalidArgument));
    }
    let voice = voice_backend(&backend)?;
    let states = run(
        access.clone(),
        async move { voice.state_list(guild, channel) },
    )
    .await?;
    Ok(states
        .into_iter()
        .map(|state| VoiceState {
            user: state.user,
            channel: state.channel,
            muted: state.muted,
            deafened: state.deafened,
        })
        .collect())
}

trait PcmSample: Copy + Lift + Send + Sync + Unpin + 'static {
    fn is_valid(frame: &[Self]) -> bool;
    fn into_f32(frame: Vec<Self>) -> Vec<f32>;
}

impl PcmSample for i16 {
    fn is_valid(_: &[Self]) -> bool {
        true
    }

    fn into_f32(frame: Vec<Self>) -> Vec<f32> {
        frame
            .into_iter()
            .map(|sample| sample as f32 / 32_768.0)
            .collect()
    }
}

impl PcmSample for f32 {
    fn is_valid(frame: &[Self]) -> bool {
        frame
            .iter()
            .all(|sample| sample.is_finite() && (-1.0..=1.0).contains(sample))
    }

    fn into_f32(frame: Vec<Self>) -> Vec<f32> {
        frame
    }
}

async fn voice_audio_send<T: PcmSample>(
    accessor: &Accessor<State>,
    id: String,
    samples: StreamReader<Vec<T>>,
    scope: &'static str,
) -> Result<FutureReader<Result<(), DiscordError>>, DiscordError> {
    let (backend, guild, role, access, caller) =
        accessor.with(|mut store| store.data_mut().discord_call(scope))?;
    let voice = voice_backend(&backend)?;
    let owner = owner(&caller);
    let channel = voice.channel(&id, &owner)?;
    ensure_guild_channel(
        &backend,
        &access,
        guild,
        role,
        channel,
        Permissions::VIEW_CHANNEL | Permissions::CONNECT | Permissions::SPEAK,
    )
    .await?;
    let pipe = voice.audio_send_start(&id, &owner)?;
    let session_access = access.for_plugin_lifetime(&caller);
    let (completed_sender, completed) = oneshot::channel();
    accessor
        .with(|mut store| {
            let future = FutureReader::new(
                store.as_context_mut(),
                send_completion(completed, session_access.clone()),
            )?;
            samples.pipe(
                store.as_context_mut(),
                AudioSendConsumer::<T>::new(pipe, session_access, completed_sender),
            )?;
            Ok::<_, wasmtime::Error>(future)
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))
}

trait ReceiveFrame: Lift + Lower + Send + Sync + Unpin + 'static {
    fn from_voice(frame: VoiceAudioFrame) -> Self;
}

impl ReceiveFrame for ReceivedAudioI16 {
    fn from_voice(frame: VoiceAudioFrame) -> Self {
        Self {
            speaker: frame.speaker,
            samples: frame.samples,
        }
    }
}

impl ReceiveFrame for ReceivedAudioF32 {
    fn from_voice(frame: VoiceAudioFrame) -> Self {
        Self {
            speaker: frame.speaker,
            samples: frame
                .samples
                .into_iter()
                .map(|sample| sample as f32 / 32_768.0)
                .collect(),
        }
    }
}

async fn voice_audio_receive<T: ReceiveFrame>(
    accessor: &Accessor<State>,
    id: String,
    scope: &'static str,
) -> Result<(StreamReader<T>, FutureReader<Result<(), DiscordError>>), DiscordError> {
    let (backend, guild, role, access, caller) =
        accessor.with(|mut store| store.data_mut().discord_call(scope))?;
    let voice = voice_backend(&backend)?;
    let channel = voice.channel(&id, &owner(&caller))?;
    ensure_guild_channel(
        &backend,
        &access,
        guild,
        role,
        channel,
        Permissions::VIEW_CHANNEL | Permissions::CONNECT,
    )
    .await?;
    let input = voice.audio_receive_start(&id, &owner(&caller))?;
    let revoke_cancel = input.cancel.clone();
    let revoke_access = access.clone();
    tokio::spawn(async move {
        revoke_access.cancelled().await;
        revoke_cancel.cancel();
    });
    accessor
        .with(|mut store| {
            let completed = FutureReader::new(
                store.as_context_mut(),
                receive_completion(input.completed, access.clone(), input.cancel.clone()),
            )?;
            let stream = StreamReader::new(
                store.as_context_mut(),
                AudioReceiveProducer::<T> {
                    receiver: input.receiver,
                    access,
                    cancel: input.cancel,
                    marker: std::marker::PhantomData,
                },
            )?;
            Ok::<_, wasmtime::Error>((stream, completed))
        })
        .map_err(|_| DiscordError::Call(CallError::Internal))
}

fn voice_backend(backend: &Arc<dyn DiscordBackend>) -> Result<Arc<dyn VoiceBackend>, DiscordError> {
    backend
        .voice_backend()
        .ok_or(DiscordError::Call(CallError::Unavailable))
}

fn owner(caller: &super::CallContext) -> VoiceOwner {
    VoiceOwner {
        instance: caller.instance().clone(),
        activation: caller.activation(),
    }
}

struct AudioSendConsumer<T> {
    pipe: Option<VoiceSendPipe>,
    access: Access,
    pending: Option<Vec<T>>,
    reserve: Option<ReserveFuture>,
    completed: Option<oneshot::Sender<Result<(), CallError>>>,
}

type ReserveFuture = Pin<
    Box<
        dyn Future<Output = Result<mpsc::OwnedPermit<Vec<f32>>, mpsc::error::SendError<()>>> + Send,
    >,
>;

impl<T: PcmSample> AudioSendConsumer<T> {
    fn new(
        pipe: VoiceSendPipe,
        access: Access,
        completed: oneshot::Sender<Result<(), CallError>>,
    ) -> Self {
        Self {
            pipe: Some(pipe),
            access,
            pending: None,
            reserve: None,
            completed: Some(completed),
        }
    }

    fn complete(
        &mut self,
        result: Result<(), CallError>,
        completed: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        if let Some(sender) = self.completed.take() {
            let _ = sender.send(result);
        }
        if let Some(pipe) = self.pipe.take() {
            pipe.finish(completed);
        }
        Poll::Ready(Ok(StreamResult::Dropped))
    }
}

impl<T: PcmSample> StreamConsumer<State> for AudioSendConsumer<T> {
    type Item = Vec<T>;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'_, State>,
        mut source: Source<'_, Self::Item>,
        finish: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        if !this.access.is_live() {
            return this.complete(Err(CallError::Cancelled), false);
        }

        if this.pending.is_none() {
            let mut frames = Vec::with_capacity(1);
            source.read(store.as_context_mut(), &mut frames)?;
            if let Some(frame) = frames.pop() {
                if frame.len() != PCM_FRAME_SAMPLES {
                    return this.complete(Err(CallError::InvalidArgument), false);
                }
                if !T::is_valid(&frame) {
                    return this.complete(Err(CallError::InvalidArgument), false);
                }
                this.pending = Some(frame);
            } else if finish {
                return this.complete(Ok(()), true);
            } else {
                return Poll::Pending;
            }
        }

        if this.reserve.is_none() {
            let Some(pipe) = this.pipe.as_ref() else {
                return this.complete(Err(CallError::Cancelled), false);
            };
            this.reserve = Some(Box::pin(pipe.sender().clone().reserve_owned()));
        }
        let reserve = this.reserve.as_mut().expect("reserve future initialized");
        match reserve.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(permit)) => {
                this.reserve = None;
                if let Some(frame) = this.pending.take() {
                    permit.send(T::into_f32(frame));
                }
                Poll::Ready(Ok(StreamResult::Completed))
            }
            Poll::Ready(Err(_)) => this.complete(Err(CallError::Cancelled), false),
        }
    }
}

impl<T> Drop for AudioSendConsumer<T> {
    fn drop(&mut self) {
        let completed = self.access.is_live() && self.pending.is_none();
        if let Some(sender) = self.completed.take() {
            let result = if completed {
                Ok(())
            } else {
                Err(CallError::Cancelled)
            };
            let _ = sender.send(result);
        }
        if let Some(pipe) = self.pipe.take() {
            pipe.finish(completed);
        }
    }
}

fn send_completion(
    completed: oneshot::Receiver<Result<(), CallError>>,
    access: Access,
) -> impl Future<Output = wasmtime::Result<Result<(), DiscordError>>> + Send + 'static {
    async move {
        let result = tokio::select! {
            biased;
            _ = access.cancelled() => Err(CallError::Cancelled),
            result = completed => result.unwrap_or(Err(CallError::Unavailable)),
        };
        wasmtime::error::Ok(result.map_err(DiscordError::Call))
    }
}

struct AudioReceiveProducer<T> {
    receiver: mpsc::Receiver<Result<VoiceAudioFrame, CallError>>,
    access: Access,
    cancel: CancellationToken,
    marker: std::marker::PhantomData<T>,
}

impl<T: ReceiveFrame> StreamProducer<State> for AudioReceiveProducer<T> {
    type Item = T;
    type Buffer = wasmtime::component::VecBuffer<T>;

    fn poll_produce<'a>(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut store: StoreContextMut<'a, State>,
        mut destination: wasmtime::component::Destination<'a, Self::Item, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let this = self.as_mut().get_mut();
        if !this.access.is_live() || this.cancel.is_cancelled() {
            this.cancel.cancel();
            destination.set_buffer(wasmtime::component::VecBuffer::from(Vec::new()));
            return Poll::Ready(Ok(StreamResult::Dropped));
        }

        let capacity = destination.remaining(&mut store).unwrap_or(1).clamp(1, 64);
        let mut batch = Vec::with_capacity(capacity);
        let mut closed = false;
        for _ in 0..capacity {
            match Pin::new(&mut this.receiver).poll_recv(cx) {
                Poll::Ready(Some(Ok(frame))) => batch.push(T::from_voice(frame)),
                Poll::Ready(Some(Err(_))) | Poll::Ready(None) => {
                    closed = true;
                    break;
                }
                Poll::Pending => break,
            }
        }
        if batch.is_empty() && !closed {
            return Poll::Pending;
        }
        let done = closed && batch.is_empty();
        destination.set_buffer(wasmtime::component::VecBuffer::from(batch));
        if done {
            Poll::Ready(Ok(StreamResult::Dropped))
        } else {
            Poll::Ready(Ok(StreamResult::Completed))
        }
    }
}

impl<T> Drop for AudioReceiveProducer<T> {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn receive_completion(
    completed: oneshot::Receiver<Result<(), CallError>>,
    access: Access,
    cancel: CancellationToken,
) -> impl Future<Output = wasmtime::Result<Result<(), DiscordError>>> + Send + 'static {
    async move {
        let _cancel = CancelOnDrop(cancel.clone());
        let result = tokio::select! {
            biased;
            _ = access.cancelled() => Err(CallError::Cancelled),
            result = completed => result.unwrap_or(Err(CallError::Unavailable)),
        };
        wasmtime::error::Ok(result.map_err(DiscordError::Call))
    }
}

struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
