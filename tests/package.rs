use std::borrow::Cow;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use nelfie::plugin::{Approval, Catalog, Package};
use wasm_encoder::{ComponentSection, CustomSection};
use wasmtime::Engine;
use wit_parser::{LiftLowerAbi, ManglingAndAbi, Resolve};
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

const MANIFEST: &str =
    "manifest_version: 1\nplugin: {id: fixture, version: '1.0.0', name: Fixture}\n";

fn plain(yaml: &str) -> Vec<u8> {
    let mut bytes = wasm_encoder::Component::new().finish();
    append_manifest(&mut bytes, yaml);
    bytes
}

fn append_manifest(bytes: &mut Vec<u8>, yaml: &str) {
    CustomSection {
        name: Cow::Borrowed("nelfie:manifest"),
        data: Cow::Borrowed(yaml.as_bytes()),
    }
    .append_to_component(bytes);
}

fn build_workspace_component(package: &str, artifact: &str) -> Result<Vec<u8>> {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("target"))
        .join(artifact);
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "build",
            "--locked",
            "--package",
            package,
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
        ])
        .arg(&target)
        .output()
        .context("build the workspace WASM guest")?;
    ensure!(
        output.status.success(),
        "workspace WASM guest build failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let wasm = target
        .join("wasm32-unknown-unknown/debug")
        .join(format!("{artifact}.wasm"));
    wit_component::ComponentEncoder::default()
        .merge_imports_based_on_semver(false)
        .module(&std::fs::read(wasm).context("read the compiled workspace WASM guest")?)?
        .encode()
        .context("encode the workspace WASM test component")
}

fn fixture(world: &str, yaml: &str) -> Result<Vec<u8>> {
    let mut resolve = Resolve::default();
    if world.starts_with("package test:fixture;") {
        resolve
            .push_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/wasi-api-scopes/wit"))?;
    }
    let package = resolve.push_str("fixture.wit", world)?;
    let world = resolve.packages[package].worlds["guest"];
    let mut module = wit_component::dummy_module(
        &resolve,
        world,
        ManglingAndAbi::Legacy(LiftLowerAbi::AsyncCallback),
    );
    wit_component::embed_component_metadata(
        &mut module,
        &resolve,
        world,
        wit_component::StringEncoding::UTF8,
        false,
    )?;
    let mut bytes = wit_component::ComponentEncoder::default()
        .merge_imports_based_on_semver(false)
        .module(&module)?
        .encode()?;
    append_manifest(&mut bytes, yaml);
    Ok(bytes)
}

fn zip(entries: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, contents) in entries {
        zip.start_file(*name, SimpleFileOptions::default())?;
        zip.write_all(contents)?;
    }
    Ok(zip.finish()?.into_inner())
}

fn reject(engine: &Engine, catalog: &Catalog, bytes: Vec<u8>, expected: &str) {
    let error = Package::load(engine, catalog, bytes)
        .err()
        .expect("must reject package");
    assert!(format!("{error:#}").contains(expected), "{error:#}");
}

#[test]
fn loads_component_and_package_with_same_identity() -> Result<()> {
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    assert_eq!(
        catalog
            .scopes()
            .filter(|(scope, _)| scope.starts_with("core."))
            .count(),
        147
    );
    assert_eq!(
        catalog
            .scopes()
            .filter(|(scope, _)| scope.starts_with("core.wasi."))
            .count(),
        104
    );
    assert_eq!(
        catalog.approval("core.wasi.http.client.send"),
        Some(Approval::BotAdmin)
    );
    assert_eq!(
        catalog.approval("core.wasi.sockets.types.tcp-socket.listen"),
        Some(Approval::BotAdmin)
    );
    assert_eq!(
        catalog.approval("core.discord.gateway.metrics.get"),
        Some(Approval::BotAdmin)
    );
    assert_eq!(
        catalog.approval("core.discord.member.profile.image.read"),
        Some(Approval::GuildAdmin)
    );
    let bytes = plain(MANIFEST);
    let package = Package::load(&engine, &catalog, bytes.clone())?;
    let with_files = Package::load(
        &engine,
        &catalog,
        zip(&[("plugin.wasm", &bytes), ("files/a/readme.txt", b"read me")])?,
    )?;
    assert_eq!(package.identity(), with_files.identity());
    assert_eq!(package.identity().id(), "fixture");
    assert_eq!(
        with_files.files().collect::<Vec<_>>(),
        vec![("a/readme.txt", b"read me".as_slice())]
    );

    let updated = Package::load(
        &engine,
        &catalog,
        plain(&MANIFEST.replace("Fixture", "Updated")),
    )?;
    assert_ne!(package.identity(), updated.identity());
    Ok(())
}

#[test]
fn plugin_sdk_builds_artifacts_accepted_by_the_core_package_loader() -> Result<()> {
    let output_dir = tempfile::tempdir()?;
    let plugin_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-sdk");
    build_with_plugin_sdk(&plugin_dir, output_dir.path())?;

    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    let wasm = std::fs::read(output_dir.path().join("sdk-fixture.wasm"))?;
    let zip = std::fs::read(output_dir.path().join("sdk-fixture.zip"))?;
    let wasm_package = Package::load(&engine, &catalog, wasm)?;
    let zip_package = Package::load(&engine, &catalog, zip)?;
    assert_eq!(wasm_package.identity().id(), "sdk-fixture");
    assert_eq!(zip_package.identity(), wasm_package.identity());
    assert_eq!(
        zip_package.files().collect::<Vec<_>>(),
        vec![(
            "sdk-fixture.txt",
            b"SDK fixture package asset.\n".as_slice()
        )]
    );

    for plugin_id in [
        "lm-chat",
        "openai-provider",
        "time-tool",
        "attachment-tools",
        "discord-tools",
        "discord-reply",
        "modal-builder",
        "bot-health",
        "ping",
        "status",
        "chat",
        "cron",
        "document-tools",
        "voice-channel",
    ] {
        let plugin_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("plugins")
            .join(plugin_id);
        let output_dir = tempfile::tempdir()?;
        build_with_plugin_sdk(&plugin_dir, output_dir.path())?;

        let wasm = std::fs::read(output_dir.path().join(format!("{plugin_id}.wasm")))?;
        let zip = std::fs::read(output_dir.path().join(format!("{plugin_id}.zip")))?;
        let wasm_package = Package::load(&engine, &catalog, wasm)
            .with_context(|| format!("Core Package Loader rejected {plugin_id}.wasm"))?;
        let zip_package = Package::load(&engine, &catalog, zip)
            .with_context(|| format!("Core Package Loader rejected {plugin_id}.zip"))?;
        ensure!(
            wasm_package.identity().id() == plugin_id,
            "WASM artifact has an unexpected identity for {plugin_id}"
        );
        ensure!(
            zip_package.identity() == wasm_package.identity(),
            "WASM and ZIP artifacts have different identities for {plugin_id}"
        );
    }
    Ok(())
}

fn build_with_plugin_sdk(plugin_dir: &Path, output_dir: &Path) -> Result<()> {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["run", "--locked", "--package", "nelfie-plugin-sdk", "--"])
        .arg("build")
        .arg(plugin_dir)
        .arg("--output")
        .arg(output_dir)
        .output()
        .context("run the Plugin SDK")?;
    ensure!(
        output.status.success(),
        "Plugin SDK failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn rejects_invalid_manifest_and_zip_paths() -> Result<()> {
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    reject(
        &engine,
        &catalog,
        plain(&format!("{MANIFEST}unknown: true\n")),
        "unknown",
    );
    reject(
        &engine,
        &catalog,
        plain(&format!("{MANIFEST}use: []\nuse: []\n")),
        "duplicate",
    );
    reject(
        &engine,
        &catalog,
        plain(&format!("{MANIFEST}---\ntrue\n")),
        "document",
    );
    reject(
        &engine,
        &catalog,
        plain(&format!("{MANIFEST}manifest_version: 2\n")),
        "duplicate",
    );

    reject(
        &engine,
        &catalog,
        plain(&MANIFEST.replace("manifest_version: 1", "manifest_version: '1'")),
        "must be an integer",
    );
    reject(
        &engine,
        &catalog,
        plain(&MANIFEST.replace("manifest_version: 1", "manifest_version: 2")),
        "unsupported manifest version",
    );
    assert!(
        Package::load(
            &engine,
            &catalog,
            plain(&MANIFEST.replace("name: Fixture", "name: true"))
        )
        .is_err()
    );

    let mut duplicate = plain(MANIFEST);
    append_manifest(&mut duplicate, MANIFEST);
    reject(&engine, &catalog, duplicate, "duplicate plugin manifest");

    let bytes = plain(MANIFEST);
    for name in ["files/../bad", "files/COM1.txt", "files/a\\b", "files/a."] {
        reject(
            &engine,
            &catalog,
            zip(&[("a.wasm", &bytes), (name, b"x")])?,
            "invalid ZIP path",
        );
    }
    reject(
        &engine,
        &catalog,
        zip(&[
            ("a.wasm", &bytes),
            ("files/Case/x", b"x"),
            ("files/case/y", b"y"),
        ])?,
        "colliding ZIP paths",
    );
    reject(
        &engine,
        &catalog,
        zip(&[("a.wasm", &bytes), ("files/a", b"x"), ("files/a/b", b"y")])?,
        "colliding ZIP paths",
    );
    reject(
        &engine,
        &catalog,
        zip(&[("a.wasm", &bytes), ("b.wasm", &bytes)])?,
        "one root WASM",
    );

    let foreign_scope = "extension.custom.other.forecast.get";
    let foreign_api = format!(
        "{MANIFEST}provide: [{foreign_scope}]\ncustom_contracts:\n  {foreign_scope}: {{version: '1.0.0', request: 'request = uint', response: 'response = uint'}}\n"
    );
    reject(
        &engine,
        &catalog,
        fixture(
            "package test:fixture; world guest { export nelfie:api/dynamic-handler@0.2.0; }",
            &foreign_api,
        )?,
        "another plugin",
    );
    Ok(())
}

#[test]
fn checks_typed_wit_and_provided_interfaces() -> Result<()> {
    let engine = nelfie::runtime::engine()?;
    let catalog = Catalog::new()?;
    let imports_config =
        "package test:fixture; world guest { import nelfie:api/plugin-config@0.2.0; }";
    let uses_config = format!("{MANIFEST}use: [core.plugin.config.get]\n");
    Package::load(&engine, &catalog, fixture(imports_config, &uses_config)?)?;
    let exports_provider =
        "package test:fixture; world guest { export nelfie:api/lm-provider-catalog@0.2.0; }";
    let provider = format!("{MANIFEST}provide: [extension.lm.provider.list-models]\n");
    Package::load(&engine, &catalog, fixture(exports_provider, &provider)?)?;
    reject(&engine, &catalog, plain(&provider), "missing export");
    reject(
        &engine,
        &catalog,
        fixture(exports_provider, MANIFEST)?,
        "undeclared export",
    );

    let wrong_function = "package nelfie:api@0.2.0; interface plugin-config { get: func() -> string; } world guest { import plugin-config; }";
    let wrong_version = wrong_function.replace("0.2.0", "0.3.0");
    reject(
        &engine,
        &catalog,
        fixture(wrong_function, &uses_config)?,
        "match",
    );
    reject(
        &engine,
        &catalog,
        fixture(&wrong_version, &uses_config)?,
        "unsupported import",
    );
    Ok(())
}

#[tokio::test]
async fn authorization_is_bound_to_guild_identity_and_generation() -> Result<()> {
    use nelfie::plugin::{AccessError, Administrator, Registry};

    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
    let yaml = format!("{MANIFEST}use: [core.storage.kv.*, core.wasi.http.client.send]\n");
    let wasm = plain(&yaml);
    let admin = Administrator::Guild(1);
    let id = registry.register(admin, 1, wasm.clone())?;
    let caller = registry.start(admin, &id)?;
    let check =
        |registry: &Registry, guild, scope| registry.authorize_core(&caller, guild, scope).err();
    assert_eq!(
        check(&registry, 1, "core.storage.kv.set"),
        Some(AccessError::Denied)
    );
    assert_eq!(
        check(&registry, 1, "core.plugin.config.get"),
        Some(AccessError::Undeclared)
    );
    assert!(
        registry
            .approve(Administrator::Guild(2), &id, "core.storage.kv.*", None)
            .is_err()
    );
    assert!(
        registry
            .approve(admin, &id, "core.storage.kv*", None)
            .is_err()
    );
    assert_eq!(
        registry
            .approve(admin, &id, "core.storage.kv.*", None)?
            .len(),
        4
    );
    let access = registry
        .authorize_core(&caller, 1, "core.storage.kv.set")
        .ok()
        .unwrap();
    assert_eq!(
        check(&registry, 2, "core.storage.kv.set"),
        Some(AccessError::Denied)
    );
    registry.revoke(admin, &id, "core.storage.kv.set")?;
    tokio::time::timeout(std::time::Duration::from_secs(1), access.cancelled()).await?;
    assert!(!access.is_live());
    assert!(
        registry
            .authorize_core(&caller, 1, "core.storage.kv.get")
            .is_ok()
    );

    assert!(
        registry
            .approve_http(admin, &id, &["https://example.org"])
            .is_err()
    );
    assert!(
        registry
            .approve_http(Administrator::Bot, &id, &["https://example.org/a"])
            .is_err()
    );
    registry.approve_http(Administrator::Bot, &id, &["https://example.org:443"])?;
    assert!(
        registry
            .authorize_http(&caller, &"https://example.org/data".parse()?)
            .is_ok()
    );
    for url in [
        "https://example.org:8443/data",
        "http://example.org",
        "https://example.org.invalid",
        "blob:https://example.org/id",
    ] {
        assert_eq!(
            registry.authorize_http(&caller, &url.parse()?).err(),
            Some(AccessError::Denied)
        );
    }

    let replacement = zip(&[("plugin.wasm", &wasm), ("files/hello.txt", b"hello")])?;
    assert_eq!(registry.register(admin, 1, replacement)?, id);
    assert_eq!(
        check(&registry, 1, "core.storage.kv.get"),
        Some(AccessError::Expired)
    );
    let current = registry.start(admin, &id)?;
    assert!(
        registry
            .authorize_core(&current, 1, "core.storage.kv.get")
            .is_ok()
    );
    let update = plain(&yaml.replace("name: Fixture", "name: Revised"));
    let new_id = registry.register(admin, 1, update)?;
    let other = registry.start(admin, &new_id)?;
    assert_eq!(
        registry
            .authorize_core(&other, 1, "core.storage.kv.get")
            .err(),
        Some(AccessError::Denied)
    );

    let mut another_registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
    let same_id = another_registry.register(admin, 1, wasm)?;
    another_registry.start(admin, &same_id)?;
    another_registry.approve(admin, &same_id, "core.storage.kv.get", None)?;
    assert_eq!(
        another_registry
            .authorize_core(&current, 1, "core.storage.kv.get")
            .err(),
        Some(AccessError::Expired)
    );
    let stop_access = registry
        .authorize_core(&current, 1, "core.storage.kv.get")
        .ok()
        .unwrap();
    registry.stop(admin, &id)?;
    assert!(!stop_access.is_live());
    tokio::time::timeout(std::time::Duration::from_secs(1), stop_access.cancelled()).await?;
    assert_eq!(
        registry
            .authorize_core(&current, 1, "core.storage.kv.get")
            .err(),
        Some(AccessError::Expired)
    );
    Ok(())
}

#[test]
fn custom_routes_check_version_cbor_and_concrete_grants() -> Result<()> {
    use nelfie::plugin::{AccessError, Administrator, Binding, Registry};
    use semver::Version;

    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let owner = Binding::Custom("fixture".into());
    let a = "extension.custom.fixture.a";
    let b = "extension.custom.fixture.b";
    let version = Version::new(1, 0, 0);
    let yaml = format!(
        "{MANIFEST}use: [core.plugin.config.get]\nprovide: [{a}]\ncustom_contracts:\n  {a}: {{version: '1.0.0', request: 'request = {{ city: tstr }}', response: 'response = bool'}}\n"
    );
    let world = "package test:fixture; world guest { export nelfie:api/dynamic-handler@0.2.0; }";
    let provider_yaml = yaml.replace(
        "use: [core.plugin.config.get]",
        "use: [core.plugin.config.get, core.storage.kv.get]",
    );
    let provider = fixture(world, &provider_yaml)?;
    let extra = format!(
        "{MANIFEST}provide: [{a}, {b}]\ncustom_contracts:\n  {a}: {{version: '1.0.0', request: 'request = {{ city: tstr }}', response: 'response = bool'}}\n  {b}: {{version: '1.0.0', request: 'request = uint', response: 'response = uint'}}\n"
    );
    let added_api = fixture(world, &extra)?;

    let consumer = plain(&format!(
        "{}use: [extension.custom.fixture.*, core.storage.kv.get]\n",
        MANIFEST.replace("id: fixture", "id: consumer")
    ));
    let caller = registry.register(admin, 1, consumer)?;
    registry.approve(admin, &caller, "core.storage.kv.get", None)?;
    let caller_context = registry.start(admin, &caller)?;
    assert!(
        registry
            .approve(
                admin,
                &caller,
                "extension.custom.fixture.*",
                Some(version.clone())
            )
            .is_err()
    );

    let provider_id = registry.register(admin, 1, provider)?;
    registry.start(admin, &provider_id)?;
    registry.select(admin, &provider_id, owner.clone())?;
    assert_eq!(
        registry.approve(
            admin,
            &caller,
            "extension.custom.fixture.*",
            Some(version.clone())
        )?,
        vec![a]
    );
    let request = b"\xa1\x64city\x62NY";
    let route = registry
        .route_custom(&caller_context, a, &version, request)
        .ok()
        .unwrap();
    let callee = route.route().provider();
    assert_eq!(callee.instance(), &provider_id);
    let provider_access = registry
        .authorize_core(callee, 1, "core.plugin.config.get")
        .ok()
        .unwrap();
    assert_eq!(
        registry
            .authorize_core(callee, 1, "core.storage.kv.get")
            .err(),
        Some(AccessError::Denied)
    );
    assert!(route.check_response(b"\xf5").is_ok());
    assert_eq!(
        route.check_response(b"\x01"),
        Err(AccessError::InvalidResponse)
    );

    for bad in [
        b"\xa2\x64city\x62NY\x64city\x62LA".as_slice(),
        b"\xa1\x64city\x62NY\x00",
        b"\xa1\x64city\x01",
    ] {
        assert_eq!(
            registry
                .route_custom(&caller_context, a, &version, bad)
                .err(),
            Some(AccessError::InvalidPayload)
        );
    }
    assert_eq!(
        registry
            .route_custom(&caller_context, a, &Version::new(2, 0, 0), request)
            .err(),
        Some(AccessError::SchemaVersion)
    );

    let new_provider = registry.register(admin, 1, added_api)?;
    registry.start(admin, &new_provider)?;
    registry.select(admin, &new_provider, owner)?;
    assert!(!provider_access.is_live());
    assert!(!route.route().is_live());
    assert_eq!(route.check_response(b"\xf5"), Err(AccessError::Expired));
    assert_eq!(
        registry
            .route_custom(&caller_context, b, &version, b"\x01")
            .err(),
        Some(AccessError::Denied)
    );
    let current_route = registry
        .route_custom(&caller_context, a, &version, request)
        .ok()
        .unwrap();
    assert!(current_route.route().is_live());
    registry.stop(admin, &caller)?;
    assert_eq!(
        current_route.check_response(b"\xf5"),
        Err(AccessError::Expired)
    );
    Ok(())
}

#[test]
fn restores_only_committed_packages_grants_and_bindings() -> Result<()> {
    use nelfie::plugin::{AccessError, Administrator, Binding, Registry};

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("plugins");
    let engine = nelfie::runtime::engine()?;
    let admin = Administrator::Guild(u64::MAX);
    let mut registry = Registry::open(&path, engine.clone(), Catalog::new()?)?;
    let wasm = plain(&format!(
        "{MANIFEST}use: [core.storage.kv.*, extension.lm.provider.list-models]\n"
    ));
    let caller = registry.register(admin, u64::MAX, &wasm)?;
    registry.approve(admin, &caller, "core.storage.kv.*", None)?;
    registry.revoke(admin, &caller, "core.storage.kv.set")?;
    let context = registry.start(admin, &caller)?;
    assert!(
        registry
            .register(admin, u64::MAX, plain("invalid: true"))
            .is_err()
    );
    let provider_wasm = fixture(
        "package test:fixture; world guest { export nelfie:api/lm-provider-catalog@0.2.0; }",
        &format!("{MANIFEST}provide: [extension.lm.provider.list-models]\n"),
    )?;
    let provider = registry.register(admin, u64::MAX, provider_wasm)?;
    registry.start(admin, &provider)?;
    registry.select(admin, &provider, Binding::LmProvider)?;
    let original = registry
        .route_typed(&context, "extension.lm.provider.list-models")
        .ok()
        .unwrap();
    assert_eq!(original.provider().instance(), &provider);
    assert!(Registry::open(&path, engine.clone(), Catalog::new()?).is_err());
    registry.register(
        admin,
        u64::MAX,
        zip(&[("new-name.wasm", &wasm), ("files/doc", b"persisted")])?,
    )?;
    assert!(!original.is_live());
    drop(registry);

    let mut reopened = Registry::open(&path, engine.clone(), Catalog::new()?)?;
    let restored = reopened
        .active_context(&caller)
        .expect("caller active on restart");
    assert_eq!(
        reopened
            .authorize_core(&context, u64::MAX, "core.storage.kv.get")
            .err(),
        Some(AccessError::Expired)
    );
    assert!(
        reopened
            .authorize_core(&restored, u64::MAX, "core.storage.kv.get")
            .is_ok()
    );
    assert_eq!(
        reopened
            .authorize_core(&restored, u64::MAX, "core.storage.kv.set")
            .err(),
        Some(AccessError::Denied)
    );
    assert_eq!(
        reopened
            .package(&restored)
            .ok()
            .unwrap()
            .files()
            .collect::<Vec<_>>(),
        vec![("doc", b"persisted".as_slice())]
    );
    let restored_route = reopened
        .route_typed(&restored, "extension.lm.provider.list-models")
        .ok()
        .unwrap();
    assert_eq!(restored_route.provider().instance(), &provider);

    reopened.unregister(admin, &provider)?;
    assert!(!restored_route.is_live());
    drop(reopened);
    let reopened = Registry::open(&path, engine, Catalog::new()?)?;
    let context = reopened.active_context(&caller).unwrap();
    assert!(reopened.active_context(&provider).is_none());
    assert_eq!(
        reopened
            .route_typed(&context, "extension.lm.provider.list-models")
            .err(),
        Some(AccessError::NotFound)
    );
    Ok(())
}

mod support;

#[tokio::test]
async fn active_guest_calls_its_own_typed_config_api() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let path = tempfile::tempdir()?;
    let database = path.path().join("plugins");
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(&database, engine.clone(), Catalog::new()?)?;
    let raw = support::build_component(Some("config_probe"))?;
    let mut granted = raw.clone();
    append_manifest(
        &mut granted,
        &format!("{MANIFEST}use: [core.plugin.config.get]\n"),
    );
    let mut undeclared = raw;
    append_manifest(&mut undeclared, MANIFEST);

    let admin = Administrator::Guild(1);
    let instance = registry.register(admin, 1, &granted)?;
    let other = registry.register(Administrator::Guild(2), 2, &granted)?;
    let denied = registry.register(admin, 1, undeclared)?;
    let good = serde_json::json!({ "route": "expected" });
    let wrong = serde_json::json!({ "route": "another guild" });
    registry.set_config(admin, &instance, &good)?;
    assert!(registry.set_config(admin, &other, &good).is_err());
    registry.set_config(Administrator::Guild(2), &other, &wrong)?;
    registry.set_config(admin, &denied, &good)?;

    let context = registry.start(admin, &instance)?;
    let context_denied = registry.start(admin, &denied)?;
    let context_wrong = registry.start(Administrator::Guild(2), &other)?;
    let registry = Arc::new(Mutex::new(registry));
    let running = RunningPlugin::launch(registry.clone(), context.clone()).await?;
    assert_eq!(running.context().instance(), &instance);
    assert!(
        RunningPlugin::launch(registry.clone(), context)
            .await
            .is_err()
    );
    let updated_context = {
        let mut registry = registry.lock().unwrap();
        let package = zip(&[("probe.wasm", &granted), ("files/readme.txt", b"updated")])?;
        assert_eq!(registry.register(admin, 1, package)?, instance);
        registry.start(admin, &instance)?
    };
    let updated = RunningPlugin::launch(registry.clone(), updated_context).await?;
    assert_eq!(updated.context().instance(), &instance);
    drop(updated);
    let denied_error = RunningPlugin::launch(registry.clone(), context_denied)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{denied_error:#}").contains("not-declared"),
        "{denied_error:#}"
    );
    let wrong_error = RunningPlugin::launch(registry.clone(), context_wrong)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{wrong_error:#}").contains("invalid-result"),
        "{wrong_error:#}"
    );
    let mut guard = registry.lock().unwrap();
    assert!(guard.active_context(&denied).is_none());
    assert!(guard.active_context(&other).is_none());
    guard.revoke(admin, &instance, "core.plugin.config.get")?;
    guard.stop(admin, &instance)?;
    let revoked = guard.start(admin, &instance)?;
    drop(guard);
    let revoked_error = RunningPlugin::launch(registry.clone(), revoked)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{revoked_error:#}").contains("permission-denied"),
        "{revoked_error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn guest_routes_typed_and_custom_calls_between_stores() -> Result<()> {
    use nelfie::plugin::{Administrator, Binding, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let path = tempfile::tempdir()?;
    let database = path.path().join("plugins");
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(&database, engine.clone(), Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let mut provider_wasm = support::build_component(Some("provider_probe"))?;
    let scope = "extension.custom.fixture.probe";
    append_manifest(
        &mut provider_wasm,
        &format!(
            "{MANIFEST}use: [core.plugin.config.get]\nprovide: [{scope}, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate, extension.lm.tool.list, extension.lm.tool.invoke]\ntools: [lookup]\ncustom_contracts:\n  {scope}: {{version: '1.0.0', request: 'request = uint', response: 'response = bool'}}\n"
        ),
    );
    let mut consumer_wasm = support::build_component(Some("consumer_probe"))?;
    append_manifest(
        &mut consumer_wasm,
        &format!(
            "{}use: [{scope}, core.plugin.config.get, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.tool.list, extension.lm.tool.invoke]\n",
            MANIFEST.replace("id: fixture", "id: consumer")
        ),
    );
    let provider_id = registry.register(admin, 1, provider_wasm)?;
    let consumer_id = registry.register(admin, 1, consumer_wasm)?;
    registry.select(admin, &provider_id, Binding::LmProvider)?;
    registry.select(admin, &provider_id, Binding::Custom("fixture".into()))?;
    registry.approve(admin, &consumer_id, scope, Some("1.0.0".parse()?))?;
    registry.set_tool_grants(
        admin,
        &consumer_id,
        &[("fixture".to_owned(), "lookup".to_owned())],
    )?;
    assert_eq!(
        registry.tool_grants(admin, &consumer_id)?,
        vec![("fixture".to_owned(), "lookup".to_owned())]
    );
    assert!(
        registry
            .set_tool_grants(
                Administrator::Guild(2),
                &consumer_id,
                &[("fixture".to_owned(), "lookup".to_owned())]
            )
            .is_err()
    );
    registry.set_config(
        admin,
        &provider_id,
        &serde_json::json!({ "route": "provider" }),
    )?;
    drop(registry);
    let mut registry = Registry::open(&database, engine, Catalog::new()?)?;
    assert_eq!(
        registry.tool_grants(admin, &consumer_id)?,
        vec![("fixture".to_owned(), "lookup".to_owned())]
    );
    let provider_context = registry.start(admin, &provider_id)?;
    let consumer_context = registry.start(admin, &consumer_id)?;

    let registry = Arc::new(Mutex::new(registry));
    let provider = RunningPlugin::launch(registry.clone(), provider_context).await?;
    let consumer = RunningPlugin::launch(registry.clone(), consumer_context).await?;
    assert_eq!(consumer.context().instance(), &consumer_id);

    let context = {
        let mut registry = registry.lock().unwrap();
        registry.set_config(
            admin,
            &provider_id,
            &serde_json::json!({ "route": "wrong" }),
        )?;
        registry.stop(admin, &consumer_id)?;
        registry.start(admin, &consumer_id)?
    };
    let error = RunningPlugin::launch(registry.clone(), context)
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("unsupported"), "{error:#}");

    let context = {
        let mut registry = registry.lock().unwrap();
        registry.revoke(admin, &provider_id, "core.plugin.config.get")?;
        registry.start(admin, &consumer_id)?
    };
    let error = RunningPlugin::launch(registry.clone(), context)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("permission-denied"),
        "{error:#}"
    );

    let context = {
        let mut registry = registry.lock().unwrap();
        registry.stop(admin, &provider_id)?;
        registry.start(admin, &consumer_id)?
    };
    let error = RunningPlugin::launch(registry, context)
        .await
        .err()
        .unwrap();
    assert!(format!("{error:#}").contains("not-found"), "{error:#}");
    drop(provider);
    Ok(())
}

#[tokio::test]
async fn guest_routes_lm_chat_sessions_between_stores() -> Result<()> {
    use nelfie::plugin::{Administrator, Binding, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    const SESSION_SCOPES: [&str; 5] = [
        "extension.lm.chat.session.create",
        "extension.lm.chat.session.fork",
        "extension.lm.chat.session.run-turn",
        "extension.lm.chat.session.cancel-turn",
        "extension.lm.chat.session.close",
    ];

    let directory = tempfile::tempdir()?;
    let database = directory.path().join("plugins");
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(&database, engine.clone(), Catalog::new()?)?;
    let admin = Administrator::Guild(1);

    let mut provider_wasm = support::build_component(Some("chat_session_provider_probe"))?;
    append_manifest(
        &mut provider_wasm,
        &format!(
            "{}provide: [{}]\n",
            MANIFEST.replace("id: fixture", "id: chat-provider"),
            SESSION_SCOPES.join(", ")
        ),
    );
    let mut consumer_wasm = support::build_component(Some("chat_session_consumer_probe"))?;
    append_manifest(
        &mut consumer_wasm,
        &format!(
            "{}use: [{}]\n",
            MANIFEST.replace("id: fixture", "id: consumer"),
            SESSION_SCOPES.join(", ")
        ),
    );

    let provider = registry.register(admin, 1, provider_wasm)?;
    let consumer = registry.register(admin, 1, consumer_wasm)?;
    registry.select(admin, &provider, Binding::LmChat)?;
    for scope in SESSION_SCOPES {
        registry.approve(admin, &consumer, scope, None)?;
    }
    let provider_context = registry.start(admin, &provider)?;
    let consumer_context = registry.start(admin, &consumer)?;
    let registry = Arc::new(Mutex::new(registry));

    let provider_plugin = RunningPlugin::launch(registry.clone(), provider_context).await?;
    let consumer_plugin = RunningPlugin::launch(registry, consumer_context).await?;
    assert_eq!(provider_plugin.context().instance(), &provider);
    assert_eq!(consumer_plugin.context().instance(), &consumer);
    drop(consumer_plugin);
    drop(provider_plugin);
    Ok(())
}

#[tokio::test]
async fn builtin_lm_chat_composes_provider_tools_and_commits_turns_transactionally() -> Result<()> {
    use nelfie::plugin::{Administrator, Binding, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    const CHAT_SCOPES: [&str; 5] = [
        "extension.lm.chat.session.create",
        "extension.lm.chat.session.fork",
        "extension.lm.chat.session.run-turn",
        "extension.lm.chat.session.cancel-turn",
        "extension.lm.chat.session.close",
    ];

    let directory = tempfile::tempdir()?;
    let database = directory.path().join("plugins");
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(&database, engine.clone(), Catalog::new()?)?;
    let admin = Administrator::Guild(1);

    let mut provider_wasm = support::build_component(Some("provider_probe"))?;
    append_manifest(
        &mut provider_wasm,
        &format!(
            "{MANIFEST}use: [core.plugin.config.get, extension.lm.tool.invoke]\nprovide: [extension.custom.fixture.probe, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate, extension.lm.tool.list, extension.lm.tool.invoke]\ntools: [lookup]\ncustom_contracts:\n  extension.custom.fixture.probe: {{version: '1.0.0', request: 'request = uint', response: 'response = bool'}}\n"
        ),
    );
    let mut chat_wasm = build_workspace_component("nelfie-lm-chat", "nelfie_lm_chat")?;
    append_manifest(
        &mut chat_wasm,
        include_str!("../plugins/lm-chat/manifest.yaml"),
    );
    let mut consumer_wasm = support::build_component(Some("chat_builtin_consumer_probe"))?;
    append_manifest(
        &mut consumer_wasm,
        &format!(
            "{}use: [{}]\n",
            MANIFEST.replace("id: fixture", "id: consumer"),
            CHAT_SCOPES.join(", ")
        ),
    );

    let provider = registry.register(admin, 1, provider_wasm)?;
    let chat = registry.register(admin, 1, chat_wasm)?;
    let consumer = registry.register(admin, 1, consumer_wasm)?;
    registry.set_config(
        admin,
        &provider,
        &serde_json::json!({
            "tool_attachments": true,
            "verify_tool_context": true,
        }),
    )?;
    registry.select(admin, &provider, Binding::LmProvider)?;
    registry.select(admin, &chat, Binding::LmChat)?;
    registry.set_tool_grants(admin, &chat, &[("fixture".to_owned(), "lookup".to_owned())])?;
    for scope in CHAT_SCOPES {
        registry.approve(admin, &consumer, scope, None)?;
    }

    let provider_context = registry.start(admin, &provider)?;
    let chat_context = registry.start(admin, &chat)?;
    let consumer_context = registry.start(admin, &consumer)?;
    let registry = Arc::new(Mutex::new(registry));
    let provider_plugin = RunningPlugin::launch(registry.clone(), provider_context)
        .await
        .context("launching the fixture LM provider")?;
    let chat_plugin = RunningPlugin::launch(registry.clone(), chat_context)
        .await
        .context("launching the built-in LM Chat plugin")?;
    let consumer_plugin = RunningPlugin::launch(registry, consumer_context)
        .await
        .context("launching the tool-context consumer probe")?;

    assert_eq!(provider_plugin.context().instance(), &provider);
    assert_eq!(chat_plugin.context().instance(), &chat);
    assert_eq!(consumer_plugin.context().instance(), &consumer);
    drop(consumer_plugin);
    drop(chat_plugin);
    drop(provider_plugin);
    Ok(())
}

#[tokio::test]
async fn openai_provider_uses_packaged_secret_configured_models_and_granted_wasi_http() -> Result<()>
{
    use nelfie::plugin::{Administrator, Binding, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let authority = listener.local_addr()?.to_string();
    let origin = format!("http://{authority}");
    let directory = tempfile::tempdir()?;
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(
        &directory.path().join("plugins"),
        engine.clone(),
        Catalog::new()?,
    )?;
    let admin = Administrator::Guild(1);

    let mut provider_wasm =
        build_workspace_component("nelfie-openai-provider", "nelfie_openai_provider")?;
    append_manifest(
        &mut provider_wasm,
        include_str!("../plugins/openai-provider/manifest.yaml"),
    );
    let provider_package = zip(&[
        ("openai-provider.wasm", &provider_wasm),
        ("files/secrets/openai_api_key", b"local-fixture-key"),
    ])?;
    let mut consumer_wasm = support::build_component(Some("openai_provider_probe"))?;
    append_manifest(
        &mut consumer_wasm,
        &format!(
            "{MANIFEST}use: [core.plugin.config.get, extension.lm.provider.list-models, extension.lm.provider.generate, extension.lm.provider.image.generate]\n"
        ),
    );

    let provider = registry.register(admin, 1, provider_package)?;
    let consumer = registry.register(admin, 1, consumer_wasm)?;
    registry.select(admin, &provider, Binding::LmProvider)?;
    registry.set_config(
        admin,
        &provider,
        &serde_json::json!({
            "base_url": format!("http://{authority}/v1"),
            "models": [
                {"id": "text-model", "tools": true, "structured_output": true, "image_input": true, "file_input": true},
                {"id": "image-model", "image_generation": true}
            ]
        }),
    )?;
    registry.set_config(
        admin,
        &consumer,
        &serde_json::json!({"expect_http_denial": true}),
    )?;
    let provider_context = registry.start(admin, &provider)?;
    let denied_context = registry.start(admin, &consumer)?;
    let registry = Arc::new(Mutex::new(registry));
    let provider_plugin = RunningPlugin::launch(registry.clone(), provider_context).await?;

    let denied = RunningPlugin::launch(registry.clone(), denied_context)
        .await
        .context("launching the denied OpenAI provider probe")?;
    drop(denied);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "an unapproved provider request reached the local HTTP server"
    );

    let success_context = {
        let mut registry = registry.lock().unwrap();
        registry.approve_http(Administrator::Bot, &provider, &[&origin])?;
        registry.set_config(
            admin,
            &consumer,
            &serde_json::json!({"expect_http_denial": false}),
        )?;
        registry.start(admin, &consumer)?
    };
    let fixture = tokio::spawn(async move {
        for index in 0..4 {
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
                .await
                .context("waiting for a local OpenAI API request")??;
            let mut headers = Vec::new();
            loop {
                let byte = tokio::time::timeout(Duration::from_secs(2), stream.read_u8())
                    .await
                    .context("waiting for HTTP request headers")??;
                headers.push(byte);
                ensure!(
                    headers.len() < 16 * 1024,
                    "HTTP request headers exceeded the limit"
                );
                if headers.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let header_text = std::str::from_utf8(&headers)?;
            let mut lines = header_text.lines();
            let request_line = lines.next().context("missing HTTP request line")?;
            let mut request_parts = request_line.split_whitespace();
            ensure!(
                request_parts.next() == Some("POST"),
                "provider did not use POST"
            );
            let path = request_parts.next().context("missing HTTP request path")?;
            let mut content_length = None;
            let mut authorization = None;
            for line in lines {
                if let Some(value) = line
                    .strip_prefix("content-length:")
                    .or_else(|| line.strip_prefix("Content-Length:"))
                {
                    content_length = Some(value.trim().parse::<usize>()?);
                }
                if line.to_ascii_lowercase().starts_with("authorization:") {
                    authorization = line.split_once(':').map(|(_, value)| value.trim());
                }
            }
            ensure!(
                authorization == Some("Bearer local-fixture-key"),
                "provider Authorization header was missing or incorrect"
            );
            let content_length = content_length.context("missing Content-Length")?;
            ensure!(
                content_length <= 1024 * 1024,
                "request body exceeded the fixture limit"
            );
            let mut body = vec![0; content_length];
            tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut body))
                .await
                .context("waiting for HTTP request body")??;
            let body: serde_json::Value = serde_json::from_slice(&body)?;

            let payload = match index {
                0 => {
                    ensure!(
                        path == "/v1/responses",
                        "unexpected function-call endpoint: {path}"
                    );
                    ensure!(body["model"] == "text-model", "wrong configured model");
                    ensure!(body["store"] == false && body["stream"] == false);
                    ensure!(
                        body["input"]
                            .as_array()
                            .is_some_and(|input| input.len() == 2)
                    );
                    ensure!(body["input"][0]["role"] == "developer");
                    ensure!(body["input"][1]["content"][0]["text"] == "test input");
                    ensure!(body["tools"][0]["name"] == "nelfie_tool_0");
                    ensure!(
                        body["tools"][0]["parameters"]["properties"]["query"]["type"] == "string"
                    );
                    ensure!(body["tool_choice"] == "auto");
                    serde_json::json!({
                        "status": "completed",
                        "model": "text-model",
                        "output": [{
                            "type": "function_call",
                            "call_id": "call-local-1",
                            "name": "nelfie_tool_0",
                            "arguments": "{\"query\":\"sample\"}"
                        }],
                        "usage": {"input_tokens": 10, "output_tokens": 2}
                    })
                }
                1 => {
                    ensure!(
                        path == "/v1/responses",
                        "unexpected structured-output endpoint: {path}"
                    );
                    ensure!(body["model"] == "text-model");
                    ensure!(
                        body.get("tools").is_none(),
                        "unexpected tools in structured-only request"
                    );
                    ensure!(body["text"]["format"]["type"] == "json_schema");
                    ensure!(body["text"]["format"]["strict"] == true);
                    ensure!(body["text"]["format"]["schema"]["required"][0] == "ok");
                    serde_json::json!({
                        "status": "completed",
                        "model": "text-model",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "output_text", "text": "{\"ok\":true}"}]
                        }],
                        "usage": {"input_tokens": 8, "output_tokens": 3}
                    })
                }
                2 => {
                    ensure!(
                        path == "/v1/images/generations",
                        "unexpected image endpoint: {path}"
                    );
                    ensure!(body["model"] == "image-model");
                    ensure!(body["prompt"] == "a tiny local fixture");
                    ensure!(body["size"] == "256x256");
                    ensure!(body["output_format"] == "png");
                    serde_json::json!({"data": [{"b64_json": "aW1hZ2U="}]})
                }
                3 => {
                    ensure!(
                        path == "/v1/responses",
                        "unexpected tool attachment endpoint: {path}"
                    );
                    ensure!(body["model"] == "text-model");
                    let tool_output = body["input"]
                        .as_array()
                        .and_then(|items| {
                            items
                                .iter()
                                .find(|item| item["type"] == "function_call_output")
                        })
                        .context("missing function output")?;
                    ensure!(tool_output["call_id"] == "call-image-1");
                    ensure!(
                        tool_output["output"][0]["text"]
                            == r#"{"status":"attached_to_next_request"}"#
                    );
                    ensure!(tool_output["output"][1]["type"] == "input_image");
                    ensure!(tool_output["output"][1]["detail"] == "auto");
                    ensure!(
                        tool_output["output"][1]["image_url"] == "data:image/png;base64,aW1hZ2U="
                    );
                    serde_json::json!({
                        "status": "completed",
                        "model": "text-model",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "output_text", "text": "tool image received"}]
                        }],
                        "usage": {"input_tokens": 2, "output_tokens": 1}
                    })
                }
                _ => unreachable!(),
            };
            let response = serde_json::to_vec(&payload)?;
            stream
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        response.len()
                    )
                    .as_bytes(),
                )
                .await?;
            stream.write_all(&response).await?;
        }
        Ok::<_, anyhow::Error>(())
    });

    let result = RunningPlugin::launch(registry, success_context)
        .await
        .context("launching the granted OpenAI provider probe");
    if let Err(error) = result {
        fixture.abort();
        return Err(error);
    }
    tokio::time::timeout(Duration::from_secs(2), fixture)
        .await
        .context("local OpenAI HTTP fixture timed out")???;
    drop(provider_plugin);
    Ok(())
}

#[tokio::test]
async fn builtin_time_tool_returns_clock_and_country_time_through_approved_lm_tool_route()
-> Result<()> {
    use nelfie::plugin::{Administrator, Catalog, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let directory = tempfile::tempdir()?;
    let engine = nelfie::runtime::engine()?;
    let admin = Administrator::Guild(1);
    let mut registry = Registry::open(
        &directory.path().join("plugins"),
        engine.clone(),
        Catalog::new()?,
    )?;

    let mut time_tool_wasm = build_workspace_component("nelfie-time-tool", "nelfie_time_tool")?;
    append_manifest(
        &mut time_tool_wasm,
        include_str!("../plugins/time-tool/manifest.yaml"),
    );
    let tool = registry.register(admin, 1, time_tool_wasm)?;

    let consumer_component = support::build_component(Some("time_tool_consumer_probe"))?;
    let mut allowed_wasm = consumer_component.clone();
    append_manifest(
        &mut allowed_wasm,
        &format!(
            "{}use: [core.plugin.config.get, core.wasi.clocks.system-clock.now, extension.lm.tool.list, extension.lm.tool.invoke]\n",
            MANIFEST.replace("id: fixture", "id: time-tool-consumer")
        ),
    );
    let mut denied_wasm = consumer_component;
    append_manifest(
        &mut denied_wasm,
        &format!(
            "{}use: [core.plugin.config.get, core.wasi.clocks.system-clock.now, extension.lm.tool.list]\n",
            MANIFEST.replace("id: fixture", "id: time-tool-denied-consumer")
        ),
    );
    let allowed = registry.register(admin, 1, allowed_wasm)?;
    let denied = registry.register(admin, 1, denied_wasm)?;
    registry.set_tool_grants(
        admin,
        &allowed,
        &[
            ("time-tool".to_owned(), "current-time".to_owned()),
            ("time-tool".to_owned(), "get-location-time".to_owned()),
        ],
    )?;
    registry.set_config(admin, &allowed, &serde_json::json!({"mode": "allowed"}))?;
    registry.set_config(admin, &denied, &serde_json::json!({"mode": "undeclared"}))?;

    let tool_context = registry.start(admin, &tool)?;
    let allowed_context = registry.start(admin, &allowed)?;
    let denied_context = registry.start(admin, &denied)?;
    let registry = Arc::new(Mutex::new(registry));
    let tool_plugin = RunningPlugin::launch(registry.clone(), tool_context).await?;
    let allowed_plugin = RunningPlugin::launch(registry.clone(), allowed_context).await?;
    let denied_plugin = RunningPlugin::launch(registry, denied_context).await?;

    drop(denied_plugin);
    drop(allowed_plugin);
    drop(tool_plugin);
    Ok(())
}

#[tokio::test]
async fn formatter_binding_routes_drafts_and_attachment_streams_between_wasm_plugins() -> Result<()>
{
    use nelfie::plugin::{Administrator, Binding, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let directory = tempfile::tempdir()?;
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(
        &directory.path().join("plugins"),
        engine.clone(),
        Catalog::new()?,
    )?;
    let admin = Administrator::Guild(1);

    let mut provider = support::build_component(Some("discord_format_provider_probe"))?;
    append_manifest(
        &mut provider,
        "manifest_version: 1\nplugin: {id: formatter, version: '1.0.0', name: Formatter}\nprovide: [extension.discord.format.message]\n",
    );
    let mut consumer = support::build_component(Some("discord_format_consumer_probe"))?;
    append_manifest(
        &mut consumer,
        "manifest_version: 1\nplugin: {id: formatter-consumer, version: '1.0.0', name: Formatter Consumer}\nuse: [extension.discord.format.message]\n",
    );

    let provider = registry.register(admin, 1, provider)?;
    let consumer = registry.register(admin, 1, consumer)?;
    registry.select(admin, &provider, Binding::Formatter)?;
    registry.approve(admin, &consumer, "extension.discord.format.message", None)?;
    let provider_context = registry.start(admin, &provider)?;
    let consumer_context = registry.start(admin, &consumer)?;
    let registry = Arc::new(Mutex::new(registry));
    let provider_plugin = RunningPlugin::launch(Arc::clone(&registry), provider_context).await?;
    let consumer_plugin = RunningPlugin::launch(registry, consumer_context).await?;

    assert_eq!(provider_plugin.context().instance(), &provider);
    assert_eq!(consumer_plugin.context().instance(), &consumer);
    drop(consumer_plugin);
    drop(provider_plugin);
    Ok(())
}

#[tokio::test]
async fn platform_api_persists_data_and_isolates_guilds() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let path = tempfile::tempdir()?;
    let database = path.path().join("plugins");
    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::open(&database, engine.clone(), Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let other_admin = Administrator::Guild(2);
    let mut wasm = support::build_component(Some("platform_probe"))?;
    append_manifest(
        &mut wasm,
        &format!(
            "{MANIFEST}use: [core.plugin.config.get, core.storage.kv.*, core.bot-control.guild.plugin.list, core.runtime.info.get]\n"
        ),
    );

    let fixture = registry.register(admin, 1, &wasm)?;
    registry.register(
        admin,
        1,
        plain(&MANIFEST.replace("id: fixture", "id: zulu")),
    )?;
    let other_guild = registry.register(other_admin, 2, &wasm)?;
    let different_hash = registry.register(
        admin,
        1,
        plain(&MANIFEST.replace("name: Fixture", "name: New version")),
    )?;
    // The new upload has its own disabled state. Remove it before checking a two-item page.
    assert!(registry.active_context(&different_hash).is_none());
    registry.unregister(admin, &different_hash)?;
    registry.register(
        other_admin,
        2,
        plain(&MANIFEST.replace("id: fixture", "id: foreign")),
    )?;

    registry.approve(admin, &fixture, "core.storage.kv.*", None)?;
    registry.approve(admin, &fixture, "core.bot-control.guild.plugin.list", None)?;
    registry.approve(other_admin, &other_guild, "core.storage.kv.get", None)?;
    registry.set_config(
        other_admin,
        &other_guild,
        &serde_json::json!({ "phase": "readonly" }),
    )?;
    let context = registry.start(admin, &fixture)?;
    let other_context = registry.start(other_admin, &other_guild)?;
    let registry = Arc::new(Mutex::new(registry));
    let running = RunningPlugin::launch(registry.clone(), context).await?;
    let other_running = RunningPlugin::launch(registry.clone(), other_context).await?;
    registry.lock().unwrap().set_config(
        admin,
        &fixture,
        &serde_json::json!({ "phase": "read" }),
    )?;
    drop(running);
    drop(other_running);
    drop(registry);

    // Model an offline backup: close the database, copy its files, then restore
    // the copy into a separate location before reopening the Registry.
    let backup = path.path().join("plugins-backup");
    std::fs::create_dir(&backup)?;
    for entry in std::fs::read_dir(&database)? {
        let entry = entry?;
        ensure!(
            entry.file_type()?.is_file(),
            "unexpected database subdirectory"
        );
        std::fs::copy(entry.path(), backup.join(entry.file_name()))?;
    }
    let restored_database = path.path().join("plugins-restored");
    std::fs::create_dir(&restored_database)?;
    for entry in std::fs::read_dir(&backup)? {
        let entry = entry?;
        ensure!(
            entry.file_type()?.is_file(),
            "unexpected backup subdirectory"
        );
        std::fs::copy(entry.path(), restored_database.join(entry.file_name()))?;
    }

    let registry = Arc::new(Mutex::new(Registry::open(
        &restored_database,
        engine,
        Catalog::new()?,
    )?));
    let restored = registry.lock().unwrap().active_context(&fixture).unwrap();
    let plugin = RunningPlugin::launch(registry.clone(), restored).await?;
    assert_eq!(plugin.context().instance(), &fixture);
    let other_context = registry
        .lock()
        .unwrap()
        .active_context(&other_guild)
        .unwrap();
    RunningPlugin::launch(registry.clone(), other_context).await?;

    registry
        .lock()
        .unwrap()
        .set_config(admin, &fixture, &serde_json::json!({}))?;
    let old_access = registry
        .lock()
        .unwrap()
        .authorize_core(plugin.context(), 1, "core.storage.kv.get")
        .map_err(|error| anyhow::anyhow!("authorize old generation: {error:?}"))?;
    let revised_package = zip(&[
        ("plugin.wasm", wasm.as_slice()),
        ("files/revision.txt", b"updated package"),
    ])?;
    let same_identity = registry
        .lock()
        .unwrap()
        .register(admin, 1, revised_package)?;
    assert_eq!(same_identity, fixture);
    assert!(!old_access.is_live());
    drop(plugin);

    let updated_context = registry.lock().unwrap().start(admin, &fixture)?;
    let updated_plugin = RunningPlugin::launch(registry.clone(), updated_context).await?;
    assert_eq!(updated_plugin.context().instance(), &fixture);
    let removal_access = registry
        .lock()
        .unwrap()
        .authorize_core(updated_plugin.context(), 1, "core.storage.kv.get")
        .map_err(|error| anyhow::anyhow!("authorize updated generation: {error:?}"))?;
    registry.lock().unwrap().unregister(admin, &fixture)?;
    assert!(!removal_access.is_live());
    assert!(registry.lock().unwrap().active_context(&fixture).is_none());
    drop(updated_plugin);
    drop(registry);

    let reopened = Registry::open(
        &restored_database,
        nelfie::runtime::engine()?,
        Catalog::new()?,
    )?;
    assert!(reopened.active_context(&fixture).is_none());
    Ok(())
}

#[tokio::test]
async fn plugin_runtime_enforces_linear_memory_limit() -> Result<()> {
    use anyhow::Context;
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let directory = tempfile::tempdir()?;
    let database = directory.path().join("plugins");
    let mut registry = Registry::open(&database, nelfie::runtime::engine()?, Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let mut wasm = support::build_component(Some("runtime_limits_probe"))?;
    append_manifest(
        &mut wasm,
        &format!("{MANIFEST}use: [core.plugin.config.get]\n"),
    );
    let identity = registry.register(admin, 1, &wasm)?;
    let registry = Arc::new(Mutex::new(registry));

    registry.lock().unwrap().set_config(
        admin,
        &identity,
        &serde_json::json!({ "case": "memory" }),
    )?;
    let context = registry.lock().unwrap().start(admin, &identity)?;
    let memory_probe = RunningPlugin::launch(registry.clone(), context)
        .await
        .context("the guest could not grow to the configured 256 MiB memory limit")?;
    drop(memory_probe);
    Ok(())
}

#[tokio::test]
async fn wasi_environment_stdio_clock_and_random_calls_require_their_exact_scope() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let engine = nelfie::runtime::engine()?;
    let admin = Administrator::Guild(1);
    let probe = support::build_component(Some("wasi_core_probe"))?;
    let scopes: Vec<_> = Catalog::new()?
        .scopes()
        .filter(|(scope, _)| scope.starts_with("core.wasi."))
        .map(|(scope, _)| scope.to_owned())
        .collect();
    let exercised: Vec<_> = scopes
        .iter()
        .filter(|scope| {
            scope.starts_with("core.wasi.cli.environment.")
                || matches!(
                    scope.as_str(),
                    "core.wasi.cli.stdin.read-via-stream"
                        | "core.wasi.cli.stdout.write-via-stream"
                        | "core.wasi.cli.stderr.write-via-stream"
                )
                || scope.starts_with("core.wasi.clocks.")
                || scope.starts_with("core.wasi.random.")
        })
        .cloned()
        .collect();
    assert_eq!(exercised.len(), 17);

    let denied_scopes: Vec<_> = exercised
        .iter()
        .filter(|scope| {
            scope.starts_with("core.wasi.cli.environment.")
                || scope.starts_with("core.wasi.clocks.")
                || scope.starts_with("core.wasi.random.")
                || matches!(
                    scope.as_str(),
                    "core.wasi.cli.stdin.read-via-stream"
                        | "core.wasi.cli.stdout.write-via-stream"
                        | "core.wasi.cli.stderr.write-via-stream"
                )
        })
        .cloned()
        .collect();
    assert_eq!(denied_scopes.len(), 17);

    for (index, denied_scope) in denied_scopes.iter().enumerate() {
        let granted_scopes = exercised
            .iter()
            .filter(|scope| *scope != denied_scope)
            .cloned()
            .collect::<Vec<_>>();
        let manifest = format!(
            "{}use: [{}]\n",
            MANIFEST.replace("id: fixture", &format!("id: wasi-deny-{index}")),
            granted_scopes.join(", ")
        );
        let mut wasm = probe.clone();
        append_manifest(&mut wasm, &manifest);
        let mut registry = Registry::in_memory(engine.clone(), Catalog::new()?)?;
        let id = registry.register(admin, 1, wasm)?;
        let context = registry.start(admin, &id)?;
        let registry = Arc::new(Mutex::new(registry));
        let error = RunningPlugin::launch(registry, context)
            .await
            .err()
            .unwrap_or_else(|| panic!("{denied_scope} unexpectedly succeeded"));
        let expected = match denied_scope.as_str() {
            "core.wasi.cli.stdin.read-via-stream"
            | "core.wasi.cli.stdout.write-via-stream"
            | "core.wasi.cli.stderr.write-via-stream" => "invalid-result".to_owned(),
            _ => format!("WASI operation denied for {denied_scope}"),
        };
        assert!(
            format!("{error:#}").contains(&expected),
            "expected {expected} for {denied_scope}, got {error:#}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn wasi_wait_and_stream_operations_stop_after_scope_revocation() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const PREOPENS: &str = "core.wasi.filesystem.preopens.get-directories";
    const OPEN: &str = "core.wasi.filesystem.types.descriptor.open-at";
    let cases = [
        (
            "clock",
            "core.wasi.clocks.monotonic-clock.wait-for",
            vec!["core.wasi.clocks.monotonic-clock.wait-for"],
        ),
        (
            "stdio",
            "core.wasi.cli.stdout.write-via-stream",
            vec!["core.wasi.cli.stdout.write-via-stream"],
        ),
        (
            "stderr",
            "core.wasi.cli.stderr.write-via-stream",
            vec!["core.wasi.cli.stderr.write-via-stream"],
        ),
        (
            "filesystem",
            "core.wasi.filesystem.types.descriptor.read-via-stream",
            vec![
                PREOPENS,
                OPEN,
                "core.wasi.filesystem.types.descriptor.read-via-stream",
            ],
        ),
    ];
    let engine = nelfie::runtime::engine()?;
    let registry = Registry::in_memory(engine, Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let probe = support::build_component(Some("wasi_revoke_probe"))?;
    let registry = Arc::new(Mutex::new(registry));

    for (index, (mode, denied_scope, granted_scopes)) in cases.into_iter().enumerate() {
        let manifest = format!(
            "{}use: [core.plugin.config.get, {}]\n",
            MANIFEST.replace("id: fixture", &format!("id: revoke-{index}")),
            granted_scopes.join(", ")
        );
        let mut wasm = probe.clone();
        append_manifest(&mut wasm, &manifest);
        let package = zip(&[("probe.wasm", &wasm), ("files/data.bin", b"held")])?;
        let context = {
            let mut registry = registry.lock().unwrap();
            let id = registry.register(admin, 1, package)?;
            registry.set_config(admin, &id, &serde_json::json!({"mode": mode}))?;
            registry.start(admin, &id)?
        };
        let id = context.instance().clone();
        let launch = tokio::spawn(RunningPlugin::launch(registry.clone(), context));

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !launch.is_finished(),
            "{denied_scope} probe finished before its grant was revoked"
        );
        registry.lock().unwrap().revoke(admin, &id, denied_scope)?;
        let result = tokio::time::timeout(Duration::from_secs(2), launch).await??;

        match mode {
            "clock" => {
                let error = result
                    .err()
                    .unwrap_or_else(|| panic!("{denied_scope} wait was not interrupted"));
                assert!(
                    format!("{error:#}").contains("WASI clock wait cancelled"),
                    "{error:#}"
                );
            }
            "stdio" | "stderr" | "filesystem" => {
                let plugin = result.unwrap_or_else(|error| panic!("{error:#}"));
                assert_eq!(plugin.context().instance(), &id);
                drop(plugin);
            }
            _ => unreachable!(),
        }
    }

    Ok(())
}

#[tokio::test]
async fn wasi_exit_calls_are_scope_checked_before_the_exit_trap() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let engine = nelfie::runtime::engine()?;
    let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let probe = support::build_component(Some("exit_probe"))?;
    let mut granted = probe.clone();
    append_manifest(
        &mut granted,
        &format!("{MANIFEST}use: [core.plugin.config.get, core.wasi.cli.exit.exit-with-code]\n"),
    );
    let mut denied = probe;
    append_manifest(
        &mut denied,
        &format!("{MANIFEST}use: [core.plugin.config.get]\n"),
    );
    let mut zero_exit = support::build_component(Some("exit_probe"))?;
    append_manifest(
        &mut zero_exit,
        &format!("{MANIFEST}use: [core.plugin.config.get, core.wasi.cli.exit.exit]\n"),
    );
    let granted = registry.register(admin, 1, &granted)?;
    let denied_id = registry.register(admin, 1, &denied)?;
    let zero_exit = registry.register(admin, 1, &zero_exit)?;
    registry.set_config(admin, &zero_exit, &serde_json::json!({"mode": "exit"}))?;
    let granted = registry.start(admin, &granted)?;
    let denied = registry.start(admin, &denied_id)?;
    let zero_exit = registry.start(admin, &zero_exit)?;
    let registry = Arc::new(Mutex::new(registry));

    let exit = RunningPlugin::launch(registry.clone(), granted)
        .await
        .err()
        .unwrap();
    assert!(format!("{exit:#}").contains("23"), "{exit:#}");
    let denied = RunningPlugin::launch(registry.clone(), denied)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{denied:#}")
            .contains("WASI operation denied for core.wasi.cli.exit.exit-with-code"),
        "{denied:#}"
    );
    let zero_exit = RunningPlugin::launch(registry.clone(), zero_exit)
        .await
        .err()
        .unwrap();
    assert!(format!("{zero_exit:#}").contains("0"), "{zero_exit:#}");

    let denied_exit = {
        let mut registry = registry.lock().unwrap();
        registry.set_config(admin, &denied_id, &serde_json::json!({"mode": "exit"}))?;
        registry.start(admin, &denied_id)?
    };
    let denied_exit = RunningPlugin::launch(registry, denied_exit)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{denied_exit:#}").contains("WASI operation denied for core.wasi.cli.exit.exit"),
        "{denied_exit:#}"
    );
    Ok(())
}

#[tokio::test]
async fn guest_package_preopen_is_private_read_only_and_scope_checked() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};

    let engine = nelfie::runtime::engine()?;
    let filesystem_scopes: Vec<_> = Catalog::new()?
        .scopes()
        .filter(|(scope, _)| scope.starts_with("core.wasi.filesystem."))
        .map(|(scope, _)| scope.to_owned())
        .collect();
    assert_eq!(filesystem_scopes.len(), 8);
    let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let probe = support::build_component(Some("package_fs_probe"))?;
    let mut granted = probe.clone();
    append_manifest(
        &mut granted,
        &format!("{MANIFEST}use: [core.wasi.filesystem.*]\n"),
    );
    let packed = zip(&[
        ("probe.wasm", &granted),
        ("files/nested/data.bin", b"packaged"),
    ])?;
    let active = registry.register(admin, 1, packed)?;
    let same_hash_other_guild = registry.register(Administrator::Guild(2), 2, &granted)?;
    let ok_context = registry.start(admin, &active)?;
    let no_files_context = registry.start(Administrator::Guild(2), &same_hash_other_guild)?;
    let mut denied_contexts = Vec::new();
    for (index, denied_scope) in filesystem_scopes.iter().enumerate() {
        let use_scopes = filesystem_scopes
            .iter()
            .filter(|scope| *scope != denied_scope)
            .cloned()
            .collect::<Vec<_>>();
        let manifest = format!(
            "{}use: [{}]\n",
            MANIFEST.replace("id: fixture", &format!("id: fs-deny-{index}")),
            use_scopes.join(", ")
        );
        let mut wasm = probe.clone();
        append_manifest(&mut wasm, &manifest);
        let package = zip(&[
            ("probe.wasm", wasm.as_slice()),
            ("files/nested/data.bin", b"packaged"),
        ])?;
        let id = registry.register(admin, 1, package)?;
        denied_contexts.push((denied_scope.clone(), registry.start(admin, &id)?));
    }
    let registry = Arc::new(Mutex::new(registry));
    let plugin = RunningPlugin::launch(registry.clone(), ok_context).await?;
    assert_eq!(plugin.context().instance(), &active);
    let no_files = RunningPlugin::launch(registry.clone(), no_files_context)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{no_files:#}").contains("not-found"),
        "{no_files:#}"
    );

    for (denied_scope, context) in denied_contexts {
        let error = RunningPlugin::launch(registry.clone(), context)
            .await
            .err()
            .unwrap_or_else(|| panic!("{denied_scope} unexpectedly succeeded"));
        let error = format!("{error:#}");
        let expected = match denied_scope.as_str() {
            "core.wasi.filesystem.preopens.get-directories" => {
                format!("WASI operation denied for {denied_scope}")
            }
            "core.wasi.filesystem.types.descriptor.stat-at" => "not-found".to_owned(),
            "core.wasi.filesystem.types.descriptor.read-via-stream" => {
                "permission-denied".to_owned()
            }
            _ => "invalid-result".to_owned(),
        };
        assert!(
            error.contains(&expected),
            "expected {expected} for {denied_scope}, got {error}"
        );
    }

    let revoked = {
        let mut registry = registry.lock().unwrap();
        registry.revoke(
            admin,
            &active,
            "core.wasi.filesystem.types.descriptor.read-via-stream",
        )?;
        registry.stop(admin, &active)?;
        registry.start(admin, &active)?
    };
    let error = RunningPlugin::launch(registry, revoked)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("permission-denied"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn wasi_http_roundtrip_enforces_scopes_and_origins() -> Result<()> {
    use nelfie::plugin::{Administrator, Registry, RunningPlugin};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SEND: &str = "core.wasi.http.client.send";
    let engine = nelfie::runtime::engine()?;
    let http_type_scopes: Vec<_> = Catalog::new()?
        .scopes()
        .filter(|(scope, _)| scope.starts_with("core.wasi.http.types."))
        .map(|(scope, _)| scope.to_owned())
        .collect();
    assert_eq!(http_type_scopes.len(), 35);
    let mut registry = Registry::in_memory(engine, Catalog::new()?)?;
    let admin = Administrator::Guild(1);
    let bytes = support::build_component(Some("http_core_probe"))?;
    let mut wasm = bytes.clone();
    append_manifest(
        &mut wasm,
        &format!("{MANIFEST}use: [core.plugin.config.get, core.wasi.http.types.*, {SEND}]\n"),
    );
    let mut ungranted = bytes.clone();
    append_manifest(
        &mut ungranted,
        &format!(
            "{MANIFEST}use: [core.plugin.config.get, core.wasi.http.types.fields.constructor]\n"
        ),
    );
    let id = registry.register(admin, 1, &wasm)?;
    let consumer_id = registry.register(Administrator::Guild(2), 2, &wasm)?;
    let independent_id = registry.register(Administrator::Guild(3), 3, &wasm)?;
    let ungranted = registry.register(admin, 1, ungranted)?;
    registry.set_config(admin, &id, &serde_json::json!({"mode": "types"}))?;
    registry.set_config(
        Administrator::Guild(2),
        &consumer_id,
        &serde_json::json!({"mode": "types"}),
    )?;
    registry.set_config(admin, &ungranted, &serde_json::json!({"mode": "types"}))?;
    let typed = registry.start(admin, &id)?;
    let missing = registry.start(admin, &ungranted)?;
    let registry = Arc::new(Mutex::new(registry));
    RunningPlugin::launch(registry.clone(), typed).await?;
    let error = RunningPlugin::launch(registry.clone(), missing)
        .await
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("core.wasi.http.types.fields.append"),
        "{error:#}"
    );

    for (index, denied_scope) in http_type_scopes.iter().enumerate() {
        let granted_scopes = http_type_scopes
            .iter()
            .filter(|scope| *scope != denied_scope)
            .cloned()
            .collect::<Vec<_>>();
        let manifest = format!(
            "{}use: [core.plugin.config.get, {}]\n",
            MANIFEST.replace("id: fixture", &format!("id: http-types-deny-{index}")),
            granted_scopes.join(", ")
        );
        let mut wasm = bytes.clone();
        append_manifest(&mut wasm, &manifest);
        let context = {
            let mut registry = registry.lock().unwrap();
            let id = registry.register(admin, 1, wasm)?;
            registry.set_config(admin, &id, &serde_json::json!({"mode": "types"}))?;
            registry.start(admin, &id)?
        };
        let error = RunningPlugin::launch(registry.clone(), context)
            .await
            .err()
            .unwrap_or_else(|| panic!("{denied_scope} unexpectedly succeeded"));
        assert!(
            format!("{error:#}").contains(&format!("WASI operation denied for {denied_scope}")),
            "expected {denied_scope}, got {error:#}"
        );
    }

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let authority = listener.local_addr()?.to_string();
    let origin = format!("http://{authority}");
    let unapproved_listener = TcpListener::bind("127.0.0.1:0").await?;
    let unapproved_authority = unapproved_listener.local_addr()?.to_string();
    let run = |mode: &str| -> Result<_> {
        let mut registry = registry.lock().unwrap();
        registry.set_config(
            admin,
            &id,
            &serde_json::json!({
                "authority": if mode == "wrong-origin" {
                    &unapproved_authority
                } else {
                    &authority
                },
                "mode": mode
            }),
        )?;
        registry.start(admin, &id)
    };
    RunningPlugin::launch(registry.clone(), run("denied")?).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    {
        let mut registry = registry.lock().unwrap();
        assert!(registry.approve_http(admin, &id, &[&origin]).is_err());
        registry.approve_http(Administrator::Bot, &id, &["https://127.0.0.1"])?;
    }
    RunningPlugin::launch(registry.clone(), run("denied")?).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    registry
        .lock()
        .unwrap()
        .approve_http(Administrator::Bot, &id, &[&origin])?;
    registry
        .lock()
        .unwrap()
        .approve_http(Administrator::Bot, &independent_id, &[&origin])?;
    RunningPlugin::launch(registry.clone(), run("wrong-origin")?).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), unapproved_listener.accept())
            .await
            .is_err()
    );
    let cross_guild_denied = {
        let mut registry = registry.lock().unwrap();
        registry.set_config(
            Administrator::Guild(2),
            &consumer_id,
            &serde_json::json!({"authority": authority, "mode": "denied"}),
        )?;
        registry.start(Administrator::Guild(2), &consumer_id)?
    };
    RunningPlugin::launch(registry.clone(), cross_guild_denied).await?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err(),
        "Guild 2 reused Guild 1's HTTP approval"
    );
    registry
        .lock()
        .unwrap()
        .approve_http(Administrator::Bot, &consumer_id, &[&origin])?;

    let redirect = TcpListener::bind("127.0.0.1:0").await?;
    let location = format!("http://{}/next", redirect.local_addr()?);
    registry.lock().unwrap().approve_http(
        Administrator::Bot,
        &id,
        &[&origin, &location.split_once("/next").unwrap().0],
    )?;

    for (mode, headers, body) in [
        (
            "ok",
            "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nx-probe: ok\r\n\r\n".to_owned(),
            Some("nelfie"),
        ),
        (
            "redirect",
            format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 6\r\nx-probe: ok\r\n\r\n"
            ),
            Some("nelfie"),
        ),
        (
            "oversize",
            "HTTP/1.1 200 OK\r\nContent-Length: 16777217\r\n\r\n".to_owned(),
            None,
        ),
        ("timeout", String::new(), None),
        (
            "slow",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nx-probe: ok\r\n\r\n".to_owned(),
            Some("x"),
        ),
        (
            "drop",
            "HTTP/1.1 200 OK\r\nContent-Length: 16000\r\nx-probe: ok\r\n\r\n".to_owned(),
            Some("x"),
        ),
        (
            "consumer-revoked",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nx-probe: ok\r\n\r\n".to_owned(),
            Some("1\r\nx\r\n"),
        ),
        (
            "revoked",
            "HTTP/1.1 200 OK\r\nContent-Length: 16000\r\nx-probe: ok\r\n\r\n".to_owned(),
            Some("x"),
        ),
    ] {
        let context = if mode == "consumer-revoked" {
            let mut registry = registry.lock().unwrap();
            registry.set_config(
                Administrator::Guild(2),
                &consumer_id,
                &serde_json::json!({"authority": authority, "mode": mode}),
            )?;
            registry.start(Administrator::Guild(2), &consumer_id)?
        } else {
            run(mode)?
        };
        let guest = tokio::spawn(RunningPlugin::launch(registry.clone(), context));
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .map_err(|error| anyhow::anyhow!("waiting for {mode} probe request: {error}"))??;
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let byte = tokio::time::timeout(Duration::from_secs(2), stream.read_u8())
                .await
                .map_err(|error| anyhow::anyhow!("reading {mode} probe request: {error}"))??;
            request.push(byte);
            anyhow::ensure!(request.len() < 4096, "request headers exceed fixture limit");
        }
        assert!(request.starts_with(b"GET /probe HTTP/1.1\r\n"));
        if !headers.is_empty() {
            stream.write_all(headers.as_bytes()).await?;
        }
        if mode == "slow" {
            stream.write_all(b"x").await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = stream.write_all(b"y").await;
        } else if let Some(body) = body {
            stream.write_all(body.as_bytes()).await?;
        }
        if mode == "revoked" {
            registry
                .lock()
                .unwrap()
                .revoke(Administrator::Bot, &id, SEND)?;
        }
        if mode == "consumer-revoked" {
            tokio::time::sleep(Duration::from_millis(50)).await;
            registry.lock().unwrap().revoke(
                Administrator::Bot,
                &consumer_id,
                "core.wasi.http.types.response.consume-body",
            )?;
        }
        let guest = tokio::time::timeout(Duration::from_secs(3), guest).await??;
        if let Err(error) = guest {
            return Err(error.context(format!("HTTP fixture failed in {mode} mode")));
        }
        if matches!(
            mode,
            "drop" | "revoked" | "consumer-revoked" | "timeout" | "slow" | "oversize"
        ) {
            let closed =
                tokio::time::timeout(Duration::from_secs(2), stream.read(&mut [0])).await?;
            assert!(
                matches!(closed, Ok(0)) || closed.is_err(),
                "connection stayed open in {mode} mode"
            );
        }
    }
    registry
        .lock()
        .unwrap()
        .approve_http(Administrator::Bot, &id, &[&origin])?;
    async fn read_probe_request(stream: &mut tokio::net::TcpStream) -> Result<()> {
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let byte = tokio::time::timeout(Duration::from_secs(2), stream.read_u8()).await??;
            request.push(byte);
            anyhow::ensure!(request.len() < 4096, "request headers exceed fixture limit");
        }
        anyhow::ensure!(
            request.starts_with(b"GET /probe HTTP/1.1\r\n"),
            "unexpected HTTP probe request"
        );
        Ok(())
    }

    let capacity = {
        let mut registry = registry.lock().unwrap();
        registry.set_config(
            admin,
            &id,
            &serde_json::json!({"authority": authority, "mode": "capacity"}),
        )?;
        registry.start(admin, &id)?
    };
    let capacity = tokio::spawn(RunningPlugin::launch(registry.clone(), capacity));
    let mut held = Vec::new();
    for _ in 0..4 {
        let accepted = match tokio::time::timeout(Duration::from_secs(2), listener.accept()).await {
            Ok(accepted) => accepted?,
            Err(error) if capacity.is_finished() => {
                let result = capacity.await?;
                result.map_err(|error| {
                    anyhow::anyhow!("capacity guest failed before four requests: {error:#}")
                })?;
                return Err(anyhow::anyhow!(
                    "capacity guest finished before opening four requests ({error})"
                ));
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "waiting for one of four capacity requests: {error}"
                ));
            }
        };
        let (mut stream, _) = accepted;
        read_probe_request(&mut stream).await?;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 16000\r\nx-probe: ok\r\n\r\nx")
            .await?;
        held.push(stream);
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err(),
        "the saturated instance opened a fifth transfer"
    );

    let consumer = {
        let mut registry = registry.lock().unwrap();
        registry.set_config(
            Administrator::Guild(3),
            &independent_id,
            &serde_json::json!({"authority": authority, "mode": "ok"}),
        )?;
        registry.start(Administrator::Guild(3), &independent_id)?
    };
    let consumer = tokio::spawn(RunningPlugin::launch(registry.clone(), consumer));
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
        .await
        .map_err(|error| anyhow::anyhow!("waiting for the second Instance request: {error}"))??;
    read_probe_request(&mut stream).await?;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nx-probe: ok\r\n\r\nnelfie")
        .await?;
    let consumer_result = tokio::time::timeout(Duration::from_secs(2), consumer).await??;
    consumer_result?;

    for stream in &mut held {
        stream.write_all(&vec![b'y'; 15_999]).await?;
    }

    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(4), listener.accept())
        .await
        .map_err(|error| anyhow::anyhow!("waiting for the saturated instance retry: {error}"))??;
    read_probe_request(&mut stream).await?;
    stream
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nx-probe: ok\r\n\r\nnelfie")
        .await?;
    let capacity_result = tokio::time::timeout(Duration::from_secs(3), capacity)
        .await
        .map_err(|error| anyhow::anyhow!("waiting for the capacity guest to finish: {error}"))??;
    capacity_result.map_err(|error| anyhow::anyhow!("capacity guest failed: {error:#}"))?;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), redirect.accept())
            .await
            .is_err()
    );
    Ok(())
}
