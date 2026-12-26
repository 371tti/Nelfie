use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use wasmparser::{Encoding, Parser, Payload};
use wasmtime::Engine;
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{WasiHttpCtx, WasiHttpCtxView, WasiHttpView};
use zip::ZipArchive;

use super::{Catalog, Identity, Manifest};

const MAX_PACKAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_ZIP_ENTRIES: usize = 1024;
const MANIFEST_SECTION: &str = "nelfie:manifest";
type PackageFiles = BTreeMap<String, Arc<Vec<u8>>>;

pub struct Package {
    manifest: Manifest,
    identity: Identity,
    component: Component,
    socket_scopes: std::collections::BTreeSet<String>,
    files: PackageFiles,
}

impl Package {
    pub fn load(engine: &Engine, catalog: &Catalog, bytes: impl AsRef<[u8]>) -> Result<Self> {
        let bytes = bytes.as_ref();
        ensure!(
            bytes.len() <= MAX_PACKAGE_BYTES,
            "package exceeds the size limit"
        );
        let (wasm, files) = if bytes.starts_with(b"\0asm") {
            (Cow::Borrowed(bytes), BTreeMap::new())
        } else {
            let (wasm, files) = read_zip(bytes)?;
            (Cow::Owned(wasm), files)
        };
        let yaml = manifest_yaml(&wasm)?;
        let manifest = Manifest::parse(yaml, catalog).context("validate the plugin manifest")?;
        let identity = Identity {
            id: manifest.plugin.id.clone(),
            version: manifest.plugin.version.clone(),
            sha256: Sha256::digest(&wasm).into(),
        };
        let socket_scopes = catalog.check_component(
            &wasm,
            &manifest.uses,
            &manifest.provide,
            manifest.command.is_some(),
            manifest
                .command
                .as_ref()
                .is_some_and(super::manifest::CommandSpec::has_autocomplete),
        )?;
        let component = Component::new(engine, &wasm)
            .map_err(|error| error.context("compile the plugin Component"))?;
        check_wasi_imports(engine, &component)?;
        Ok(Self {
            manifest,
            identity,
            component,
            socket_scopes,
            files,
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    pub fn component(&self) -> &Component {
        &self.component
    }

    pub(crate) fn socket_scopes(&self) -> &std::collections::BTreeSet<String> {
        &self.socket_scopes
    }

    pub(super) fn file(&self, path: &str) -> Option<Arc<Vec<u8>>> {
        self.files.get(path).cloned()
    }

    pub(super) fn contains_directory(&self, path: &str) -> bool {
        let prefix = format!("{path}/");
        self.files
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(key, _)| key.starts_with(&prefix))
    }

    pub fn files(&self) -> impl Iterator<Item = (&str, &[u8])> {
        self.files
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
    }
}

pub(crate) fn is_legacy_command_router(bytes: &[u8]) -> Result<bool> {
    #[derive(serde::Deserialize)]
    struct PluginId {
        id: String,
    }
    #[derive(serde::Deserialize)]
    struct LegacyManifest {
        plugin: PluginId,
        #[serde(default)]
        provide: std::collections::BTreeSet<String>,
    }

    let (wasm, _) = if bytes.starts_with(b"\0asm") {
        (Cow::Borrowed(bytes), BTreeMap::new())
    } else {
        let (wasm, files) = read_zip(bytes)?;
        (Cow::Owned(wasm), files)
    };
    let yaml = manifest_yaml(&wasm)?;
    let manifest: LegacyManifest = serde_saphyr::from_str_with_options(
        yaml,
        serde_saphyr::options! {
            merge_keys: serde_saphyr::MergeKeyPolicy::Error,
            no_schema: true,
            strict_booleans: true,
            reject_unsupported_tags: true,
            reject_tagged_field_names: true,
        },
    )?;
    Ok(manifest.plugin.id == "command-router"
        && manifest
            .provide
            .contains("extension.command.router.dispatch"))
}

fn manifest_yaml(bytes: &[u8]) -> Result<&str> {
    let mut manifest = None;
    let mut depth = 0;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload? {
            Payload::Version { encoding, .. } => {
                ensure!(
                    depth != 0 || encoding == Encoding::Component,
                    "expected a WASM Component"
                );
            }
            Payload::ComponentSection { .. } | Payload::ModuleSection { .. } => depth += 1,
            Payload::End(_) if depth != 0 => depth -= 1,
            Payload::CustomSection(section) if depth == 0 && section.name() == MANIFEST_SECTION => {
                ensure!(manifest.is_none(), "duplicate plugin manifest");
                ensure!(
                    section.data().len() <= MAX_MANIFEST_BYTES,
                    "manifest exceeds the size limit"
                );
                manifest =
                    Some(std::str::from_utf8(section.data()).context("manifest is not UTF-8")?);
            }
            _ => {}
        }
    }
    manifest.context("missing plugin manifest")
}

fn read_zip(bytes: &[u8]) -> Result<(Vec<u8>, PackageFiles)> {
    ensure!(
        bytes.starts_with(b"PK\x03\x04"),
        "expected a WASM Component or ZIP package"
    );
    let mut archive = ZipArchive::new(Cursor::new(bytes)).context("read plugin ZIP")?;
    ensure!(archive.len() <= MAX_ZIP_ENTRIES, "too many ZIP entries");
    ensure!(!archive.has_duplicate_names(), "duplicate ZIP entry");
    ensure!(
        archive.offset() == 0 && !archive.has_overlapping_files()?,
        "inconsistent ZIP package"
    );

    let mut paths = BTreeMap::new();
    let mut files = BTreeMap::new();
    let mut wasm = None;
    let mut remaining = MAX_PACKAGE_BYTES;
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let name = std::str::from_utf8(entry.name_raw()).context("ZIP path must be UTF-8")?;
        let is_dir = name.ends_with('/');
        let mode = entry.unix_mode().unwrap_or(0) & 0o170000;
        ensure!(
            mode == 0 || mode == if is_dir { 0o040000 } else { 0o100000 },
            "ZIP entry must be a regular file or directory"
        );

        let path = name.strip_suffix('/').unwrap_or(name);
        ensure!(path.len() <= 512, "ZIP path exceeds the size limit");
        let mut prefix_len = 0;
        for segment in path.split('/') {
            ensure!(valid_segment(segment), "invalid ZIP path");
            prefix_len += segment.len();
            let prefix = &path[..prefix_len];
            register_path(&mut paths, prefix, prefix_len == path.len(), is_dir)?;
            prefix_len += 1;
        }

        if is_dir {
            ensure!(
                (path == "files" || path.starts_with("files/")) && entry.size() == 0,
                "invalid ZIP directory"
            );
            continue;
        }

        let size = usize::try_from(entry.size())?;
        ensure!(
            size <= remaining,
            "uncompressed package exceeds the size limit"
        );
        let relative = if let Some(relative) = path.strip_prefix("files/") {
            Some(relative.to_owned())
        } else {
            ensure!(
                !path.contains('/') && path.ends_with(".wasm") && wasm.is_none(),
                "ZIP requires one root WASM and optional files/"
            );
            None
        };
        let mut contents = Vec::new();
        entry.take(size as u64 + 1).read_to_end(&mut contents)?;
        ensure!(contents.len() == size, "ZIP entry size mismatch");
        remaining -= size;
        if let Some(relative) = relative {
            files.insert(relative, Arc::new(contents));
        } else {
            wasm = Some(contents);
        }
    }
    Ok((wasm.context("ZIP is missing its WASM Component")?, files))
}

struct PathEntry {
    original: String,
    is_dir: bool,
    explicit: bool,
}

fn register_path(
    paths: &mut BTreeMap<String, PathEntry>,
    prefix: &str,
    last: bool,
    is_dir: bool,
) -> Result<()> {
    let is_dir = is_dir || !last;
    let entry = paths
        .entry(prefix.to_uppercase())
        .or_insert_with(|| PathEntry {
            original: prefix.to_owned(),
            is_dir,
            explicit: false,
        });
    ensure!(
        entry.original == prefix && entry.is_dir == is_dir && !(last && entry.explicit),
        "colliding ZIP paths"
    );
    entry.explicit |= last;
    Ok(())
}

fn valid_segment(segment: &str) -> bool {
    if segment.is_empty()
        || segment.ends_with(['.', ' '])
        || segment
            .chars()
            .any(|c| c.is_control() || "<>:\"\\|?*".contains(c))
    {
        return false;
    }
    let stem = segment
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

fn check_wasi_imports(engine: &Engine, component: &Component) -> Result<()> {
    struct ValidationState(WasiCtx, WasiHttpCtx, ResourceTable);

    impl WasiView for ValidationState {
        fn ctx(&mut self) -> WasiCtxView<'_> {
            WasiCtxView {
                ctx: &mut self.0,
                table: &mut self.2,
            }
        }
    }

    impl WasiHttpView for ValidationState {
        fn http(&mut self) -> WasiHttpCtxView<'_> {
            WasiHttpCtxView {
                ctx: &mut self.1,
                table: &mut self.2,
                hooks: Default::default(),
            }
        }
    }

    // Type-check the imports without creating a Store or running guest code.
    let mut linker = Linker::<ValidationState>::new(engine);
    wasmtime_wasi::p3::add_to_linker(&mut linker)?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;

    // The Nelfie imports were already checked against the published WIT.
    for (name, item) in component.component_type().imports(engine) {
        if !name.starts_with("nelfie:api/") {
            continue;
        }
        let ComponentItem::ComponentInstance(interface) = item.ty else {
            anyhow::bail!("expected a Nelfie interface");
        };
        let mut instance = linker.instance(name)?;
        for (name, item) in interface.exports(engine) {
            match item.ty {
                ComponentItem::Type(_) => continue,
                ComponentItem::ComponentFunc(function) if function.async_() => {
                    instance.func_new_concurrent(name, |_, _, _, _| {
                        Box::pin(async { wasmtime::bail!("admission-only function") })
                    })?;
                }
                ComponentItem::ComponentFunc(_) => {
                    instance.func_new(name, |_, _, _, _| {
                        wasmtime::bail!("admission-only function")
                    })?;
                }
                _ => anyhow::bail!("unexpected Nelfie import item"),
            }
        }
    }
    linker
        .instantiate_pre(component)
        .map_err(|error| error.context("match Component imports against the host ABI"))?;
    Ok(())
}
