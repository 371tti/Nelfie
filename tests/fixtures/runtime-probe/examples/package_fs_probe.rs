wit_bindgen::generate!({
    generate_all,
    path: "../../../docs/wasi-api-scopes/wit",
    inline: r#"
        package test:package-fs-probe;
        world probe {
            export nelfie:api/lifecycle@0.2.0;
        }
    "#,
});

use exports::nelfie::api::lifecycle::{CallError, Guest};
use wasip3::filesystem::{
    preopens,
    types::{DescriptorFlags, DescriptorType, ErrorCode, OpenFlags, PathFlags},
};

struct Probe;

impl Guest for Probe {
    async fn run() -> Result<(), CallError> {
        let mut preopens = preopens::get_directories();
        if preopens.len() != 1 {
            return Err(CallError::InvalidResult);
        }
        let (root, prefix) = preopens.pop().unwrap();
        if prefix != "/package"
            || !matches!(root.get_type().await, Ok(DescriptorType::Directory))
            || !root
                .get_flags()
                .await
                .is_ok_and(|flags| flags.contains(DescriptorFlags::READ))
            || !root
                .stat()
                .await
                .is_ok_and(|stat| matches!(stat.type_, DescriptorType::Directory))
        {
            return Err(CallError::InvalidResult);
        }
        let path = "nested/data.bin".to_owned();
        let flags = PathFlags::empty();
        if !matches!(
            root.open_at(
                flags,
                "../other".to_owned(),
                OpenFlags::empty(),
                DescriptorFlags::READ
            )
            .await,
            Err(ErrorCode::Access)
        ) || !matches!(
            root.open_at(
                flags,
                path.clone(),
                OpenFlags::CREATE,
                DescriptorFlags::WRITE
            )
            .await,
            Err(ErrorCode::ReadOnly)
        ) {
            return Err(CallError::InvalidResult);
        }
        let info = root
            .stat_at(flags, path.clone())
            .await
            .map_err(|_| CallError::NotFound)?;
        if info.size != 8 || !matches!(info.type_, DescriptorType::RegularFile) {
            return Err(CallError::InvalidResult);
        }
        let (entries, done) = root.read_directory();
        let entries = entries.collect().await;
        if done.await.is_err()
            || entries.len() != 1
            || entries[0].name != "nested"
            || !matches!(entries[0].type_, DescriptorType::Directory)
        {
            return Err(CallError::InvalidResult);
        }
        let fd = root
            .open_at(flags, path, OpenFlags::empty(), DescriptorFlags::READ)
            .await
            .map_err(|_| CallError::NotFound)?;
        let (read, done) = fd.read_via_stream(2);
        let bytes = read.collect().await;
        match done.await {
            Ok(()) if bytes == b"ckaged" => Ok(()),
            Err(ErrorCode::Access) => Err(CallError::PermissionDenied),
            _ => Err(CallError::InvalidResult),
        }
    }
}

export!(Probe);
