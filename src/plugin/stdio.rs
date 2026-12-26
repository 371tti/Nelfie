use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::sync::oneshot;
use wasmtime::StoreContextMut;
use wasmtime::component::{
    Destination, FutureReader, Linker, Source, StreamConsumer, StreamProducer, StreamReader,
    StreamResult,
};
use wasmtime_wasi::p3::bindings::cli::types::ErrorCode;

use super::Access;
use super::execution::State;

const STDIN: &str = "core.wasi.cli.stdin.read-via-stream";
const STDOUT: &str = "core.wasi.cli.stdout.write-via-stream";
const STDERR: &str = "core.wasi.cli.stderr.write-via-stream";
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;

pub(super) fn add_to_linker(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    linker.instance("wasi:cli/stdin@0.3.0")?.func_wrap(
        "read-via-stream",
        |mut store, (): ()| {
            let result = store
                .data()
                .wasi_access(STDIN)
                .map(|_| ())
                .map_err(|_| ErrorCode::Io);
            let input = StreamReader::new(&mut store, ClosedInput)?;
            let done = FutureReader::new(&mut store, async move { wasmtime::error::Ok(result) })?;
            Ok(((input, done),))
        },
    )?;

    for (interface, scope) in [
        ("wasi:cli/stdout@0.3.0", STDOUT),
        ("wasi:cli/stderr@0.3.0", STDERR),
    ] {
        linker.instance(interface)?.func_wrap(
            "write-via-stream",
            move |mut store, (mut output,): (StreamReader<u8>,)| {
                let Ok(lease) = store.data().wasi_access(scope) else {
                    output.close(&mut store)?;
                    let done = FutureReader::new(&mut store, async {
                        wasmtime::error::Ok(Err(ErrorCode::Io))
                    })?;
                    return Ok((done,));
                };
                let (completion, result) = oneshot::channel();
                output.pipe(
                    &mut store,
                    Output {
                        lease: lease.clone(),
                        remaining: MAX_OUTPUT_BYTES,
                        completion: Some(completion),
                    },
                )?;
                let done = FutureReader::new(&mut store, async move {
                    let result = tokio::select! {
                        biased;
                        _ = lease.cancelled() => Err(ErrorCode::Pipe),
                        result = result => result.unwrap_or(Err(ErrorCode::Pipe)),
                    };
                    wasmtime::error::Ok(result)
                })?;
                Ok((done,))
            },
        )?;
    }
    Ok(())
}

struct ClosedInput;

impl StreamProducer<State> for ClosedInput {
    type Item = u8;
    type Buffer = tokio_util::bytes::BytesMut;

    fn poll_produce<'a>(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: StoreContextMut<'a, State>,
        _: Destination<'a, u8, Self::Buffer>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        Poll::Ready(Ok(StreamResult::Dropped))
    }
}

// Each plugin gets an isolated output sink. Host stdout and stderr stay
// unavailable, and neither payloads nor arbitrary guest text enter audit logs.
struct Output {
    lease: Access,
    remaining: usize,
    completion: Option<oneshot::Sender<Result<(), ErrorCode>>>,
}

impl StreamConsumer<State> for Output {
    type Item = u8;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
        store: StoreContextMut<'_, State>,
        source: Source<u8>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut source = source.as_direct(store);
        let size = source.remaining().len();
        if !self.lease.is_live() || size > self.remaining {
            if let Some(completion) = self.completion.take() {
                let _ = completion.send(Err(ErrorCode::Pipe));
            }
            return Poll::Ready(Ok(StreamResult::Dropped));
        }
        source.mark_read(size);
        self.remaining -= size;
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Some(completion) = self.completion.take() {
            let _ = completion.send(Ok(()));
        }
    }
}
