use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read, Write};
use wasmtime::component::Component;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

use crate::{
    config::{Field, Schema, Values},
    runtime::{Manifest, Runtime},
};

pub const MAX_PACKAGE: usize = 8 << 20;
const MAX_TEXT: usize = 64 << 10;

pub struct Package {
    pub(crate) validators: std::collections::BTreeMap<String, crate::runtime::Validators>,
    pub manifest: Manifest,
    pub schema: Schema,
    pub component: Component,
    pub digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Listing {
    #[serde(flatten)]
    pub manifest: Manifest,
    pub digest: String,
    pub fields: Vec<Field>,
    pub groups: Values,
}

pub fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn pack(runtime: &Runtime, component: &[u8], yaml: Option<&str>) -> Result<Vec<u8>> {
    ensure!(component.len() <= MAX_PACKAGE, "Wasm が大きすぎます");
    let (_, manifest) = runtime.load(component)?;
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manifest.json", options)?;
    serde_json::to_writer(&mut zip, &manifest)?;
    zip.start_file("plugin.wasm", options)?;
    zip.write_all(component)?;
    if let Some(config) = yaml {
        ensure!(config.len() <= MAX_TEXT, "config.yaml が大きすぎます");
        Schema::parse(config)?;
        zip.start_file("config.yaml", options)?;
        zip.write_all(config.as_bytes())?;
    }
    let bytes = zip.finish()?.into_inner();
    ensure!(bytes.len() <= MAX_PACKAGE, "パッケージが大きすぎます");
    Ok(bytes)
}

impl Package {
    pub fn load(runtime: &Runtime, bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_PACKAGE, "パッケージが大きすぎます");
        let mut archive = ZipArchive::new(Cursor::new(bytes)).context("ZIP を開けません")?;
        ensure!(
            (2..=3).contains(&archive.len()),
            "パッケージのファイル数が不正です"
        );
        let (mut manifest, mut wasm, mut yaml) = (None, None, None);
        for index in 0..archive.len() {
            let file = archive.by_index(index)?;
            let (slot, limit) = match file.name()?.as_ref() {
                "manifest.json" => (&mut manifest, MAX_TEXT),
                "plugin.wasm" => (&mut wasm, MAX_PACKAGE),
                "config.yaml" => (&mut yaml, MAX_TEXT),
                _ => bail!("パッケージに未対応のファイルがあります"),
            };
            ensure!(
                slot.is_none() && file.is_file() && file.size() <= limit as u64,
                "ファイルが重複しているか形式・サイズが不正です"
            );
            let mut data = Vec::new();
            file.take(limit as u64 + 1).read_to_end(&mut data)?;
            ensure!(data.len() <= limit, "ファイルが大きすぎます");
            *slot = Some(data);
        }
        let manifest: Manifest =
            serde_json::from_slice(&manifest.context("manifest.json がありません")?)?;
        manifest.validate()?;
        let schema = match yaml {
            Some(yaml) => Schema::parse(std::str::from_utf8(&yaml)?)?,
            None => Schema::default(),
        };
        let (component, exported) = runtime.load(&wasm.context("plugin.wasm がありません")?)?;
        ensure!(
            exported == manifest,
            "manifest.json がコンポーネントの宣言と一致しません"
        );
        let validators = manifest
            .provides
            .iter()
            .map(|op| {
                op.validators()
                    .map(|validators| (op.name.clone(), validators))
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            validators,
            manifest,
            schema,
            component,
            digest: digest(bytes),
        })
    }

    pub fn listing(&self) -> Listing {
        Listing {
            manifest: self.manifest.clone(),
            digest: self.digest.clone(),
            fields: self.schema.fields(&self.schema.defaults()),
            groups: self.schema.groups.clone(),
        }
    }
}
