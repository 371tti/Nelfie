wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:wasi-core-probe;
        world probe {
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use wasip3::cli::{environment, stderr, stdin, stdout};
use wasip3::clocks::{monotonic_clock, system_clock};
use wasip3::random::{insecure, insecure_seed, random};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        if !environment::get_environment().is_empty()
            || !environment::get_arguments().is_empty()
            || environment::get_initial_cwd().is_some()
        {
            return Err(CallError::InvalidResult);
        }
        let (input, result) = stdin::read_via_stream();
        if !input.collect().await.is_empty() || result.await.is_err() {
            return Err(CallError::InvalidResult);
        }
        let (mut writer, reader) = wasip3::wit_stream::new::<u8>();
        let completion = stdout::write_via_stream(reader);
        if !writer.write_all(vec![1, 2, 3]).await.is_empty() {
            return Err(CallError::InvalidResult);
        }
        drop(writer);
        completion.await.map_err(|_| CallError::InvalidResult)?;
        let (writer, reader) = wasip3::wit_stream::new::<u8>();
        let completion = stderr::write_via_stream(reader);
        drop(writer);
        completion.await.map_err(|_| CallError::InvalidResult)?;
        let before = monotonic_clock::now();
        monotonic_clock::wait_until(before).await;
        monotonic_clock::wait_for(1).await;
        if monotonic_clock::now() < before
            || monotonic_clock::get_resolution() == 0
            || system_clock::now().seconds == 0
            || system_clock::get_resolution() == 0
        {
            return Err(CallError::InvalidResult);
        }
        if random::get_random_bytes(16).len() != 16
            || insecure::get_insecure_random_bytes(0).len() != 0
        {
            return Err(CallError::InvalidResult);
        }
        let _ = insecure::get_insecure_random_u64();
        let _ = insecure_seed::get_insecure_seed();
        let _ = random::get_random_u64();
        Ok(())
    }
}

export!(Probe);
