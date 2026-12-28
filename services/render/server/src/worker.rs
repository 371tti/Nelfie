use super::{Document, Renderer};
use anyhow::{Result, bail};
use axum::http::StatusCode;
use rustix::process::{Resource, Rlimit, setrlimit};
use std::{
    env,
    io::{self, Read, Write},
    process::{ExitCode, Stdio},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};

#[derive(Clone, Copy, clap::ValueEnum)]
pub(super) enum Format {
    Png,
    Pdf,
}

const OUTPUT_LIMIT: u64 = 16 * 1024 * 1024;
const INVALID: u8 = 2;
const MULTIPLE_PAGES: u8 = 3;

pub(super) fn run(render: Renderer, format: Format) -> Result<ExitCode> {
    for (resource, limit) in [
        (Resource::Cpu, 12),
        (Resource::As, 1024 * 1024 * 1024),
        (Resource::Fsize, OUTPUT_LIMIT),
        (Resource::Core, 0),
    ] {
        setrlimit(
            resource,
            Rlimit {
                current: Some(limit),
                maximum: Some(limit),
            },
        )?;
    }
    let mut bytes = Vec::new();
    io::stdin()
        .take(nelfie_document::BODY_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    let source = Document::decode(&bytes).map_err(anyhow::Error::msg)?;
    match render(&source, matches!(format, Format::Pdf)) {
        Ok(bytes) => {
            io::stdout().write_all(&bytes)?;
            Ok(ExitCode::SUCCESS)
        }
        Err(e) if e == "multiple-pages" => Ok(ExitCode::from(MULTIPLE_PAGES)),
        Err(_) => Ok(ExitCode::from(INVALID)),
    }
}

pub(super) async fn execute(
    source: &Document,
    format: Format,
) -> Result<Result<Vec<u8>, StatusCode>> {
    let work = tempfile::tempdir()?;
    let mut child = Command::new(env::current_exe()?)
        .arg("--worker")
        .arg(match format {
            Format::Png => "png",
            Format::Pdf => "pdf",
        })
        .env_clear()
        .env("HOME", work.path())
        .env("RAYON_NUM_THREADS", "1")
        .current_dir(work.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&source.encode().map_err(anyhow::Error::msg)?)
        .await?;
    let mut output = Vec::new();
    child
        .stdout
        .take()
        .unwrap()
        .take(OUTPUT_LIMIT)
        .read_to_end(&mut output)
        .await?;
    if output.len() as u64 == OUTPUT_LIMIT {
        return Ok(Err(StatusCode::PAYLOAD_TOO_LARGE));
    }
    let status = child.wait().await?;
    match status.code() {
        Some(0) => Ok(Ok(output)),
        Some(n) if n == i32::from(INVALID) => Ok(Err(StatusCode::UNPROCESSABLE_ENTITY)),
        Some(n) if n == i32::from(MULTIPLE_PAGES) => Ok(Err(StatusCode::CONFLICT)),
        _ => bail!("worker exited with {status}"),
    }
}
