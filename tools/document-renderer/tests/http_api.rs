use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

const PDF_SIGNATURE: &[u8] = b"%PDF-";
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_renders_and_serves_all_formats_and_keeps_failures_unpublished() {
    let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);

    let mut worker = Command::new(env!("CARGO_BIN_EXE_nelfie-document-renderer"))
        .env("NELFIE_RENDERER_BIND", address.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let base = format!("http://{address}");
    let client = reqwest::Client::new();

    let ready_until = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(response) = client
            .get(format!("{base}/v1/jobs/00000000000000000000000000000000"))
            .send()
            .await
            && response.status() == reqwest::StatusCode::NOT_FOUND
        {
            break;
        }
        assert!(
            Instant::now() < ready_until,
            "renderer worker did not start"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let result = run_render_cases(&client, &base).await;
    let _ = worker.kill();
    let _ = worker.wait();
    result.unwrap();
}

async fn run_render_cases(client: &reqwest::Client, base: &str) -> Result<(), String> {
    let source = "#set page(width: 120pt, height: 120pt, margin: 8pt)\n#read(\"caption.txt\")\n#pagebreak()\n#read(\"caption.txt\")";
    let asset = STANDARD.encode(b"attached asset was read");
    for (format, expected_mime, expected_count) in [
        ("pdf", "application/pdf", 1),
        ("png", "image/png", 2),
        ("svg", "image/svg+xml", 2),
    ] {
        let job_id = submit(
            client,
            base,
            json!({
                "engine": "typst",
                "source": {
                    "name": "main.typ",
                    "mime": "text/plain",
                    "data": STANDARD.encode(source.as_bytes())
                },
                "assets": [{
                    "name": "caption.txt",
                    "mime": "text/plain",
                    "data": asset.clone()
                }],
                "format": format
            }),
        )
        .await?;
        let state = wait_for_terminal(client, base, &job_id).await?;
        if state["status"] != "completed"
            || state["page_count"] != 2
            || state["preview"]["mime"] != "application/pdf"
            || state["files"].as_array().map(Vec::len) != Some(expected_count)
        {
            return Err(format!("unexpected Typst {format} state: {state}"));
        }
        let preview = client
            .get(format!("{base}/v1/jobs/{job_id}/preview"))
            .send()
            .await
            .map_err(|error| error.to_string())?
            .bytes()
            .await
            .map_err(|error| error.to_string())?;
        if !preview.starts_with(PDF_SIGNATURE)
            || preview.len() as u64 != state["preview"]["length"].as_u64().unwrap_or_default()
        {
            return Err(format!("invalid Typst {format} preview"));
        }
        for (index, metadata) in state["files"].as_array().unwrap().iter().enumerate() {
            if metadata["mime"] != expected_mime {
                return Err(format!("unexpected MIME in Typst {format} output"));
            }
            let response = client
                .get(format!("{base}/v1/jobs/{job_id}/files/{index}"))
                .send()
                .await
                .map_err(|error| error.to_string())?;
            let mime = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let bytes = response.bytes().await.map_err(|error| error.to_string())?;
            if mime != expected_mime
                || bytes.len() as u64 != metadata["length"].as_u64().unwrap_or_default()
                || !valid_signature(expected_mime, &bytes)
            {
                return Err(format!("invalid Typst {format} output file {index}"));
            }
        }
        let response = client
            .delete(format!("{base}/v1/jobs/{job_id}"))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if response.status() != reqwest::StatusCode::NO_CONTENT {
            return Err(format!("Typst {format} job was not deleted"));
        }
        let missing = client
            .get(format!("{base}/v1/jobs/{job_id}"))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if missing.status() != reqwest::StatusCode::NOT_FOUND {
            return Err(format!("deleted Typst {format} job remained available"));
        }
    }

    let too_large = client
        .post(format!("{base}/v1/jobs"))
        .json(&json!({
            "engine": "typst",
            "source": {
                "name": "too-large.typ",
                "mime": "text/plain",
                "data": STANDARD.encode(vec![b'x'; 10 * 1024 * 1024 + 1])
            },
            "assets": [],
            "format": "pdf"
        }))
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if too_large.status() != reqwest::StatusCode::PAYLOAD_TOO_LARGE {
        return Err(format!("input limit returned {}", too_large.status()));
    }

    let latex_id = submit(
        client,
        base,
        json!({
            "engine": "tex-expression",
            "expression": "x^2 + y^2 = z^2"
        }),
    )
    .await?;
    let latex = wait_for_terminal(client, base, &latex_id).await?;
    if latex["status"] != "completed"
        || latex["page_count"] != 1
        || latex["preview"]["mime"] != "image/png"
        || latex["files"][0]["mime"] != "image/png"
    {
        return Err(format!("unexpected LaTeX state: {latex}"));
    }
    let latex_png = client
        .get(format!("{base}/v1/jobs/{latex_id}/files/0"))
        .send()
        .await
        .map_err(|error| error.to_string())?
        .bytes()
        .await
        .map_err(|error| error.to_string())?;
    if !latex_png.starts_with(PNG_SIGNATURE) {
        return Err("LaTeX renderer did not return a PNG".to_owned());
    }

    let failed_id = submit(
        client,
        base,
        json!({
            "engine": "typst",
            "source": {
                "name": "broken.typ",
                "mime": "text/plain",
                "data": STANDARD.encode(b"#let =")
            },
            "assets": [],
            "format": "pdf"
        }),
    )
    .await?;
    let failed = wait_for_terminal(client, base, &failed_id).await?;
    if failed["status"] != "failed"
        || failed["error_code"] != "compile_error"
        || failed["preview"].as_object().is_some()
        || failed["files"].as_array().map(Vec::len) != Some(0)
    {
        return Err(format!("failed render exposed output: {failed}"));
    }
    let _ = client
        .delete(format!("{base}/v1/jobs/{latex_id}"))
        .send()
        .await;
    let _ = client
        .delete(format!("{base}/v1/jobs/{failed_id}"))
        .send()
        .await;
    Ok(())
}

async fn submit(client: &reqwest::Client, base: &str, request: Value) -> Result<String, String> {
    let response = client
        .post(format!("{base}/v1/jobs"))
        .json(&request)
        .send()
        .await
        .map_err(|error| error.to_string())?;
    if response.status() != reqwest::StatusCode::ACCEPTED {
        return Err(format!("renderer rejected job: {}", response.status()));
    }
    response
        .json::<Value>()
        .await
        .map_err(|error| error.to_string())?["job_id"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| "renderer did not return a job ID".to_owned())
}

async fn wait_for_terminal(
    client: &reqwest::Client,
    base: &str,
    job_id: &str,
) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_secs(125);
    loop {
        let response = client
            .get(format!("{base}/v1/jobs/{job_id}"))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        let state = response
            .json::<Value>()
            .await
            .map_err(|error| error.to_string())?;
        if matches!(state["status"].as_str(), Some("completed" | "failed")) {
            return Ok(state);
        }
        if Instant::now() >= deadline {
            return Err(format!("renderer timed out: {state}"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn valid_signature(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "application/pdf" => bytes.starts_with(PDF_SIGNATURE),
        "image/png" => bytes.starts_with(PNG_SIGNATURE),
        "image/svg+xml" => String::from_utf8_lossy(bytes).contains("<svg"),
        _ => false,
    }
}
