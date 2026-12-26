use std::time::Duration;

use wasmtime::component::{ComponentNamedList, Lift, Linker, LinkerInstance, Lower};
use wasmtime_wasi::clocks::WasiClocksView;
use wasmtime_wasi::p3::bindings::clocks::{monotonic_clock, system_clock};
use wasmtime_wasi::p3::bindings::random::{insecure, insecure_seed, random};

use super::execution::State;

const MAX_RANDOM_BYTES: u64 = 64 * 1024;

pub(super) fn add_to_linker(linker: &mut Linker<State>) -> wasmtime::Result<()> {
    // Types only. Clock and CLI operations are registered individually below.
    linker.instance("wasi:clocks/types@0.3.0")?;
    linker.instance("wasi:cli/types@0.3.0")?;
    super::stdio::add_to_linker(linker)?;
    super::package_fs::add_to_linker(linker)?;
    super::http_api::add_to_linker(linker)?;

    let mut env = linker.instance("wasi:cli/environment@0.3.0")?;
    sync(
        &mut env,
        "get-environment",
        "core.wasi.cli.environment.get-environment",
        |_, ()| Ok((Vec::<(String, String)>::new(),)),
    )?;
    sync(
        &mut env,
        "get-arguments",
        "core.wasi.cli.environment.get-arguments",
        |_, ()| Ok((Vec::<String>::new(),)),
    )?;
    sync(
        &mut env,
        "get-initial-cwd",
        "core.wasi.cli.environment.get-initial-cwd",
        |_, ()| Ok((None::<String>,)),
    )?;

    let mut exit = linker.instance("wasi:cli/exit@0.3.0")?;
    sync(
        &mut exit,
        "exit",
        "core.wasi.cli.exit.exit",
        |_, (status,): (Result<(), ()>,)| -> wasmtime::Result<()> {
            Err(wasmtime::format_err!(wasmtime_wasi::I32Exit(
                if status.is_ok() { 0 } else { 1 }
            )))
        },
    )?;
    sync(
        &mut exit,
        "exit-with-code",
        "core.wasi.cli.exit.exit-with-code",
        |_, (code,): (u8,)| -> wasmtime::Result<()> {
            Err(wasmtime::format_err!(wasmtime_wasi::I32Exit(i32::from(
                code
            ))))
        },
    )?;

    let mut monotonic_clock = linker.instance("wasi:clocks/monotonic-clock@0.3.0")?;
    sync(
        &mut monotonic_clock,
        "now",
        "core.wasi.clocks.monotonic-clock.now",
        |state, ()| monotonic_clock::Host::now(&mut state.clocks()).map(|value| (value,)),
    )?;
    sync(
        &mut monotonic_clock,
        "get-resolution",
        "core.wasi.clocks.monotonic-clock.get-resolution",
        |state, ()| {
            monotonic_clock::Host::get_resolution(&mut state.clocks()).map(|value| (value,))
        },
    )?;
    monotonic_clock.func_wrap_concurrent("wait-for", |accessor, (nanos,): (u64,)| {
        Box::pin(async move {
            let lease = accessor.with(|mut access| {
                access
                    .data_mut()
                    .wasi_access("core.wasi.clocks.monotonic-clock.wait-for")
            })?;
            wait(lease, nanos).await
        })
    })?;
    monotonic_clock.func_wrap_concurrent("wait-until", |accessor, (when,): (u64,)| {
        Box::pin(async move {
            let (lease, nanos) = accessor.with(|mut access| {
                let state = access.data_mut();
                let lease = state.wasi_access("core.wasi.clocks.monotonic-clock.wait-until")?;
                let now = monotonic_clock::Host::now(&mut state.clocks())?;
                wasmtime::error::Ok((lease, when.saturating_sub(now)))
            })?;
            wait(lease, nanos).await
        })
    })?;

    let mut system_clock = linker.instance("wasi:clocks/system-clock@0.3.0")?;
    sync(
        &mut system_clock,
        "now",
        "core.wasi.clocks.system-clock.now",
        |state, ()| system_clock::Host::now(&mut state.clocks()).map(|value| (value,)),
    )?;
    sync(
        &mut system_clock,
        "get-resolution",
        "core.wasi.clocks.system-clock.get-resolution",
        |state, ()| system_clock::Host::get_resolution(&mut state.clocks()).map(|value| (value,)),
    )?;

    let mut random = linker.instance("wasi:random/random@0.3.0")?;
    sync(
        &mut random,
        "get-random-bytes",
        "core.wasi.random.random.get-random-bytes",
        |state, (len,): (u64,)| {
            check_random_size(len)?;
            random::Host::get_random_bytes(state.wasi.random(), len).map(|value| (value,))
        },
    )?;
    sync(
        &mut random,
        "get-random-u64",
        "core.wasi.random.random.get-random-u64",
        |state, ()| random::Host::get_random_u64(state.wasi.random()).map(|value| (value,)),
    )?;
    let mut insecure = linker.instance("wasi:random/insecure@0.3.0")?;
    sync(
        &mut insecure,
        "get-insecure-random-bytes",
        "core.wasi.random.insecure.get-insecure-random-bytes",
        |state, (len,): (u64,)| {
            check_random_size(len)?;
            insecure::Host::get_insecure_random_bytes(state.wasi.random(), len)
                .map(|value| (value,))
        },
    )?;
    sync(
        &mut insecure,
        "get-insecure-random-u64",
        "core.wasi.random.insecure.get-insecure-random-u64",
        |state, ()| {
            insecure::Host::get_insecure_random_u64(state.wasi.random()).map(|value| (value,))
        },
    )?;
    sync(
        &mut linker.instance("wasi:random/insecure-seed@0.3.0")?,
        "get-insecure-seed",
        "core.wasi.random.insecure-seed.get-insecure-seed",
        |state, ()| {
            insecure_seed::Host::get_insecure_seed(state.wasi.random()).map(|value| (value,))
        },
    )?;
    Ok(())
}

fn sync<Params, Return>(
    instance: &mut LinkerInstance<State>,
    name: &str,
    scope: &'static str,
    operation: impl Fn(&mut State, Params) -> wasmtime::Result<Return> + Send + Sync + 'static,
) -> wasmtime::Result<()>
where
    Params: ComponentNamedList + Lift + 'static,
    Return: ComponentNamedList + Lower + 'static,
{
    instance.func_wrap(name, move |mut store, params| {
        let state = store.data_mut();
        let lease = state.wasi_access(scope)?;
        if !lease.is_live() {
            wasmtime::bail!("WASI operation cancelled");
        }
        operation(state, params)
    })
}

async fn wait(lease: super::Access, nanos: u64) -> wasmtime::Result<()> {
    tokio::select! {
        biased;
        _ = lease.cancelled() => wasmtime::bail!("WASI clock wait cancelled"),
        _ = tokio::time::sleep(Duration::from_nanos(nanos)) => Ok(()),
    }
}

fn check_random_size(len: u64) -> wasmtime::Result<()> {
    wasmtime::ensure!(
        len <= MAX_RANDOM_BYTES,
        "WASI random request exceeds the size limit"
    );
    Ok(())
}
