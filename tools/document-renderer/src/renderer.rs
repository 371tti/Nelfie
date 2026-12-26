use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration as StdDuration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Datelike;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use tar::Archive;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use typst::{
    Library, LibraryExt, World,
    diag::FileError,
    foundations::{Bytes, Datetime, Duration},
    syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot, package::PackageSpec},
    text::{Font, FontBook},
    utils::LazyHash,
};
use typst_layout::PagedDocument;

const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_INPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_EXPRESSION_BYTES: usize = 32 * 1024;
const MAX_OUTPUT_FILE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_TOTAL_BYTES: usize = 18 * 1024 * 1024;
const MAX_CHILD_RESPONSE_BYTES: usize = 48 * 1024 * 1024;
const MAX_WARNINGS: usize = 64;
const MAX_WARNING_BYTES: usize = 64 * 1024;
const MAX_ASSETS: usize = 64;
const MAX_PAGES: usize = 50;
const MAX_PNG_DIMENSION: f32 = 8192.0;
const MAX_PNG_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_PACKAGE_ARCHIVE_BYTES: usize = 25 * 1024 * 1024;
const MAX_PACKAGE_EXPANDED_BYTES: usize = 50 * 1024 * 1024;
const MAX_PACKAGE_FILES: usize = 4096;
const MAX_PACKAGES_PER_RENDER: usize = 16;
const RENDER_DEADLINE: StdDuration = StdDuration::from_secs(120);
const PNG_SCALE: f32 = 2.0;
const CHILD_RESPONSE_MAGIC: &[u8; 4] = b"NDR1";

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobRequest {
    engine: String,
    #[serde(default)]
    source: Option<EncodedFile>,
    #[serde(default)]
    expression: Option<String>,
    #[serde(default)]
    assets: Vec<EncodedFile>,
    #[serde(default)]
    format: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EncodedFile {
    name: String,
    #[serde(default)]
    mime: Option<String>,
    data: String,
}

struct TypstAsset {
    filename: String,
    bytes: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct ChildOutput {
    page_count: usize,
    warnings: Vec<String>,
    preview: EncodedOutputFile,
    files: Vec<EncodedOutputFile>,
}

#[derive(Serialize, Deserialize)]
struct EncodedOutputFile {
    name: String,
    mime: String,
    data: String,
}

pub struct RenderedOutput {
    pub page_count: usize,
    pub warnings: Vec<String>,
    pub preview: RenderedFile,
    pub files: Vec<RenderedFile>,
}

pub struct RenderedFile {
    pub name: String,
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

pub fn is_child_process() -> bool {
    std::env::args_os().any(|argument| argument == "--render-child")
}

pub fn validate_request(request: &JobRequest) -> Result<(), &'static str> {
    match request.engine.as_str() {
        "tex-expression" => {
            let expression = request.expression.as_deref().ok_or("invalid_input")?;
            if expression.trim().is_empty()
                || expression.len() > MAX_EXPRESSION_BYTES
                || request.source.is_some()
                || !request.assets.is_empty()
                || request.format.is_some()
            {
                return Err("invalid_input");
            }
        }
        "typst" => {
            if request.expression.is_some() {
                return Err("invalid_input");
            }
            let format = request.format.as_deref().unwrap_or("pdf");
            if !matches!(format, "pdf" | "png" | "svg") {
                return Err("unsupported_format");
            }
            let _ = decode_typst_input(request)?;
        }
        _ => return Err("unsupported"),
    }
    Ok(())
}

pub async fn render_isolated(
    job_id: &str,
    request: &JobRequest,
    cancel: CancellationToken,
) -> Result<RenderedOutput, &'static str> {
    validate_request(request)?;
    let payload = serde_json::to_vec(request).map_err(|_| "internal")?;
    if payload.len() > MAX_REQUEST_BODY_BYTES {
        return Err("output_limit");
    }
    let executable = std::env::current_exe().map_err(|_| "internal")?;
    let mut command = isolated_command(&executable, job_id);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().map_err(|_| isolation_unavailable_code())?;

    #[cfg(windows)]
    let job = match windows_job::apply(&child) {
        Ok(job) => job,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err("unsupported");
        }
    };

    let stdin = child.stdin.take().ok_or("internal")?;
    let stdout = child.stdout.take().ok_or("internal")?;
    let stderr = child.stderr.take().ok_or("internal")?;
    let write_input = async move {
        let mut stdin = stdin;
        stdin.write_all(&payload).await?;
        drop(stdin);
        Ok::<(), std::io::Error>(())
    };
    let execution = tokio::select! {
        _ = cancel.cancelled() => {
            let _ = stop_isolated_process(&mut child, job_id).await;
            #[cfg(windows)]
            drop(job);
            return Err("cancelled");
        }
        result = timeout(RENDER_DEADLINE, async {
            tokio::try_join!(
                write_input,
                read_limited(stdout, MAX_CHILD_RESPONSE_BYTES),
                drain(stderr),
                child.wait(),
            )
        }) => result,
    };

    let ((), output, _diagnostics, status) = match execution {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => {
            let _ = stop_isolated_process(&mut child, job_id).await;
            #[cfg(windows)]
            drop(job);
            return Err("internal");
        }
        Err(_) => {
            let _ = stop_isolated_process(&mut child, job_id).await;
            #[cfg(windows)]
            drop(job);
            return Err("timeout");
        }
    };
    #[cfg(windows)]
    drop(job);

    if !status.success() {
        return Err("compile_error");
    }
    parse_child_output(output)
}

fn isolation_unavailable_code() -> &'static str {
    if cfg!(any(target_os = "linux", windows)) {
        "internal"
    } else {
        "unsupported"
    }
}

async fn stop_isolated_process(child: &mut Child, job_id: &str) {
    let _ = child.kill().await;
    let _ = child.wait().await;
    #[cfg(target_os = "linux")]
    {
        let unit = format!("nelfie-document-renderer-{job_id}.service");
        let _ = timeout(
            StdDuration::from_secs(3),
            Command::new("systemctl")
                .args(["--user", "stop", &unit])
                .status(),
        )
        .await;
    }
    #[cfg(not(target_os = "linux"))]
    let _ = job_id;
}

async fn read_limited<R: AsyncRead + Unpin>(
    mut reader: R,
    maximum: usize,
) -> std::io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(output);
        }
        if output.len().saturating_add(read) > maximum {
            return Err(std::io::Error::other("child response exceeded limit"));
        }
        output.extend_from_slice(&buffer[..read]);
    }
}

async fn drain<R: AsyncRead + Unpin>(mut reader: R) -> std::io::Result<()> {
    let mut buffer = [0_u8; 4096];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        let _ = read;
    }
}

fn parse_child_output(bytes: Vec<u8>) -> Result<RenderedOutput, &'static str> {
    if bytes.len() < CHILD_RESPONSE_MAGIC.len()
        || !bytes.starts_with(CHILD_RESPONSE_MAGIC)
        || bytes.len() > MAX_CHILD_RESPONSE_BYTES
    {
        return Err("internal");
    }
    let response: ChildOutput =
        serde_json::from_slice(&bytes[CHILD_RESPONSE_MAGIC.len()..]).map_err(|_| "internal")?;
    if response.page_count == 0
        || response.page_count > MAX_PAGES
        || response.files.is_empty()
        || response.files.len() > MAX_PAGES
        || response.warnings.len() > MAX_WARNINGS
        || response.warnings.iter().map(String::len).sum::<usize>() > MAX_WARNING_BYTES
    {
        return Err("internal");
    }

    let preview = decode_output_file(response.preview)?;
    if preview.bytes.is_empty() || preview.bytes.len() > MAX_OUTPUT_FILE_BYTES {
        return Err("output_limit");
    }
    let mut files = Vec::with_capacity(response.files.len());
    let mut total_bytes = 0_usize;
    for file in response.files {
        let file = decode_output_file(file)?;
        if file.bytes.is_empty() || file.bytes.len() > MAX_OUTPUT_FILE_BYTES {
            return Err("output_limit");
        }
        total_bytes = total_bytes.saturating_add(file.bytes.len());
        if total_bytes > MAX_OUTPUT_TOTAL_BYTES {
            return Err("output_limit");
        }
        files.push(file);
    }
    Ok(RenderedOutput {
        page_count: response.page_count,
        warnings: response.warnings,
        preview,
        files,
    })
}

fn decode_output_file(file: EncodedOutputFile) -> Result<RenderedFile, &'static str> {
    let mime = match file.mime.as_str() {
        "application/pdf" => "application/pdf",
        "image/png" => "image/png",
        "image/svg+xml" => "image/svg+xml",
        _ => return Err("internal"),
    };
    let bytes = STANDARD.decode(file.data).map_err(|_| "internal")?;
    Ok(RenderedFile {
        name: file.name,
        mime,
        bytes,
    })
}

pub fn run_child() -> Result<(), Box<dyn std::error::Error>> {
    clear_child_environment();
    let mut input = Vec::new();
    std::io::stdin()
        .take((MAX_REQUEST_BODY_BYTES + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > MAX_REQUEST_BODY_BYTES {
        return Err("render input exceeded limit".into());
    }
    let request: JobRequest = serde_json::from_slice(&input)?;
    validate_request(&request).map_err(|_| "invalid render request")?;
    let output = render_request(request).map_err(|error| {
        eprintln!("document-renderer child failed: {error}");
        error
    })?;
    let response = serde_json::to_vec(&output)?;
    if response.len().saturating_add(CHILD_RESPONSE_MAGIC.len()) > MAX_CHILD_RESPONSE_BYTES {
        return Err("render output exceeded limit".into());
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(CHILD_RESPONSE_MAGIC)?;
    stdout.write_all(&response)?;
    stdout.flush()?;
    Ok(())
}

fn clear_child_environment() {
    let names = std::env::vars_os()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    for name in names {
        let key = name.to_string_lossy();
        if key.eq_ignore_ascii_case("SystemRoot") || key.eq_ignore_ascii_case("WINDIR") {
            continue;
        }
        unsafe { std::env::remove_var(name) };
    }
    unsafe { std::env::set_var("RAYON_NUM_THREADS", "1") };
}

fn render_request(request: JobRequest) -> Result<ChildOutput, String> {
    match request.engine.as_str() {
        "tex-expression" => {
            let expression = request
                .expression
                .as_deref()
                .ok_or_else(|| "LaTeX expression is missing".to_owned())?;
            let png = render_latex_png(expression)?;
            let encoded = encode_output_file("latex.png", "image/png", &png);
            Ok(ChildOutput {
                page_count: 1,
                warnings: Vec::new(),
                preview: encoded,
                files: vec![encode_output_file("latex.png", "image/png", &png)],
            })
        }
        "typst" => render_typst(request),
        _ => Err("unsupported renderer".to_owned()),
    }
}

fn render_typst(request: JobRequest) -> Result<ChildOutput, String> {
    let format = match request.format.as_deref().unwrap_or("pdf") {
        "pdf" => TypstOutputFormat::Pdf,
        "png" => TypstOutputFormat::Png,
        "svg" => TypstOutputFormat::Svg,
        _ => return Err("unsupported output format".to_owned()),
    };
    let (source_filename, source, assets) =
        decode_typst_input(&request).map_err(|code| format!("invalid Typst input ({code})"))?;
    let mut files = HashMap::with_capacity(assets.len() + 1);
    files.insert(source_filename.clone(), source.into_bytes());
    for asset in assets {
        files.insert(asset.filename, asset.bytes);
    }
    let world = InMemoryWorld::new(source_filename, files)?;
    let typst::diag::Warned { output, warnings } = typst::compile::<PagedDocument>(&world);
    let document = output.map_err(|errors| {
        errors
            .iter()
            .take(20)
            .map(|diagnostic| diagnostic.message.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    })?;
    if document.pages().is_empty() || document.pages().len() > MAX_PAGES {
        return Err("Typst page count exceeded limit".to_owned());
    }

    let preview_pdf =
        typst_pdf::pdf(&document, &typst_pdf::PdfOptions::default()).map_err(|errors| {
            errors
                .iter()
                .take(20)
                .map(|diagnostic| diagnostic.message.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })?;
    if preview_pdf.is_empty()
        || preview_pdf.len() > MAX_OUTPUT_FILE_BYTES
        || !preview_pdf.starts_with(b"%PDF-")
    {
        return Err("Typst preview PDF exceeded limit".to_owned());
    }

    let mut output_files = Vec::with_capacity(document.pages().len());
    let mut total_bytes = 0_usize;
    for (index, page) in document.pages().iter().enumerate() {
        let svg = typst_svg::svg(page, &typst_svg::SvgOptions::default());
        let (name, mime, bytes) = match format {
            TypstOutputFormat::Pdf => continue,
            TypstOutputFormat::Png => (
                format!("page-{:03}.png", index + 1),
                "image/png",
                render_svg_to_png(&svg)?,
            ),
            TypstOutputFormat::Svg => (
                format!("page-{:03}.svg", index + 1),
                "image/svg+xml",
                svg.into_bytes(),
            ),
        };
        if bytes.is_empty() || bytes.len() > MAX_OUTPUT_FILE_BYTES {
            return Err("Typst page output exceeded file limit".to_owned());
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_OUTPUT_TOTAL_BYTES {
            return Err("Typst page output exceeded total limit".to_owned());
        }
        output_files.push(encode_output_file(&name, mime, &bytes));
    }
    if format == TypstOutputFormat::Pdf {
        output_files.push(encode_output_file(
            "document.pdf",
            "application/pdf",
            &preview_pdf,
        ));
    }

    Ok(ChildOutput {
        page_count: document.pages().len(),
        warnings: bounded_warnings(
            warnings
                .into_iter()
                .map(|warning| warning.message.to_string()),
        ),
        preview: encode_output_file("preview.pdf", "application/pdf", &preview_pdf),
        files: output_files,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TypstOutputFormat {
    Pdf,
    Png,
    Svg,
}

fn decode_typst_input(
    request: &JobRequest,
) -> Result<(String, String, Vec<TypstAsset>), &'static str> {
    let source = request.source.as_ref().ok_or("invalid_input")?;
    if !is_safe_filename(&source.name)
        || !source.name.to_ascii_lowercase().ends_with(".typ")
        || request.assets.len() > MAX_ASSETS
    {
        return Err("invalid_input");
    }
    let source_bytes = STANDARD.decode(&source.data).map_err(|_| "invalid_input")?;
    if source_bytes.is_empty() || source_bytes.len() > MAX_INPUT_BYTES {
        return Err("output_limit");
    }
    let source_text = String::from_utf8(source_bytes).map_err(|_| "invalid_input")?;
    let mut total = source_text.len();
    let mut names = HashSet::from([source.name.to_ascii_lowercase()]);
    let mut assets = Vec::with_capacity(request.assets.len());
    for asset in &request.assets {
        if !is_safe_filename(&asset.name) || !names.insert(asset.name.to_ascii_lowercase()) {
            return Err("invalid_input");
        }
        let bytes = STANDARD.decode(&asset.data).map_err(|_| "invalid_input")?;
        if bytes.is_empty() {
            return Err("invalid_input");
        }
        total = total.saturating_add(bytes.len());
        if total > MAX_INPUT_BYTES {
            return Err("output_limit");
        }
        assets.push(TypstAsset {
            filename: asset.name.clone(),
            bytes,
        });
    }
    Ok((source.name.clone(), source_text, assets))
}

fn encode_output_file(name: &str, mime: &str, bytes: &[u8]) -> EncodedOutputFile {
    EncodedOutputFile {
        name: name.to_owned(),
        mime: mime.to_owned(),
        data: STANDARD.encode(bytes),
    }
}

fn bounded_warnings(warnings: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut result = Vec::new();
    let mut total = 0_usize;
    for mut warning in warnings.into_iter().take(MAX_WARNINGS) {
        let remaining = MAX_WARNING_BYTES.saturating_sub(total);
        if remaining == 0 {
            break;
        }
        if warning.len() > remaining {
            let mut end = remaining;
            while !warning.is_char_boundary(end) {
                end -= 1;
            }
            warning.truncate(end);
        }
        total += warning.len();
        result.push(warning);
    }
    result
}

fn render_svg_to_png(svg: &str) -> Result<Vec<u8>, String> {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default())
        .map_err(|error| format!("Typst SVG parse failed: {error}"))?;
    let size = tree.size();
    let width = (size.width() * PNG_SCALE).ceil();
    let height = (size.height() * PNG_SCALE).ceil();
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || width > MAX_PNG_DIMENSION
        || height > MAX_PNG_DIMENSION
        || (width as u64).saturating_mul(height as u64) > MAX_PNG_PIXELS
    {
        return Err("Typst PNG page exceeded dimensions".to_owned());
    }
    let width = width as u32;
    let height = height as u32;
    let mut pixmap = resvg::tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| "Typst PNG allocation failed".to_owned())?;
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(PNG_SCALE, PNG_SCALE),
        &mut pixmap.as_mut(),
    );
    pixmap
        .encode_png()
        .map_err(|error| format!("Typst PNG encode failed: {error}"))
}

fn is_safe_filename(filename: &str) -> bool {
    !filename.is_empty()
        && filename != "."
        && filename != ".."
        && !filename
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\' | ':' | '\0'))
}

struct InMemoryWorld {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    main: FileId,
    files: HashMap<String, Bytes>,
    sources: Mutex<HashMap<FileId, Source>>,
    fonts: Vec<Font>,
    packages: Mutex<HashMap<PackageSpec, HashMap<String, Bytes>>>,
    package_http: reqwest::blocking::Client,
}

impl InMemoryWorld {
    fn new(main_filename: String, files: HashMap<String, Vec<u8>>) -> Result<Self, String> {
        let main_path = VirtualPath::new(main_filename.as_str())
            .map_err(|error| format!("Typst main path invalid: {error}"))?;
        let main = FileId::new(RootedPath::new(VirtualRoot::Project, main_path));
        let mut fonts = Vec::new();
        for data in typst_assets::fonts().chain(std::iter::once(
            include_bytes!("../assets/fonts/NotoSansJP.ttf").as_slice(),
        )) {
            fonts.extend(Font::iter(Bytes::new(data.to_vec())));
        }
        for (filename, data) in files.iter().filter(|(name, _)| is_font_file(name)) {
            let found = Font::iter(Bytes::new(data.clone())).collect::<Vec<_>>();
            if found.is_empty() {
                return Err(format!("font file could not be loaded: {filename}"));
            }
            fonts.extend(found);
        }
        let book = FontBook::from_fonts(&fonts);
        let files = files
            .into_iter()
            .map(|(filename, bytes)| (filename, Bytes::new(bytes)))
            .collect();
        let package_http = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(StdDuration::from_secs(30))
            .build()
            .map_err(|error| format!("Typst package client unavailable: {error}"))?;
        Ok(Self {
            library: LazyHash::new(Library::builder().build()),
            book: LazyHash::new(book),
            main,
            files,
            sources: Mutex::new(HashMap::new()),
            fonts,
            packages: Mutex::new(HashMap::new()),
            package_http,
        })
    }

    fn package_file(&self, package: &PackageSpec, path: &str) -> Result<Bytes, FileError> {
        if package.namespace.as_str() != "preview" {
            return Err(file_error("Only @preview packages are permitted."));
        }
        let mut cache = self
            .packages
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !cache.contains_key(package) {
            if cache.len() >= MAX_PACKAGES_PER_RENDER {
                return Err(file_error("Typst package limit exceeded."));
            }
            let files = self.download_package(package).map_err(file_error)?;
            cache.insert(package.clone(), files);
        }
        cache
            .get(package)
            .and_then(|files| files.get(path))
            .cloned()
            .ok_or_else(|| file_error("File does not exist in Typst package."))
    }

    fn download_package(&self, package: &PackageSpec) -> Result<HashMap<String, Bytes>, String> {
        let url = format!(
            "https://packages.typst.org/preview/{}-{}.tar.gz",
            package.name, package.version
        );
        let response = self
            .package_http
            .get(&url)
            .send()
            .map_err(|error| format!("Typst package download failed: {error}"))?;
        if response.url().host_str() != Some("packages.typst.org")
            || response.url().scheme() != "https"
            || response.status().is_redirection()
            || !response.status().is_success()
        {
            return Err("Typst package origin or response was rejected.".to_owned());
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_PACKAGE_ARCHIVE_BYTES as u64)
        {
            return Err("Typst package archive exceeded the size limit.".to_owned());
        }
        let mut archive_bytes = Vec::new();
        response
            .take((MAX_PACKAGE_ARCHIVE_BYTES + 1) as u64)
            .read_to_end(&mut archive_bytes)
            .map_err(|error| format!("Typst package read failed: {error}"))?;
        if archive_bytes.len() > MAX_PACKAGE_ARCHIVE_BYTES {
            return Err("Typst package archive exceeded the size limit.".to_owned());
        }

        let mut archive = Archive::new(GzDecoder::new(archive_bytes.as_slice()));
        let entries = archive
            .entries()
            .map_err(|error| format!("Typst package archive is invalid: {error}"))?;
        let mut files = HashMap::new();
        let mut total_bytes = 0_usize;
        let mut count = 0_usize;
        for entry in entries {
            count += 1;
            if count > MAX_PACKAGE_FILES {
                return Err("Typst package file count exceeded the limit.".to_owned());
            }
            let entry = entry.map_err(|error| format!("Typst package read failed: {error}"))?;
            if !entry.header().entry_type().is_file() {
                continue;
            }
            let path_bytes = entry.path_bytes();
            let path = std::str::from_utf8(&path_bytes)
                .map_err(|_| "Typst package path is not UTF-8".to_owned())?
                .to_owned();
            if !is_safe_package_path(&path) {
                return Err("Typst package contains an unsafe path.".to_owned());
            }
            let size = usize::try_from(entry.size())
                .map_err(|_| "Typst package file size is invalid".to_owned())?;
            total_bytes = total_bytes.saturating_add(size);
            if size > MAX_INPUT_BYTES || total_bytes > MAX_PACKAGE_EXPANDED_BYTES {
                return Err("Typst package expanded size exceeded the limit.".to_owned());
            }
            let mut bytes = Vec::with_capacity(size);
            entry
                .take((MAX_INPUT_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|error| format!("Typst package file read failed: {error}"))?;
            if bytes.len() != size {
                return Err("Typst package file length did not match its header.".to_owned());
            }
            files.insert(path, Bytes::new(bytes));
        }
        Ok(files)
    }
}

impl World for InMemoryWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> Result<Source, FileError> {
        let mut sources = self
            .sources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(source) = sources.get(&id) {
            return Ok(source.clone());
        }
        let bytes = self.file(id)?;
        let text = std::str::from_utf8(bytes.as_slice()).map_err(|_| FileError::InvalidUtf8)?;
        let source = Source::new(id, text.to_owned());
        sources.insert(id, source.clone());
        Ok(source)
    }

    fn file(&self, id: FileId) -> Result<Bytes, FileError> {
        let path = id.vpath().get_without_slash();
        match id.root() {
            VirtualRoot::Project => self
                .files
                .get(path)
                .cloned()
                .ok_or_else(|| FileError::NotFound(PathBuf::from(path))),
            VirtualRoot::Package(package) => self.package_file(package, path),
        }
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.get(index).cloned()
    }

    fn today(&self, offset: Option<Duration>) -> Option<Datetime> {
        let now = chrono::Utc::now();
        let now = match offset {
            Some(offset) => now.checked_add_signed(chrono::Duration::milliseconds(
                (offset.seconds() * 1000.0).round() as i64,
            ))?,
            None => now,
        };
        Datetime::from_ymd(now.year(), now.month() as u8, now.day() as u8)
    }
}

fn render_latex_png(expression: &str) -> Result<Vec<u8>, String> {
    use ratex_layout::{LayoutOptions, layout, to_display_list};
    use ratex_parser::parse;
    use ratex_svg::{SvgOptions, render_to_svg};
    use ratex_types::Color;
    use resvg::{tiny_skia, usvg};

    const KATEX_FONTS: &[&[u8]] = &[
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_AMS-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Caligraphic-Bold.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Caligraphic-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Fraktur-Bold.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Fraktur-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Main-Bold.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Main-BoldItalic.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Main-Italic.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Main-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Math-BoldItalic.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Math-Italic.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_SansSerif-Bold.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_SansSerif-Italic.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_SansSerif-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Script-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Size1-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Size2-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Size3-Regular.ttf"),
        include_bytes!("../assets/fonts/KaTeX_font/KaTeX_Typewriter-Regular.ttf"),
        include_bytes!("../assets/fonts/NotoSerifJP-Regular.ttf"),
    ];
    let ast = parse(expression).map_err(|error| format!("LaTeX parse failed: {error}"))?;
    let options = LayoutOptions::default().with_color(Color::WHITE);
    let svg = render_to_svg(
        &to_display_list(&layout(&ast, &options)),
        &SvgOptions::default(),
    )
    .replace(
        r#"font-family="sans-serif""#,
        r#"font-family="Noto Serif JP, sans-serif""#,
    );
    let fontdb = Arc::new({
        let mut database = usvg::fontdb::Database::new();
        for &bytes in KATEX_FONTS {
            let source: Arc<dyn AsRef<[u8]> + Send + Sync> = Arc::new(StaticFontData(bytes));
            database.load_font_source(usvg::fontdb::Source::Binary(source));
        }
        database.set_sans_serif_family("Noto Serif JP");
        database
    });
    let tree = usvg::Tree::from_str(
        &svg,
        &usvg::Options {
            fontdb,
            ..Default::default()
        },
    )
    .map_err(|error| format!("LaTeX SVG parse failed: {error}"))?;
    let size = tree.size().to_int_size();
    let width = size.width().saturating_mul(2);
    let height = size.height().saturating_mul(2);
    if width == 0
        || height == 0
        || width > MAX_PNG_DIMENSION as u32
        || height > MAX_PNG_DIMENSION as u32
        || u64::from(width).saturating_mul(u64::from(height)) > MAX_PNG_PIXELS
    {
        return Err("LaTeX image dimensions exceeded limit".to_owned());
    }
    let mut pixmap = tiny_skia::Pixmap::new(width, height)
        .ok_or_else(|| "LaTeX image allocation failed".to_owned())?;
    pixmap.fill(tiny_skia::Color::BLACK);
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(2.0, 2.0),
        &mut pixmap.as_mut(),
    );
    let png = pixmap
        .encode_png()
        .map_err(|error| format!("LaTeX PNG encode failed: {error}"))?;
    if png.is_empty() || png.len() > MAX_OUTPUT_FILE_BYTES {
        return Err("LaTeX output exceeded limit".to_owned());
    }
    Ok(png)
}

struct StaticFontData(&'static [u8]);

impl AsRef<[u8]> for StaticFontData {
    fn as_ref(&self) -> &[u8] {
        self.0
    }
}

fn file_error(message: impl Into<String>) -> FileError {
    FileError::Other(Some(message.into().into()))
}

fn is_font_file(filename: &str) -> bool {
    matches!(
        filename
            .rsplit_once('.')
            .map(|(_, extension)| extension.to_ascii_lowercase())
            .as_deref(),
        Some("ttf" | "otf" | "ttc" | "otc")
    )
}

fn is_safe_package_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path
            .chars()
            .any(|character| matches!(character, '\\' | ':' | '\0'))
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

#[cfg(target_os = "linux")]
fn isolated_command(executable: &std::path::Path, job_id: &str) -> Command {
    let mut command = Command::new("systemd-run");
    let unit = format!("nelfie-document-renderer-{job_id}.service");
    command.args([
        "--user",
        "--quiet",
        "--wait",
        "--pipe",
        "--collect",
        "--service-type=exec",
        "--setenv=RAYON_NUM_THREADS=1",
        "--unit",
        &unit,
        "--property=CPUQuota=100%",
        "--property=MemoryMax=1G",
        "--property=MemorySwapMax=0",
        "--property=RuntimeMaxSec=120s",
        "--property=TasksMax=8",
        "--property=KillMode=control-group",
        "--property=NoNewPrivileges=yes",
        "--property=PrivateTmp=yes",
        "--property=PrivateDevices=yes",
        "--property=ProtectSystem=strict",
        "--property=ProtectHome=read-only",
        "--property=RestrictAddressFamilies=AF_INET AF_INET6",
        "--",
        "/usr/bin/env",
        "-i",
        "RAYON_NUM_THREADS=1",
    ]);
    command.arg(executable).arg("--render-child");
    command
}

#[cfg(windows)]
fn isolated_command(executable: &std::path::Path, _job_id: &str) -> Command {
    let mut command = Command::new(executable);
    command
        .arg("--render-child")
        .env_clear()
        .env("RAYON_NUM_THREADS", "1");
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    if let Some(windir) = std::env::var_os("WINDIR") {
        command.env("WINDIR", windir);
    }
    command
}

#[cfg(not(any(target_os = "linux", windows)))]
fn isolated_command(_executable: &std::path::Path, _job_id: &str) -> Command {
    Command::new("document-renderer-isolation-not-supported")
}

#[cfg(windows)]
mod windows_job {
    use std::{io, mem::size_of};

    use tokio::process::Child;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        System::{
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_CPU_RATE_CONTROL_ENABLE,
                JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP, JOB_OBJECT_LIMIT_JOB_MEMORY,
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
                JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
                JobObjectCpuRateControlInformation, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            },
            Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE},
        },
    };

    pub struct JobGuard(usize);

    impl Drop for JobGuard {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0 as HANDLE) };
        }
    }

    pub fn apply(child: &Child) -> io::Result<JobGuard> {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let guard = JobGuard(job as usize);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY
            | JOB_OBJECT_LIMIT_JOB_MEMORY;
        limits.ProcessMemoryLimit = 1024 * 1024 * 1024;
        limits.JobMemoryLimit = 1024 * 1024 * 1024;
        let limits_set = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if limits_set == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut cpu = JOBOBJECT_CPU_RATE_CONTROL_INFORMATION::default();
        cpu.ControlFlags =
            JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
        cpu.Anonymous.CpuRate = 10_000;
        let cpu_set = unsafe {
            SetInformationJobObject(
                job,
                JobObjectCpuRateControlInformation,
                &cpu as *const _ as *const _,
                size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
            )
        };
        if cpu_set == 0 {
            return Err(io::Error::last_os_error());
        }
        let process_id = child
            .id()
            .ok_or_else(|| io::Error::other("renderer process ID is unavailable"))?;
        let process = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, process_id) };
        if process.is_null() {
            return Err(io::Error::last_os_error());
        }
        let assigned = unsafe { AssignProcessToJobObject(job, process) };
        unsafe { CloseHandle(process) };
        if assigned == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(guard)
    }
}
