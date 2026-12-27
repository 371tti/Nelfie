//! An operation unknown to the bot at build time, exercised through a real WASI guest.
use anyhow::Result;
use axum::{
    Json, Router,
    http::HeaderMap,
    routing::{get, post},
};
use nelfie::{
    App, Reply,
    app::{Change, Delivery, Origin},
    author, package,
    policy::OfficialHost,
    registry::Selection,
    runtime::Runtime,
    services::Services,
};
use serde_json::{Value, json};
use std::{fs, time::Duration};
use tokio::{sync::mpsc, time::timeout};

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn grants_are_command_specific_and_disabling_cancels_inflight_operations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("example");
    author::new(&project)?;
    fs::write(
        project.join("src/lib.rs"),
        r#"
    #[nelfie_sdk::plugin]
    mod commands {
        use nelfie_sdk::{Context, CommandResponse};
        /// Request a file.
        #[command(uses="official.example.file")]
        fn fetch(ctx:&Context, #[arg("source")] source:String) -> Result<CommandResponse,String> {
            ctx.attachment("official.example.file", &std::collections::BTreeMap::from([("source",source)]))
        }
        /// Try to use another command's grant.
        #[command]
        fn other(ctx:&Context) -> Result<CommandResponse,String> {
            ctx.attachment("official.example.file", &std::collections::BTreeMap::from([("source","bad")]))
        }
    }"#,
    )?;
    let package = package::pack(&Runtime::new()?, &author::build(&project)?, None)?;
    let digest = package::digest(&package);
    let origin = "https://registry.example/";
    let approved = temp.path().join("approvals.json");
    fs::write(
        &approved,
        json!([{"registry":origin,"publisher":"dev","digest":digest}]).to_string(),
    )?;
    let (sent, mut calls) = mpsc::unbounded_channel();
    let catalog = get(|| async {
        Json(json!({
            "official.example.file": {
                "description": "Test", "media": "text/plain", "filename": "proof.txt"
            }
        }))
    });
    let file = post(
        move |headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["x-nelfie-guild"], "42");
            assert_eq!(headers["x-nelfie-plugin"], "example");
            assert_eq!(
                headers["authorization"],
                format!("Bearer {}", "x".repeat(32))
            );
            sent.send(body["source"].clone()).unwrap();
            if body["source"] == "slow" {
                std::future::pending::<()>().await;
            }
            ([("content-type", "text/plain")], "proof")
        },
    );
    let router = Router::new()
        .route("/v1/operations", catalog)
        .route("/v1/call/official.example.file", file);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let host = OfficialHost::new(Services::connect(&url, "x".repeat(32)).await?, &approved)?;
    let app = App::open(
        temp.path().join("bot"),
        &[42],
        false,
        nelfie::policy::HostPolicy {
            official: Some(host),
            ..Default::default()
        },
    )?;
    let delivery = Delivery::Registry {
        origin: origin.into(),
        selection: Selection {
            id: "example".into(),
            version: "0.1.0".parse()?,
            digest,
            publisher: "dev".into(),
        },
        grants: ["official.example.file".into()].into(),
    };
    app.install(
        42,
        &app.view(42)?.revision,
        &package,
        delivery,
        Default::default(),
        Default::default(),
    )?;
    let change = |op| app.change(42, &app.view(42)?.revision, "example", op);
    change(Change::Enable)?;
    let run = |command: &'static str, source: Option<&'static str>| {
        let app = app.clone();
        async move {
            let revision = app.view(42)?.revision;
            let args = source
                .map(|s| [("source".into(), s.into())].into())
                .unwrap_or_default();
            app.run(
                42,
                Origin::Web {
                    session: "guest".into(),
                    revision: &revision,
                },
                command,
                args,
            )
            .await
        }
    };
    assert!(run("other", None).await.is_err());
    let pending = tokio::spawn(run("fetch", Some("slow")));
    assert_eq!(
        timeout(Duration::from_secs(3), calls.recv()).await?,
        Some(json!("slow"))
    );
    change(Change::Disable)?;
    assert!(timeout(Duration::from_secs(2), pending).await??.is_err());
    change(Change::Enable)?;
    let Reply::Attachments(files) = run("fetch", Some("now")).await? else {
        panic!("expected attachment")
    };
    let [file] = files.as_slice() else { panic!() };
    assert_eq!(file.filename, "proof.txt");
    assert_eq!(file.bytes, b"proof");
    assert_eq!(calls.try_recv()?, json!("now"));
    let cmds = app.discord_commands(42);
    let origin = Origin::Discord {
        can_manage: false,
        channel: 100,
        user: 1,
        source: &cmds[0].1,
        elapsed: 0,
        attachment_limit: 2,
    };
    assert!(
        app.run(
            42,
            origin,
            "fetch",
            [("source".into(), "big".into())].into()
        )
        .await
        .is_err()
    );
    assert_eq!(calls.try_recv()?, json!("big"));
    // Files held by the sender still count after the Wasm store has been dropped.
    let other = run("fetch", Some("second")).await?;
    assert_eq!(calls.try_recv()?, json!("second"));
    assert!(run("fetch", Some("blocked")).await.is_err());
    assert!(calls.try_recv().is_err());
    drop(other);
    run("fetch", Some("released")).await?;
    assert_eq!(calls.try_recv()?, json!("released"));
    server.abort();
    Ok(())
}
