//! Wire format shared by the bot, the official gateway and the isolated renderer.
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const MIME: &str = "application/cbor";
pub const FILE_LIMIT: usize = 4 << 20;
pub const TOTAL_LIMIT: usize = 8 << 20;
pub const BODY_LIMIT: usize = TOTAL_LIMIT + 65536;
pub const COUNT: usize = 12;

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    pub path: String,
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub source: String,
    #[serde(default)]
    pub files: Vec<Asset>,
}

impl Document {
    fn validate(&self) -> Result<(), &'static str> {
        if self.source.trim().is_empty() || self.source.chars().count() > 6000 {
            return Err("Typst ソースは1〜6000文字で指定してください。");
        }
        if self.files.len() > COUNT
            || self.files.iter().map(|a| a.data.len()).sum::<usize>() > TOTAL_LIMIT
        {
            return Err("添付は12件、合計8 MiBまでです。");
        }
        let mut paths = HashSet::from(["main.typ"]);
        for asset in &self.files {
            let path = asset.path.as_str();
            if path.len() > 240
                || path.contains(['\\', ':', '@'])
                || path.chars().any(char::is_control)
                || path.split('/').any(|s| matches!(s, "" | "." | ".."))
                || !paths.insert(path)
            {
                return Err("添付のパスが不正または重複しています。");
            }
            if asset.data.len() > FILE_LIMIT {
                return Err("添付は1件4 MiBまでです。");
            }
            if path.ends_with(".typ") && std::str::from_utf8(&asset.data).is_err() {
                return Err(".typ は UTF-8 で指定してください。");
            }
        }
        Ok(())
    }

    pub fn encode(&self) -> Result<Vec<u8>, &'static str> {
        self.validate()?;
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes).map_err(|_| "CBOR encoding failed")?;
        Ok(bytes)
    }

    pub fn decode(mut bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() > BODY_LIMIT {
            return Err("Document too large");
        }
        let doc: Self = ciborium::de::from_reader_with_recursion_limit(&mut bytes, 8)
            .map_err(|_| "Invalid CBOR")?;
        if !bytes.is_empty() {
            return Err("Trailing bytes");
        }
        doc.validate()?;
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn virtual_tree_is_unambiguous_and_binary_safe() {
        let mut doc = Document {
            source: "ok".into(),
            files: vec![Asset {
                path: "a/b.bin".into(),
                data: vec![0xff, 0, 1],
            }],
        };
        let mut bytes = doc.encode().unwrap();
        assert_eq!(Document::decode(&bytes).unwrap().files[0].data, [255, 0, 1]);
        bytes.push(0);
        assert!(Document::decode(&bytes).is_err());
        doc.files.push(Asset {
            path: String::new(),
            data: vec![],
        });
        for name in [
            "a/b.bin",
            "main.typ",
            "/etc/hosts",
            "a/../x",
            "./x",
            "@preview/p",
            "a//x",
            "C:\\x",
        ] {
            doc.files[1].path = name.into();
            assert!(doc.encode().is_err());
        }
    }
}
