use std::time::Duration;

use anyhow::{Context, Result, ensure};
use wasmtime::{Config, Engine, OptLevel, RegallocAlgorithm};

const WASM32_ADDRESS_SPACE: u64 = 1 << 32;

/// Create the engine used by the Core and its component integration tests.
pub fn engine() -> Result<Engine> {
    ensure!(
        usize::BITS == 64,
        "the WASI Plugin runtime requires a 64-bit host"
    );
    let mut config = Config::new();
    config
        .wasm_component_model_async(true)
        .epoch_interruption(true)
        .wasm_simd(true)
        .cranelift_opt_level(OptLevel::Speed)
        .cranelift_regalloc_algorithm(RegallocAlgorithm::Backtracking)
        .signals_based_traps(true)
        .memory_reservation(WASM32_ADDRESS_SPACE)
        .memory_guard_size(WASM32_ADDRESS_SPACE)
        .memory_may_move(false);
    Engine::new(&config)
        .map_err(anyhow::Error::from)
        .context("initialize the WASI 0.3 component engine")
}

/// Periodically yield CPU-bound guest execution back to the async runtime.
pub fn spawn_epoch_ticker(engine: Engine) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(10));
        loop {
            interval.tick().await;
            engine.increment_epoch();
        }
    })
}
