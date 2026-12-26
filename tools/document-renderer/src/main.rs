mod renderer;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bytes::Bytes as SharedBytes;
use renderer::{JobRequest, RenderedOutput};
use serde::Serialize;
use std::{
    collections::HashMap,
    env,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Mutex, Semaphore},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

const DEFAULT_BIND: &str = "127.0.0.1:50022";
const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_RETAINED_JOBS: usize = 4;
const JOB_TTL: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
struct AppState(Arc<Inner>);

struct Inner {
    jobs: Mutex<HashMap<String, Job>>,
    render_slot: Arc<Semaphore>,
}

struct Job {
    status: JobStatus,
    completed_at: Option<Instant>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
    page_count: Option<usize>,
    warnings: Vec<String>,
    preview: Option<OutputFile>,
    files: Vec<OutputFile>,
    error_code: Option<&'static str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

impl JobStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

struct OutputFile {
    name: String,
    mime: &'static str,
    bytes: SharedBytes,
}

#[derive(Serialize)]
struct AcceptedJob {
    job_id: String,
}

#[derive(Serialize)]
struct PublicJobState {
    status: &'static str,
    page_count: Option<usize>,
    warnings: Vec<String>,
    preview: Option<PreviewMetadata>,
    files: Vec<FileMetadata>,
    error_code: Option<&'static str>,
}

#[derive(Serialize)]
struct PreviewMetadata {
    mime: &'static str,
    length: u64,
}

#[derive(Serialize)]
struct FileMetadata {
    index: u16,
    name: String,
    mime: &'static str,
    length: u64,
}

#[derive(Serialize)]
struct ErrorResponse {
    error: &'static str,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if renderer::is_child_process() {
        renderer::run_child()?;
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(serve())?;
    Ok(())
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let address: SocketAddr = env::var("NELFIE_RENDERER_BIND")
        .unwrap_or_else(|_| DEFAULT_BIND.to_owned())
        .parse()?;
    if !address.ip().is_loopback() {
        return Err("NELFIE_RENDERER_BIND must use a loopback address".into());
    }

    let listener = TcpListener::bind(address).await?;
    let state = AppState(Arc::new(Inner {
        jobs: Mutex::new(HashMap::new()),
        render_slot: Arc::new(Semaphore::new(1)),
    }));
    let reaper_state = state.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            reap_jobs(&reaper_state).await;
        }
    });
    let app = Router::new()
        .route("/v1/jobs", post(create_job))
        .route("/v1/jobs/{id}", get(read_job).delete(remove_job))
        .route("/v1/jobs/{id}/preview", get(read_preview))
        .route("/v1/jobs/{id}/files/{index}", get(read_file))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BODY_BYTES))
        .with_state(state.clone());

    eprintln!("document renderer listening on {}", listener.local_addr()?);
    let shutdown_state = state.clone();
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    cancel_all_jobs(&shutdown_state).await;
    serve_result?;
    Ok(())
}

async fn create_job(State(state): State<AppState>, body: Bytes) -> Response {
    if body.len() > MAX_REQUEST_BODY_BYTES {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "request_too_large");
    }
    let request: JobRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid_input"),
    };
    if let Err(code) = renderer::validate_request(&request) {
        let status = if code == "unsupported" {
            StatusCode::UNPROCESSABLE_ENTITY
        } else if code == "output_limit" {
            StatusCode::PAYLOAD_TOO_LARGE
        } else {
            StatusCode::BAD_REQUEST
        };
        return error_response(status, code);
    }

    let id = match new_job_id() {
        Ok(id) => id,
        Err(()) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal"),
    };
    let mut jobs = state.0.jobs.lock().await;
    reap_expired(&mut jobs);
    if jobs.len() >= MAX_RETAINED_JOBS {
        return error_response(StatusCode::TOO_MANY_REQUESTS, "queue_full");
    }

    let child_state = state.clone();
    let child_id = id.clone();
    let cancel = CancellationToken::new();
    let child_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        run_job(child_state, child_id, request, child_cancel).await;
    });
    jobs.insert(
        id.clone(),
        Job {
            status: JobStatus::Queued,
            completed_at: None,
            cancel,
            task: Some(task),
            page_count: None,
            warnings: Vec::new(),
            preview: None,
            files: Vec::new(),
            error_code: None,
        },
    );
    (StatusCode::ACCEPTED, axum::Json(AcceptedJob { job_id: id })).into_response()
}

async fn run_job(state: AppState, id: String, request: JobRequest, cancel: CancellationToken) {
    let permit = tokio::select! {
        _ = cancel.cancelled() => return,
        permit = Arc::clone(&state.0.render_slot).acquire_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => {
                finish_failed(&state, &id, "internal").await;
                return;
            }
        }
    };
    {
        let mut jobs = state.0.jobs.lock().await;
        let Some(job) = jobs.get_mut(&id) else {
            return;
        };
        job.status = JobStatus::Running;
    }

    let result = renderer::render_isolated(&id, &request, cancel).await;
    drop(permit);
    match result {
        Ok(output) => finish_completed(&state, &id, output).await,
        Err(code) => finish_failed(&state, &id, code).await,
    }
}

async fn finish_completed(state: &AppState, id: &str, output: RenderedOutput) {
    let mut jobs = state.0.jobs.lock().await;
    let Some(job) = jobs.get_mut(id) else {
        return;
    };
    job.status = JobStatus::Completed;
    job.completed_at = Some(Instant::now());
    job.page_count = Some(output.page_count);
    job.warnings = output.warnings;
    job.preview = Some(OutputFile {
        name: output.preview.name,
        mime: output.preview.mime,
        bytes: SharedBytes::from(output.preview.bytes),
    });
    job.files = output
        .files
        .into_iter()
        .map(|file| OutputFile {
            name: file.name,
            mime: file.mime,
            bytes: SharedBytes::from(file.bytes),
        })
        .collect();
}

async fn finish_failed(state: &AppState, id: &str, code: &'static str) {
    let mut jobs = state.0.jobs.lock().await;
    if let Some(job) = jobs.get_mut(id) {
        job.status = JobStatus::Failed;
        job.completed_at = Some(Instant::now());
        job.error_code = Some(code);
    }
}

async fn read_job(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let mut jobs = state.0.jobs.lock().await;
    reap_expired(&mut jobs);
    match jobs.get(&id) {
        Some(job) => axum::Json(public_state(job)).into_response(),
        None => error_response(StatusCode::NOT_FOUND, "not_found"),
    }
}

async fn read_preview(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let mut jobs = state.0.jobs.lock().await;
    reap_expired(&mut jobs);
    let Some(job) = jobs.get(&id) else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    if job.status != JobStatus::Completed {
        return error_response(StatusCode::CONFLICT, "not_ready");
    }
    let Some(preview) = &job.preview else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    binary_response(preview.mime, preview.bytes.clone())
}

async fn read_file(
    State(state): State<AppState>,
    Path((id, index)): Path<(String, usize)>,
) -> Response {
    let mut jobs = state.0.jobs.lock().await;
    reap_expired(&mut jobs);
    let Some(job) = jobs.get(&id) else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    if job.status != JobStatus::Completed {
        return error_response(StatusCode::CONFLICT, "not_ready");
    }
    let Some(file) = job.files.get(index) else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    binary_response(file.mime, file.bytes.clone())
}

async fn remove_job(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let job = {
        let mut jobs = state.0.jobs.lock().await;
        reap_expired(&mut jobs);
        jobs.remove(&id)
    };
    let Some(job) = job else {
        return error_response(StatusCode::NOT_FOUND, "not_found");
    };
    job.cancel.cancel();
    if let Some(mut task) = job.task {
        if tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

fn public_state(job: &Job) -> PublicJobState {
    PublicJobState {
        status: job.status.as_str(),
        page_count: job.page_count,
        warnings: job.warnings.clone(),
        preview: job.preview.as_ref().map(|preview| PreviewMetadata {
            mime: preview.mime,
            length: preview.bytes.len() as u64,
        }),
        files: job
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| FileMetadata {
                index: index as u16,
                name: file.name.clone(),
                mime: file.mime,
                length: file.bytes.len() as u64,
            })
            .collect(),
        error_code: job.error_code,
    }
}

fn binary_response(mime: &'static str, bytes: SharedBytes) -> Response {
    let mut response = bytes.into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    response
}

fn error_response(status: StatusCode, code: &'static str) -> Response {
    (status, axum::Json(ErrorResponse { error: code })).into_response()
}

fn reap_expired(jobs: &mut HashMap<String, Job>) {
    let now = Instant::now();
    jobs.retain(|_, job| {
        let expired = job
            .completed_at
            .is_some_and(|completed_at| now.duration_since(completed_at) >= JOB_TTL);
        !expired
    });
}

async fn reap_jobs(state: &AppState) {
    let mut jobs = state.0.jobs.lock().await;
    reap_expired(&mut jobs);
}

async fn cancel_all_jobs(state: &AppState) {
    let tasks = {
        let mut jobs = state.0.jobs.lock().await;
        jobs.drain()
            .filter_map(|(_, job)| {
                job.cancel.cancel();
                job.task
            })
            .collect::<Vec<_>>()
    };
    for mut task in tasks {
        if tokio::time::timeout(Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
        }
    }
}

fn new_job_id() -> Result<String, ()> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| ())?;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut id, "{byte:02x}").map_err(|_| ())?;
    }
    Ok(id)
}
