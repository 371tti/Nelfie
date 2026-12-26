use std::borrow::Cow;
use std::env;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use wasm_encoder::{ComponentSection, CustomSection};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 1024;
const MANIFEST_SECTION: &str = "nelfie:manifest";

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<PackageMetadata>,
    target_directory: PathBuf,
}

#[derive(Deserialize)]
struct PackageMetadata {
    name: String,
    manifest_path: PathBuf,
    targets: Vec<TargetMetadata>,
}

#[derive(Deserialize)]
struct TargetMetadata {
    name: String,
    kind: Vec<String>,
}

#[derive(Deserialize)]
struct Manifest {
    manifest_version: u32,
    plugin: PluginMetadata,
}

#[derive(Deserialize)]
struct PluginMetadata {
    id: String,
}

fn main() -> Result<()> {
    let mut arguments = env::args_os().skip(1);
    let Some(command) = arguments.next() else {
        return usage();
    };
    ensure!(command == "build", "unknown command; expected `build`");
    let Some(plugin_dir) = arguments.next() else {
        return usage();
    };
    let mut output = None;
    while let Some(argument) = arguments.next() {
        ensure!(argument == "--output", "unknown option");
        ensure!(output.is_none(), "`--output` may be specified only once");
        output = Some(PathBuf::from(
            arguments
                .next()
                .context("`--output` requires a directory")?,
        ));
    }
    build_plugin(Path::new(&plugin_dir), output.as_deref())
}

fn usage<T>() -> Result<T> {
    bail!("usage: nelfie-plugin-sdk build <plugin-directory> [--output <directory>]")
}

fn build_plugin(plugin_dir: &Path, output: Option<&Path>) -> Result<()> {
    let plugin_dir = plugin_dir
        .canonicalize()
        .context("resolve plugin directory")?;
    let files_dir = plugin_dir.join("files");
    if files_dir.exists() {
        let metadata = fs::symlink_metadata(&files_dir)?;
        ensure!(
            metadata.is_dir() && !metadata.file_type().is_symlink(),
            "files/ must be a regular directory"
        );
    }
    let output_dir = output
        .map(Path::to_owned)
        .unwrap_or_else(|| plugin_dir.join("dist"));
    fs::create_dir_all(&output_dir).context("create output directory")?;
    let output_dir = output_dir
        .canonicalize()
        .context("resolve output directory")?;
    if files_dir.exists() {
        ensure!(
            !output_dir.starts_with(files_dir.canonicalize()?),
            "output directory must be outside files/"
        );
    }
    let manifest_path = plugin_dir.join("manifest.yaml");
    let manifest = fs::read(&manifest_path).context("read manifest.yaml")?;
    ensure!(manifest.len() <= 64 * 1024, "manifest exceeds 64 KiB");
    let manifest_text = std::str::from_utf8(&manifest).context("manifest is not UTF-8")?;
    let manifest_data: Manifest =
        serde_saphyr::from_str(manifest_text).context("read manifest version and plugin ID")?;
    ensure!(
        manifest_data.manifest_version == 1,
        "unsupported manifest version"
    );
    ensure!(
        valid_plugin_id(&manifest_data.plugin.id),
        "invalid plugin ID"
    );
    let plugin_id = manifest_data.plugin.id;
    let cargo_manifest = plugin_dir.join("Cargo.toml");
    ensure!(
        cargo_manifest.is_file(),
        "plugin directory has no Cargo.toml"
    );

    let metadata = cargo_metadata(&cargo_manifest)?;
    let selected = metadata
        .packages
        .into_iter()
        .find(|package| package.manifest_path == cargo_manifest)
        .context("plugin package is missing from Cargo metadata")?;
    let mut cdylibs = selected
        .targets
        .iter()
        .filter(|target| target.kind.iter().any(|kind| kind == "cdylib"));
    let target = cdylibs
        .next()
        .context("plugin package has no cdylib target")?;
    ensure!(
        cdylibs.next().is_none(),
        "plugin package has multiple cdylib targets"
    );

    let build = cargo()
        .current_dir(&plugin_dir)
        .args(["build", "--locked", "--release", "--manifest-path"])
        .arg(&cargo_manifest)
        .args([
            "--lib",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&metadata.target_directory)
        .output()
        .context("run Cargo WASM build")?;
    ensure!(
        build.status.success(),
        "Cargo WASM build failed:\n{}",
        String::from_utf8_lossy(&build.stderr)
    );

    let module = metadata
        .target_directory
        .join("wasm32-unknown-unknown/release")
        .join(format!("{}.wasm", target.name));
    let wasm = fs::read(&module).with_context(|| format!("read {}", module.display()))?;
    let mut component = wit_component::ComponentEncoder::default()
        .merge_imports_based_on_semver(false)
        .module(&wasm)
        .context("encode WASM module as a Component")?
        .encode()
        .context("finish WASM Component")?;
    ensure!(
        component.len() <= MAX_PACKAGE_BYTES,
        "WASM Component exceeds 64 MiB"
    );
    CustomSection {
        name: Cow::Borrowed(MANIFEST_SECTION),
        data: Cow::Borrowed(&manifest),
    }
    .append_to_component(&mut component);

    let zip = create_archive(&component, &files_dir, &plugin_id)?;
    ensure!(zip.len() <= MAX_PACKAGE_BYTES, "ZIP package exceeds 64 MiB");

    fs::write(output_dir.join(format!("{plugin_id}.wasm")), &component)
        .context("write WASM Component")?;
    fs::write(output_dir.join(format!("{plugin_id}.zip")), &zip).context("write ZIP package")?;
    println!("Built {} ({})", plugin_id, selected.name);
    println!(
        "  {}",
        output_dir.join(format!("{plugin_id}.wasm")).display()
    );
    println!(
        "  {}",
        output_dir.join(format!("{plugin_id}.zip")).display()
    );
    Ok(())
}

fn cargo_metadata(manifest: &Path) -> Result<Metadata> {
    let output = cargo()
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .arg("--manifest-path")
        .arg(manifest)
        .output()
        .context("read Cargo workspace metadata")?;
    ensure!(
        output.status.success(),
        "Cargo metadata failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).context("parse Cargo metadata")
}

fn cargo() -> Command {
    env::var_os("CARGO")
        .map(Command::new)
        .unwrap_or_else(|| Command::new("cargo"))
}

fn valid_plugin_id(id: &str) -> bool {
    let mut previous_dash = false;
    let mut bytes = id.bytes();
    if !bytes.next().is_some_and(|byte| byte.is_ascii_lowercase()) {
        return false;
    }
    for byte in bytes {
        match byte {
            b'a'..=b'z' | b'0'..=b'9' => previous_dash = false,
            b'-' if !previous_dash => previous_dash = true,
            _ => return false,
        }
    }
    !previous_dash
}

fn create_archive(component: &[u8], files_dir: &Path, plugin_id: &str) -> Result<Vec<u8>> {
    let mut entries = Vec::new();
    let mut total = component.len();
    if files_dir.exists() {
        collect_files(files_dir, files_dir, &mut entries, &mut total)?;
    }
    ensure!(
        entries.len() + 1 <= MAX_ZIP_ENTRIES,
        "too many package files"
    );
    ensure!(total <= MAX_PACKAGE_BYTES, "package exceeds 64 MiB");

    let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
    archive.start_file(format!("{plugin_id}.wasm"), SimpleFileOptions::default())?;
    archive.write_all(component)?;
    for (path, bytes) in entries {
        archive.start_file(format!("files/{path}"), SimpleFileOptions::default())?;
        archive.write_all(&bytes)?;
    }
    Ok(archive.finish()?.into_inner())
}

fn collect_files(
    root: &Path,
    directory: &Path,
    entries: &mut Vec<(String, Vec<u8>)>,
    total: &mut usize,
) -> Result<()> {
    let mut children = fs::read_dir(directory)
        .with_context(|| format!("read {}", directory.display()))?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    children.sort();
    for path in children {
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            !metadata.file_type().is_symlink(),
            "package files may not be symlinks"
        );
        if metadata.is_dir() {
            collect_files(root, &path, entries, total)?;
        } else if metadata.is_file() {
            ensure!(
                entries.len() + 2 <= MAX_ZIP_ENTRIES,
                "too many package files"
            );
            let length = usize::try_from(metadata.len()).context("package file is too large")?;
            *total = total.checked_add(length).context("package size overflow")?;
            ensure!(*total <= MAX_PACKAGE_BYTES, "package exceeds 64 MiB");
            let relative = path.strip_prefix(root)?;
            let mut segments = Vec::new();
            for component in relative.components() {
                let Component::Normal(segment) = component else {
                    bail!("invalid package path");
                };
                segments.push(segment.to_str().context("package path is not UTF-8")?);
            }
            ensure!(!segments.is_empty(), "invalid package path");
            let mut bytes = Vec::with_capacity(length);
            fs::File::open(&path)?
                .take(length as u64 + 1)
                .read_to_end(&mut bytes)?;
            ensure!(bytes.len() == length, "package file changed while reading");
            entries.push((segments.join("/"), bytes));
        } else {
            bail!("package files must be regular files");
        }
    }
    Ok(())
}
