use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use wasmtime::component::{
    Component, FutureConsumer, FutureReader, Instance, Linker, ResourceTable, Source,
    StreamConsumer, StreamReader, StreamResult,
};
use wasmtime::{Store, StoreContextMut};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView};

#[derive(Default)]
struct ProbeState {
    wasi: WasiCtx,
    http: WasiHttpCtx,
    table: ResourceTable,
    values: Vec<u32>,
}

impl WasiView for ProbeState {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

impl WasiHttpView for ProbeState {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: Default::default(),
        }
    }
}

struct CollectValues;

impl StreamConsumer<ProbeState> for CollectValues {
    type Item = u32;

    fn poll_consume(
        self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        mut store: StoreContextMut<'_, ProbeState>,
        mut source: Source<'_, u32>,
        _: bool,
    ) -> Poll<wasmtime::Result<StreamResult>> {
        let mut values = Vec::with_capacity(3);
        source.read(&mut store, &mut values)?;
        store.data_mut().values.extend(values);
        Poll::Ready(Ok(StreamResult::Completed))
    }
}

struct Complete(Option<oneshot::Sender<bool>>);

impl FutureConsumer<ProbeState> for Complete {
    type Item = bool;

    fn poll_consume(
        mut self: Pin<&mut Self>,
        _: &mut TaskContext<'_>,
        store: StoreContextMut<'_, ProbeState>,
        mut source: Source<'_, bool>,
        _: bool,
    ) -> Poll<wasmtime::Result<()>> {
        let mut values = Vec::with_capacity(1);
        source.read(store, &mut values)?;
        if let Some(value) = values.pop()
            && let Some(sender) = self.0.take()
        {
            let _ = sender.send(value);
        }
        Poll::Ready(Ok(()))
    }
}

mod support;

async fn instantiate(wasi: WasiCtx) -> Result<(Store<ProbeState>, Instance)> {
    static GUEST: OnceLock<Result<Vec<u8>, String>> = OnceLock::new();
    let bytes = GUEST
        .get_or_init(|| support::build_component(None).map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|error| anyhow!("{error}"))?;
    let engine = nelfie::runtime::engine()?;
    let component = Component::new(&engine, bytes)?;
    let mut linker = Linker::<ProbeState>::new(&engine);
    // This linker only runs the known test Component. The Core adds its own
    // per-operation authorization before it exposes these imports to plugins.
    wasmtime_wasi::p3::add_to_linker(&mut linker)?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;
    linker
        .root()
        .func_wrap_concurrent("reply", |_, (value,): (u32,)| {
            Box::pin(async move {
                tokio::task::yield_now().await;
                Ok((value * 2,))
            })
        })?;
    let mut store = Store::new(
        &engine,
        ProbeState {
            wasi,
            ..ProbeState::default()
        },
    );
    store.epoch_deadline_async_yield_and_update(1);
    let instance = linker.instantiate_async(&mut store, &component).await?;
    Ok((store, instance))
}

#[tokio::test(flavor = "multi_thread")]
async fn native_async_roundtrip_and_reader_close() -> Result<()> {
    let (mut store, instance) = instantiate(WasiCtx::builder().build()).await?;
    let roundtrip = instance.get_typed_func::<(u32,), ((StreamReader<u32>, FutureReader<bool>),)>(
        &mut store,
        "roundtrip",
    )?;

    for accept in [true, false] {
        let finished = tokio::time::timeout(
            Duration::from_secs(10),
            store.run_concurrent(async |accessor| -> Result<bool> {
                let ((mut stream, done),) = roundtrip.call_concurrent(accessor, (21,)).await?;
                let (tx, rx) = oneshot::channel();
                accessor.with(|access| done.pipe(access, Complete(Some(tx))))?;
                if accept {
                    accessor.with(|access| stream.pipe(access, CollectValues))?;
                } else {
                    stream.close_with(accessor)?;
                }
                Ok(rx.await?)
            }),
        )
        .await???;
        assert_eq!(finished, accept);
        if accept {
            assert_eq!(store.data().values, [42, 43, 44]);
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn reads_package_and_http_and_rejects_preopen_writes() -> Result<()> {
    let directory = tempfile::tempdir()?;
    std::fs::write(directory.path().join("data.txt"), b"package data")?;
    let mut wasi = WasiCtx::builder();
    wasi.preopened_dir(directory.path(), "/package", FsPerms::ReadOnly)?;
    let (mut store, instance) = instantiate(wasi.build()).await?;
    let package = instance
        .get_typed_func::<(String,), (Result<Vec<u8>, String>,)>(&mut store, "read-package")?;
    let write_package =
        instance.get_typed_func::<(String,), (Result<(), String>,)>(&mut store, "write-package")?;
    let http =
        instance.get_typed_func::<(String,), (Result<Vec<u8>, String>,)>(&mut store, "get-http")?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let authority = listener.local_addr()?.to_string();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await?;
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            ensure!(request.len() < 4096, "oversized request in fixture");
            request.push(socket.read_u8().await?);
        }
        ensure!(request.starts_with(b"GET /probe HTTP/1.1\r\n"));
        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nresponse body",
            )
            .await?;
        socket.shutdown().await?;
        Ok::<_, anyhow::Error>(())
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        store
            .run_concurrent(async |accessor| -> Result<()> {
                let (file,) = package
                    .call_concurrent(accessor, ("data.txt".into(),))
                    .await?;
                assert_eq!(file.map_err(|e| anyhow!(e))?, b"package data");
                let (write,) = write_package
                    .call_concurrent(accessor, ("should-not-exist.txt".into(),))
                    .await?;
                assert_eq!(write, Err("ErrorCode::NotPermitted".into()));
                let (response,) = http.call_concurrent(accessor, (authority,)).await?;
                assert_eq!(response.map_err(|e| anyhow!(e))?, b"response body");
                Ok(())
            })
            .await??;
        server.await??;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    assert!(!directory.path().join("should-not-exist.txt").exists());
    Ok(())
}
