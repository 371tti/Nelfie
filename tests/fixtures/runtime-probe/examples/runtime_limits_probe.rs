wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:runtime-limits-probe;
        world probe {
            import nelfie:api/plugin-config@0.2.0;
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use nelfie::api::plugin_config;

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        match plugin_config::get().await?.as_str() {
            r#"{"case":"memory"}"# => measure_memory_limit(),
            _ => Err(CallError::InvalidArgument),
        }
    }
}

fn measure_memory_limit() -> Result<(), CallError> {
    const EXPECTED_PAGES: usize = 4096; // Core's 256 MiB per-plugin linear-memory limit.

    // Grow the guest's primary memory until the Core's Store limiter refuses.
    loop {
        // SAFETY: memory index 0 is this component's own linear memory.
        if unsafe { core::arch::wasm32::memory_grow::<0>(1) } == usize::MAX {
            break;
        }
    }

    // SAFETY: memory index 0 is this component's own linear memory.
    let observed_pages = unsafe { core::arch::wasm32::memory_size::<0>() };
    if observed_pages == EXPECTED_PAGES {
        Ok(())
    } else {
        Err(CallError::InvalidResult)
    }
}

export!(Probe);
