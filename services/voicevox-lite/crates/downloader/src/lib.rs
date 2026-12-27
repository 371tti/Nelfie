#[cfg(all(target_os = "linux", target_env = "musl"))]
compile_error!(
    "Linux musl is unsupported by VOICEVOX CORE load-onnxruntime; use a GNU/glibc target"
);

use std::{
    env, fs,
    fs::OpenOptions,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use reqwest::blocking::Client;

pub const ONNXRUNTIME_VERSION: &str = "1.23.2";
pub const ONNXRUNTIME_TERMS: &str = "# VOICEVOX ONNX Runtime 利用規約

## 許諾内容
1. 商用・非商用問わず利用することができます
2. アプリケーションに組み込んで再配布することができます
3. 作成された音声を利用する際は、各音声ライブラリの規約に従ってください
4. 作成された音声の利用を他者に許諾する際は、当該他者に対し本許諾内容の 3 及び 4 の遵守を義務付けてください

## 禁止事項
- 逆コンパイル・リバースエンジニアリング及びこれらの方法の公開すること
- 製作者または第三者に不利益をもたらす行為
- 公序良俗に反する行為

## 免責事項
本ソフトウェアにより生じた損害・不利益について、製作者は一切の責任を負いません。

## その他
ご利用の際は VOICEVOX を利用したことがわかるクレジット表記が必要です。";

/// Downloads and installs the ONNX Runtime build for the current platform when it is missing.
pub fn ensure_runtime(data_dir: &Path) -> Result<()> {
    let (runtime_archive, runtime_library) = runtime_asset()?;
    let runtime_dir = data_dir.join("onnxruntime");
    if runtime_dir.join("lib").join(runtime_library).is_file() {
        return Ok(());
    }

    let terms_accepted = has_accepted_runtime_terms(data_dir);
    if !terms_accepted {
        println!("{ONNXRUNTIME_TERMS}\n");
        eprint!("上記の利用条件に同意して ONNX Runtime を取得しますか？ [y/N] ");
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            bail!("ONNX Runtime の利用条件への同意が確認できませんでした");
        }
    }

    let data_dir = data_dir.canonicalize().or_else(|_| {
        fs::create_dir_all(data_dir)?;
        data_dir.canonicalize()
    })?;
    let terms_path = data_dir.join("onnxruntime/TERMS.txt");
    let stage = data_dir.join(format!(".download-runtime-{}", std::process::id()));
    fs::create_dir(&stage).context("ONNX Runtime 用の一時ディレクトリを作成できません")?;

    let result = (|| {
        let archive = stage.join("onnxruntime.tgz");
        println!("ONNX Runtime が見つからないため取得します: {runtime_archive}");
        download(
            &Client::builder()
                .user_agent("VOICEVOX_ENGINE_LITE")
                .build()?,
            &format!(
                "https://github.com/VOICEVOX/onnxruntime-builder/releases/download/voicevox_onnxruntime-{ONNXRUNTIME_VERSION}/{runtime_archive}"
            ),
            &archive,
        )?;
        extract(&archive, &stage.join("onnxruntime"), true)?;
        fs::write(stage.join("onnxruntime-TERMS.txt"), ONNXRUNTIME_TERMS)?;

        install_tree(&stage.join("onnxruntime"), &data_dir.join("onnxruntime"))?;
        if terms_path.is_file() {
            install_file(&stage.join("onnxruntime-TERMS.txt"), &terms_path)?;
        } else {
            fs::write(&terms_path, ONNXRUNTIME_TERMS)?;
        }

        if !data_dir
            .join("onnxruntime/lib")
            .join(runtime_library)
            .is_file()
        {
            bail!("ONNX Runtime を配置できません: {}", runtime_library);
        }
        record_runtime_terms_acceptance(&data_dir)?;
        println!("ONNX Runtime を {} に配置しました", data_dir.display());
        Ok(())
    })();

    let cleanup = fs::remove_dir_all(&stage);
    match result {
        Err(error) => Err(error),
        Ok(()) => {
            cleanup.context("ONNX Runtime の一時ファイルを削除できません")?;
            Ok(())
        }
    }
}

pub fn has_accepted_runtime_terms(data_dir: &Path) -> bool {
    let marker = runtime_terms_acceptance_marker(data_dir);
    fs::read_to_string(marker).is_ok_and(|terms| terms == ONNXRUNTIME_TERMS)
}

pub fn record_runtime_terms_acceptance(data_dir: &Path) -> Result<()> {
    let marker = runtime_terms_acceptance_marker(data_dir);
    fs::create_dir_all(marker.parent().unwrap())?;
    fs::write(marker, ONNXRUNTIME_TERMS)?;
    Ok(())
}

fn runtime_terms_acceptance_marker(data_dir: &Path) -> PathBuf {
    data_dir
        .join("onnxruntime")
        .join(format!(".terms-accepted-{ONNXRUNTIME_VERSION}"))
}

pub fn runtime_asset() -> Result<(String, &'static str)> {
    let (platform, library) = match (env::consts::OS, env::consts::ARCH) {
        ("windows", "x86_64") => ("win-x64", "voicevox_onnxruntime.dll"),
        ("linux", "x86_64") => ("linux-x64", "libvoicevox_onnxruntime.so.1.23.2"),
        ("linux", "aarch64") => ("linux-arm64", "libvoicevox_onnxruntime.so.1.23.2"),
        ("macos", "x86_64") => ("osx-x86_64", "libvoicevox_onnxruntime.1.23.2.dylib"),
        ("macos", "aarch64") => ("osx-arm64", "libvoicevox_onnxruntime.1.23.2.dylib"),
        _ => bail!(
            "未対応の実行環境: {}-{}",
            env::consts::OS,
            env::consts::ARCH
        ),
    };
    Ok((
        format!("voicevox_onnxruntime-{platform}-{ONNXRUNTIME_VERSION}.tgz"),
        library,
    ))
}

pub fn download(client: &Client, url: &str, path: &Path) -> Result<()> {
    let mut response = client.get(url).send()?.error_for_status()?;
    let total = response.content_length();
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("asset");
    match total {
        Some(total) => println!("取得開始: {name} ({})", format_bytes(total)),
        None => println!("取得開始: {name} (サイズ不明)"),
    }
    io::stdout().flush()?;

    let mut file = fs::File::create(path)?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut downloaded = 0_u64;
    let mut last_report = Instant::now();
    let mut last_reported_percent = 0_u64;
    loop {
        let bytes_read = response
            .read(&mut buffer)
            .with_context(|| format!("ダウンロード失敗: {url}"))?;
        if bytes_read == 0 {
            break;
        }
        file.write_all(&buffer[..bytes_read])
            .with_context(|| format!("保存失敗: {}", path.display()))?;
        downloaded += bytes_read as u64;

        let percent = total
            .filter(|total| *total > 0)
            .map(|total| downloaded.saturating_mul(100) / total);
        let percent_step_reached =
            percent.is_some_and(|percent| percent >= last_reported_percent.saturating_add(10));
        if percent_step_reached || last_report.elapsed() >= Duration::from_secs(1) {
            match (percent, total) {
                (Some(percent), Some(total)) => println!(
                    "取得中: {name} — {} / {} ({}%)",
                    format_bytes(downloaded),
                    format_bytes(total),
                    percent.min(100)
                ),
                _ => println!("取得中: {name} — {}", format_bytes(downloaded)),
            }
            io::stdout().flush()?;
            last_report = Instant::now();
            if let Some(percent) = percent {
                last_reported_percent = percent;
            }
        }
    }
    println!("取得完了: {name} ({})", format_bytes(downloaded));
    Ok(())
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1000.0 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} {}", UNITS[unit])
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

pub fn extract(archive_path: &Path, destination: &Path, strip_root: bool) -> Result<()> {
    fs::create_dir_all(destination)?;
    let archive = fs::File::open(archive_path)?;
    for entry in tar::Archive::new(GzDecoder::new(archive)).entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?;
        let mut components = path.components();
        if strip_root {
            components.next();
        }
        let relative: PathBuf = components.collect();
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|component| !matches!(component, Component::Normal(_)))
        {
            bail!("アーカイブ内のパスが不正です: {}", path.display());
        }
        let target = destination.join(relative);
        fs::create_dir_all(target.parent().unwrap())?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?;
        io::copy(&mut entry, &mut file)?;
    }
    Ok(())
}

pub fn install_tree(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if path.is_dir() {
            install_tree(&path, &destination)?;
        } else if path.is_file() {
            install_file(&path, &destination)?;
        }
    }
    Ok(())
}

pub fn install_file(source: &Path, target: &Path) -> Result<()> {
    fs::create_dir_all(target.parent().unwrap())?;
    match fs::hard_link(source, target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error).with_context(|| format!("配置できません: {}", target.display())),
    }
}
