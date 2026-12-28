use super::*;
use crate::discord::{definitions, respond};
use serde_json::json;
use tokio::sync::mpsc;
use twilight_util::builder::command::CommandBuilder;

use twilight_model::application::command::CommandType;

#[tokio::test]
async fn global_sync_replaces_legacy_commands_and_exposes_only_guild_helpers() -> Result<()> {
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, post},
    };
    let temp = tempfile::tempdir()?;
    let app = App::open(temp.path().into(), &[10], true, Default::default())?;
    let (out, mut replies) = mpsc::channel(1);
    let api = Router::new()
        .route(
            "/api/v10/applications/1/commands",
            get(|| async {
                Json(vec![
                    CommandBuilder::new("plugin", "old", CommandType::ChatInput).build(),
                ])
            })
            .put(|Json(mut commands): Json<Vec<Command>>| async move {
                assert_eq!(commands.len(), 2);
                for (index, cmd) in commands.iter_mut().enumerate() {
                    assert_eq!(
                    cmd.contexts.as_deref(),
                    Some(
                        &[twilight_model::application::interaction::InteractionContextType::Guild]
                            [..]
                    )
                );
                    cmd.id = Some(Id::new(100 + index as u64));
                }
                Json(commands)
            }),
        )
        .route(
            "/api/v10/interactions/{id}/test/callback",
            post(move |Json(body): Json<serde_json::Value>| async move {
                out.send(body).await.unwrap();
                StatusCode::NO_CONTENT
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client = Client::builder()
        .proxy(listener.local_addr()?.to_string(), true)
        .ratelimiter(None)
        .build();
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let routes = reconcile(
        &client,
        Id::new(1),
        None,
        &crate::discord::global::definitions(),
    )
    .await?;
    assert_eq!(
        routes.registered,
        HashMap::from([(100, "web".into()), (101, "plugins".into())])
    );
    let http = Arc::new(client);
    for (id, name, expected) in [
        ("100", "web", "https://bot.example/guilds/10"),
        ("101", "plugins", "導入済みのプラグインはありません"),
    ] {
        let event = serde_json::from_value(json!({
            "id":id, "application_id":"1", "guild_id":"10", "type":2, "version":1,
            "attachment_size_limit":10485760, "authorizing_integration_owners":{"0":"10"}, "token":"test",
            "data":{"id":id, "name":name, "type":1},
            "user":{"id":"42","username":"test","discriminator":"0","avatar":null}
        }))?;
        respond(
            app.clone(),
            http.clone(),
            event,
            false,
            "https://bot.example",
        )
        .await?;
        let body = replies.try_recv()?;
        assert_eq!(body["type"], 4);
        assert_eq!(body["data"]["flags"], 64);
        assert!(
            body["data"]["embeds"][0]["description"]
                .as_str()
                .unwrap()
                .contains(expected)
        );
    }
    server.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn test_commands_replace_stale_definitions_and_keep_private_responses() -> Result<()> {
    use crate::{
        app::{Change, Delivery},
        author, package,
        runtime::Runtime,
    };
    use axum::{
        Json, Router,
        http::StatusCode,
        routing::{get, patch, post},
    };
    let temp = tempfile::tempdir()?;
    let app = App::open(temp.path().into(), &[10], true, Default::default())?;
    let bytes = package::pack(
        &Runtime::new()?,
        &author::build(std::path::Path::new("plugins/ping"))?,
        None,
    )?;
    app.install(
        10,
        &app.view(10)?.revision,
        &bytes,
        Delivery::Local {
            digest: package::digest(&bytes),
            grants: Default::default(),
        },
        BTreeMap::new(),
        Default::default(),
    )?;
    app.change(10, &app.view(10)?.revision, "ping", Change::Enable)?;
    let status = || -> Result<Registration> {
        Ok(app
            .view(10)?
            .plugins
            .remove(0)
            .discord
            .remove("ping")
            .unwrap())
    };
    assert!(matches!(status()?, Registration::Pending));
    let mut existing = CommandBuilder::new("ping", "以前の説明", CommandType::ChatInput).build();
    existing.id = Some(Id::new(12));
    existing.guild_id = Some(Id::new(10));
    let (out, mut replies) = mpsc::channel(1);
    let api = Router::new()
        .route(
            "/api/v10/applications/1/guilds/10/commands",
            get(move || async move { Json(vec![existing]) }).put(
                |Json(mut commands): Json<Vec<Command>>| async move {
                    if let Some(ping) = commands.first_mut() {
                        assert_eq!(ping.name, "ping");
                        assert_ne!(ping.description, "以前の説明");
                        ping.id = Some(Id::new(12));
                        ping.guild_id = Some(Id::new(10));
                    }
                    Json(commands)
                },
            ),
        )
        .route(
            "/api/v10/interactions/99/test/callback",
            post(|Json(body): Json<serde_json::Value>| async move {
                assert_eq!(body["type"], 5);
                assert_eq!(body["data"]["flags"], 64);
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/api/v10/webhooks/1/test/messages/@original",
            patch(move |Json(body): Json<serde_json::Value>| async move {
                out.send(
                    body["embeds"][0]["description"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
                .await
                .unwrap();
                StatusCode::OK
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let client = Arc::new(
        Client::builder()
            .proxy(listener.local_addr()?.to_string(), true)
            .ratelimiter(None)
            .build(),
    );
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let id = Id::new(1);
    let mut updates = app.command_updates(10);
    let initial = updates.borrow_and_update().clone();
    let routes = reconcile(&client, id, Some(10), &initial).await?;
    // Simulate a slow response while the administrator disables and re-enables ping.
    for change in [Change::Disable, Change::Enable] {
        app.change(10, &app.view(10)?.revision, "ping", change)?;
    }
    app.finish_sync(10, &initial, Some(routes));
    assert!(matches!(status()?, Registration::Pending));
    let target = updates.borrow_and_update().clone();
    assert_eq!(target.len(), 1);
    assert!(!updates.has_changed()?);
    app.finish_sync(10, &target, None);
    assert!(matches!(status()?, Registration::Retrying));
    let routes = reconcile(&client, id, Some(10), &target).await?;
    app.finish_sync(10, &target, Some(routes));
    app.change(
        10,
        &app.view(10)?.revision,
        "ping",
        Change::Settings(BTreeMap::new()),
    )?;
    assert!(!updates.has_changed()?);
    assert!(matches!(status()?, Registration::Ready));
    let event = serde_json::from_value(json!({
        "id":"99","application_id":"1","guild_id":"10","type":2,"version":1,
        "channel":{"id":"77","type":0,"guild_id":"10"},
        "attachment_size_limit":10485760,"authorizing_integration_owners":{"0":"10"},"token":"test",
        "data":{"id":"12","guild_id":"10","name":"ping","type":1},
        "user":{"id":"42","username":"test","discriminator":"0","avatar":null}
    }))?;
    respond(app.clone(), client.clone(), event, true, "http://localhost").await?;
    let reply = replies.try_recv()?;
    assert!(
        reply
            .strip_prefix("Pong! ")
            .and_then(|s| s.strip_suffix(" ms"))
            .is_some_and(|ms| ms.parse::<u64>().is_ok()),
        "{reply}"
    );
    app.change(10, &app.view(10)?.revision, "ping", Change::Disable)?;
    let targets = updates.borrow_and_update().clone();
    assert!(targets.is_empty());
    let routes = reconcile(&client, id, Some(10), &targets).await?;
    assert!(routes.registered.is_empty());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn dedicated_sync_recovers_a_lost_write_response_and_repairs_drift() -> Result<()> {
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::get};
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };
    let writes = Arc::new(AtomicUsize::new(0));
    let registry = Arc::new(Mutex::new(Vec::<Command>::new()));
    let (read, write, count) = (registry.clone(), registry.clone(), writes.clone());
    let api = Router::new().route(
        "/api/v10/applications/1/guilds/10/commands",
        get(move || async move { Json(read.lock().unwrap().clone()) }).put(
            move |Json(mut items): Json<Vec<Command>>| async move {
                let n = count.fetch_add(1, Ordering::Relaxed);
                for item in &mut items {
                    item.id = Some(Id::new(40 + n as u64));
                    item.guild_id = Some(Id::new(10));
                    for option in &mut item.options {
                        option.autocomplete = None;
                        option.required = None;
                        option.choices = None;
                    }
                }
                *write.lock().unwrap() = items.clone();
                // A successful HTTP response with a truncated body still commits remotely.
                if n == 0 {
                    return (StatusCode::OK, "[").into_response();
                }
                Json(items).into_response()
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let http = Client::builder()
        .proxy(listener.local_addr()?.to_string(), true)
        .ratelimiter(None)
        .build();
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let desired = definitions(
        &[crate::Command {
            private: false,
            name: "test".into(),
            description: "テスト".into(),
            uses: vec![],
            arguments: vec![crate::Argument {
                name: "text".into(),
                description: "任意".into(),
                required: false,
                kind: "string".into(),
                ..Default::default()
            }],
        }],
        &Default::default(),
    )?;
    let sync = || reconcile(&http, Id::new(1), Some(10), &desired);
    assert!(sync().await.is_err());
    assert_eq!(sync().await?.registered[&40], "test");
    assert_eq!(writes.load(Ordering::Relaxed), 1);
    registry.lock().unwrap()[0].description = "書き換え".into();
    assert_eq!(sync().await?.registered[&41], "test");
    assert_eq!(writes.load(Ordering::Relaxed), 2);
    reconcile(&http, Id::new(1), Some(10), &[]).await?;
    assert!(registry.lock().unwrap().is_empty());
    server.abort();
    Ok(())
}

#[tokio::test]
async fn a_stalled_guild_does_not_block_others_and_retries_without_an_edit() -> Result<()> {
    use axum::{Router, http::StatusCode, routing::get};
    use tokio::{
        sync::Notify,
        time::{sleep, timeout},
    };

    let temp = tempfile::tempdir()?;
    let app = App::open(temp.path().into(), &[10, 11], true, Default::default())?;
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let api = Router::new()
        .route(
            "/api/v10/applications/1/guilds/10/commands",
            get(move || async move {
                if first.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    gate.notified().await;
                    (StatusCode::BAD_REQUEST, "{}")
                } else {
                    (StatusCode::OK, "[]")
                }
            }),
        )
        .route(
            "/api/v10/applications/1/guilds/11/commands",
            get(|| async { "[]" }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let http = Arc::new(
        Client::builder()
            .proxy(listener.local_addr()?.to_string(), true)
            .ratelimiter(None)
            .build(),
    );
    let server = tokio::spawn(async move { axum::serve(listener, api).await.unwrap() });
    let (stop, shutdown) = watch::channel(());
    let start = |guild| {
        tokio::spawn(worker(
            app.clone(),
            http.clone(),
            Id::new(1),
            Some(guild),
            false,
            shutdown.clone(),
        ))
    };
    let slow = start(10);
    let fast = start(11);
    timeout(Duration::from_secs(5), async {
        while !matches!(
            app.view(11).unwrap().discord_sync,
            Some(Registration::Ready)
        ) {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(matches!(
            app.view(10).unwrap().discord_sync,
            Some(Registration::Pending)
        ));
        release.notify_one();
        while !matches!(
            app.view(10).unwrap().discord_sync,
            Some(Registration::Retrying)
        ) {
            sleep(Duration::from_millis(10)).await;
        }
        while !matches!(
            app.view(10).unwrap().discord_sync,
            Some(Registration::Ready)
        ) {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    drop(stop);
    slow.await??;
    fast.await??;
    server.abort();
    Ok(())
}

#[tokio::test]
async fn leaving_and_rejoining_retires_the_previous_command_writer() -> Result<()> {
    use tokio::time::timeout;

    let temp = tempfile::tempdir()?;
    let app = App::open_all(temp.path().into(), Default::default())?;
    assert!(app.joined(10, "first".into(), None)?);
    let old = app.command_updates(10);
    let (_, shutdown) = watch::channel(());
    let client = Client::builder().proxy("127.0.0.1:1".into(), true).build();
    let old_worker = worker(
        app.clone(),
        Arc::new(client),
        Id::new(1),
        Some(10),
        false,
        shutdown,
    );
    assert!(!app.joined(10, "renamed".into(), None)?);
    app.left(10);
    assert!(app.joined(10, "returned".into(), None)?);
    let previous = old.borrow().clone();
    app.finish_sync(10, &previous, Some(Routes::default()));
    assert!(matches!(
        app.view(10)?.discord_sync,
        Some(Registration::Pending)
    ));
    assert!(old.has_changed().is_err());
    timeout(Duration::from_secs(1), old_worker).await??;
    assert!(app.command_updates(10).has_changed().is_ok());

    let fixed = App::open(temp.path().join("local"), &[10], true, Default::default())?;
    assert!(!fixed.joined(11, "unmanaged".into(), None)?);
    assert!(!fixed.manages(11));
    Ok(())
}
