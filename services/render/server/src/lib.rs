mod worker;
pub use nelfie_document::Document;

use anyhow::{Context, Result};
use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use clap::Parser;
use serde::Deserialize;
use std::{
    fs,
    io::{ErrorKind, Write},
    net::IpAddr,
    num::NonZeroU16,
    path::PathBuf,
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, runtime, sync::Semaphore, time::timeout};

#[derive(Clone, Copy)]
pub enum Service {
    Typst,
    Tex,
}

#[derive(Parser)]
struct Args {
    /// Path to the TOML settings file. Created if absent.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Load or create settings and exit.
    #[arg(long)]
    init: bool,
    /// IP address to listen on.
    #[arg(long)]
    host: Option<IpAddr>,
    /// TCP port to listen on.
    #[arg(long)]
    port: Option<u16>,
    /// Maximum number of simultaneous render requests.
    #[arg(long)]
    max_concurrent: Option<NonZeroU16>,
    #[arg(long, hide = true)]
    worker: Option<worker::Format>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    host: IpAddr,
    port: u16,
    max_concurrent: NonZeroU16,
}

impl Args {
    fn settings(&self, service: &Service) -> Result<Settings> {
        let (default, port) = match service {
            Service::Typst => ("config/typst.toml", 50022),
            Service::Tex => ("config/tex.toml", 50023),
        };
        let path = self.config.as_deref().unwrap_or_else(|| default.as_ref());
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let template = format!(
                    r#"# Listen on loopback by default. Use a private IP for a trusted LAN.
host = "127.0.0.1"
# TCP port for HTTP requests.
port = {port}
# Maximum number of concurrent renders. Each runs in a separate process.
max_concurrent = 2
"#
                );
                let dir = path.parent().context("Expected a settings file path")?;
                fs::create_dir_all(dir)?;
                let mut file = tempfile::NamedTempFile::new_in(dir)?;
                file.write_all(template.as_bytes())?;
                file.persist_noclobber(path)?;
                eprintln!("Created {}", path.display());
                template
            }
            Err(e) => return Err(e).with_context(|| format!("Cannot read {}", path.display())),
        };
        let settings: Settings = toml::from_str(&text)
            .with_context(|| format!("Invalid settings in {}", path.display()))?;
        Ok(Settings {
            host: self.host.unwrap_or(settings.host),
            port: self.port.unwrap_or(settings.port),
            max_concurrent: self.max_concurrent.unwrap_or(settings.max_concurrent),
        })
    }
}

type Renderer = fn(&Document, bool) -> Result<Vec<u8>, String>;

pub fn run(service: Service, render: Renderer) -> Result<ExitCode> {
    let args = Args::parse();
    if let Some(format) = args.worker {
        return worker::run(render, format);
    }
    let settings = args.settings(&service)?;
    if !args.init {
        runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(serve(service, settings))?;
    }
    Ok(ExitCode::SUCCESS)
}

async fn serve(service: Service, settings: Settings) -> Result<()> {
    let mut app = Router::new()
        .route("/health", get(|| async { "ok" }))
        .route(
            "/render",
            post(move |slots, req| render(slots, req, service, worker::Format::Png)),
        );
    if matches!(service, Service::Typst) {
        app = app.route(
            "/pdf",
            post(move |slots, req| render(slots, req, service, worker::Format::Pdf)),
        );
    }
    let slots = Arc::new(Semaphore::new(settings.max_concurrent.get().into()));
    let listener = TcpListener::bind((settings.host, settings.port)).await?;
    eprintln!("Listening on http://{}", listener.local_addr()?);
    axum::serve(listener, app.with_state(slots)).await?;
    Ok(())
}

const BODY_LIMIT: usize = 64 * 1024;

async fn source(req: Request, service: Service) -> Result<Document, StatusCode> {
    let headers = req.headers();
    let mime = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next());
    let (expected, limit) = match service {
        Service::Typst => (nelfie_document::MIME, nelfie_document::BODY_LIMIT),
        Service::Tex => ("application/json", BODY_LIMIT),
    };
    if !mime.is_some_and(|s| s.trim().eq_ignore_ascii_case(expected)) {
        return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let mut lengths = headers.get_all(header::CONTENT_LENGTH).iter();
    let length: usize = lengths
        .next()
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if length == 0 || lengths.next().is_some() || headers.contains_key(header::TRANSFER_ENCODING) {
        return Err(StatusCode::BAD_REQUEST);
    }
    if length > limit {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let bytes = timeout(Duration::from_secs(5), to_bytes(req.into_body(), limit))
        .await
        .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if matches!(service, Service::Typst) {
        return Document::decode(&bytes).map_err(|_| StatusCode::BAD_REQUEST);
    }
    let document: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    let source = document
        .get("source")
        .and_then(|s| s.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or(StatusCode::BAD_REQUEST)?;
    if source.chars().count() > 6000 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    Ok(Document {
        source: source.to_owned(),
        files: vec![],
    })
}

async fn render(
    State(slots): State<Arc<Semaphore>>,
    req: Request,
    service: Service,
    format: worker::Format,
) -> Result<Response, StatusCode> {
    let _slot = slots
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let source = source(req, service).await?;
    let output = timeout(Duration::from_secs(18), worker::execute(&source, format))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|e| {
            eprintln!("Worker failed: {e}");
            StatusCode::INTERNAL_SERVER_ERROR
        })??;
    let mime = match format {
        worker::Format::Png => "image/png",
        worker::Format::Pdf => "application/pdf",
    };
    Ok(([(header::CONTENT_TYPE, mime)], output).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;

    #[test]
    fn input_limits_count_json_bytes_and_source_characters_separately() {
        let rt = runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let parse = |text: &str| {
            let body = serde_json::json!({"source": text}).to_string();
            let req = Request::builder()
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .header(header::CONTENT_LENGTH, body.len())
                .body(Body::from(body))
                .unwrap();
            rt.block_on(source(req, Service::Tex)).map(|d| d.source)
        };
        let japanese = "あ".repeat(6000);
        assert_eq!(parse(&japanese), Ok(japanese.clone()));
        assert_eq!(
            parse(&(japanese + "い")),
            Err(StatusCode::PAYLOAD_TOO_LARGE)
        );
        assert_eq!(
            parse(&" ".repeat(BODY_LIMIT)),
            Err(StatusCode::PAYLOAD_TOO_LARGE)
        );
        assert_eq!(parse(" \t\n"), Err(StatusCode::BAD_REQUEST));
    }
}
