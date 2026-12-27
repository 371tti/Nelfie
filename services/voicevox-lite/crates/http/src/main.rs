mod api;
mod routes;
mod server;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::{Context, bail};
use tracing_subscriber::{EnvFilter, fmt};
use voicevox_core::nonblocking::Onnxruntime;
use voicevox_engine_lite::{Config, Engine, EnglishMode, FrontendBackend, FrontendDefaults};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    fmt()
        .compact()
        .with_target(false)
        .with_thread_ids(false)
        .with_thread_names(false)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let Some(args) = parse_args()? else {
        return Ok(());
    };

    tracing::info!(
        address = %SocketAddr::new(args.host, args.port),
        cpu_threads = args.cpu_threads,
        max_concurrent_inference = args.max_concurrent_inference,
        frontend_backend = args.frontend_defaults.backend.as_str(),
        legacy_english_mode = args.frontend_defaults.legacy_english_mode.as_str(),
        haqumei_english_mode = args.frontend_defaults.haqumei_english_mode.as_str(),
        "Server starting"
    );
    let data_dir_for_runtime = args.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        voicevox_engine_lite_downloader::ensure_runtime(&data_dir_for_runtime)
    })
    .await
    .context("failed to prepare ONNX Runtime")??;

    let onnxruntime_path = args
        .data_dir
        .join("onnxruntime")
        .join("lib")
        .join(Onnxruntime::LIB_RECOMMENDED_VERSIONED_FILENAME);
    let open_jtalk_dict_dir = camino::Utf8PathBuf::from_path_buf(
        args.data_dir.join("dict").join("open_jtalk_dic_utf_8-1.11"),
    )
    .map_err(|path| {
        anyhow::anyhow!(
            "Open JTalk dictionary path must be UTF-8: {}",
            path.display()
        )
    })?;
    let voice_model_paths = list_voice_models(&args.data_dir)?;
    tracing::info!(
        model_count = voice_model_paths.len(),
        "Loading VOICEVOX CORE"
    );
    let engine = Engine::new(Config {
        onnxruntime_path,
        open_jtalk_dict_dir,
        voice_model_paths,
        cpu_num_threads: args.cpu_threads,
        max_concurrent_inference: args.max_concurrent_inference,
        frontend_defaults: args.frontend_defaults,
        voicevox_user_dictionary_path: Some(args.data_dir.join("user_dict.json")),
        english_dictionary_path: args.english_dictionary_path,
    })
    .await
    .context("failed to initialize engine")?;

    server::serve(
        SocketAddr::new(args.host, args.port),
        std::sync::Arc::new(engine),
    )
    .await
}

struct Args {
    data_dir: PathBuf,
    host: IpAddr,
    port: u16,
    cpu_threads: u16,
    max_concurrent_inference: usize,
    frontend_defaults: FrontendDefaults,
    english_dictionary_path: Option<PathBuf>,
}

fn parse_args() -> anyhow::Result<Option<Args>> {
    let mut data_dir = PathBuf::from("data");
    let mut host = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let mut port = 50021;
    let mut cpu_threads = 4;
    let mut max_concurrent_inference = 2;
    let mut frontend_defaults = FrontendDefaults::default();
    let mut english_dictionary_path = None;
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => {
                println!(
                    "Usage: voicevox-engine-lite-http [--data-dir PATH] [--host IP] [--port PORT] [--cpu-threads COUNT] [--max-concurrent-inference COUNT] [--frontend-backend legacy|haqumei] [--legacy-english-mode legacy|off|kana|natural_v1|natural_v2|natural_v3|natural_v4|natural_v5] [--haqumei-english-mode off|kana|natural_v1|natural_v2|natural_v3|natural_v4|natural_v5] [--english-dictionary PATH]"
                );
                return Ok(None);
            }
            "--data-dir" => data_dir = args.next().context("--data-dir requires a path")?.into(),
            "--host" => {
                host = args
                    .next()
                    .context("--host requires an IP address")?
                    .parse()?
            }
            "--port" => port = args.next().context("--port requires a port")?.parse()?,
            "--cpu-threads" => {
                cpu_threads = args
                    .next()
                    .context("--cpu-threads requires a count")?
                    .parse()?;
            }
            "--max-concurrent-inference" => {
                max_concurrent_inference = args
                    .next()
                    .context("--max-concurrent-inference requires a count")?
                    .parse()?;
            }
            "--frontend-backend" => {
                let value = args.next().context("--frontend-backend requires a value")?;
                frontend_defaults.backend = FrontendBackend::parse(&value)
                    .ok_or_else(|| anyhow::anyhow!("invalid frontend backend: {value}"))?;
            }
            "--legacy-english-mode" => {
                let value = args
                    .next()
                    .context("--legacy-english-mode requires a value")?;
                frontend_defaults.legacy_english_mode = EnglishMode::parse(&value)
                    .ok_or_else(|| anyhow::anyhow!("invalid legacy English mode: {value}"))?;
            }
            "--haqumei-english-mode" => {
                let value = args
                    .next()
                    .context("--haqumei-english-mode requires a value")?;
                frontend_defaults.haqumei_english_mode = EnglishMode::parse(&value)
                    .ok_or_else(|| anyhow::anyhow!("invalid Haqumei English mode: {value}"))?;
            }
            "--english-dictionary" => {
                english_dictionary_path = Some(
                    args.next()
                        .context("--english-dictionary requires a path")?
                        .into(),
                );
            }
            _ => bail!("unknown argument: {arg}"),
        }
    }

    Ok(Some(Args {
        data_dir,
        host,
        port,
        cpu_threads,
        max_concurrent_inference,
        frontend_defaults,
        english_dictionary_path,
    }))
}

fn list_voice_models(data_dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let models_dir = data_dir.join("models");
    let mut models = Vec::new();
    for entry in fs::read_dir(&models_dir)
        .with_context(|| format!("failed to read {}", models_dir.display()))?
    {
        let entry = entry.with_context(|| format!("failed to read {}", models_dir.display()))?;
        let path = entry.path();
        let is_vvm = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("vvm"));
        if entry.file_type()?.is_file() && is_vvm {
            models.push(path);
        }
    }
    models.sort();
    if models.is_empty() {
        bail!("no .vvm voice models found in {}", models_dir.display());
    }
    Ok(models)
}
