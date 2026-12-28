//! Integration through the actual Rust SDK. All data is local to a temporary directory.
use anyhow::Result;
use nelfie::{
    App, Reply,
    app::{Actor, Change, Delivery, Origin},
    author,
    config::Values,
    package::{self, digest},
    policy::{Availability, OfficialHost},
    registry::Selection,
    runtime::Runtime,
    services::Services,
};
use serde_json::json;
use std::{fs, path::Path};

fn build(name: &str, config: &str) -> Result<Vec<u8>> {
    let wasm = author::build(&Path::new("plugins").join(name))?;
    package::pack(&Runtime::new()?, &wasm, Some(config))
}
fn local(bytes: &[u8]) -> Delivery {
    Delivery::Local {
        digest: digest(bytes),
        grants: Default::default(),
    }
}
fn web(revision: &str) -> Origin<'_> {
    Origin::Web {
        session: "test".into(),
        revision,
    }
}
fn discord(source: &str) -> Origin<'_> {
    Origin::Discord {
        can_manage: false,
        channel: 100,
        source,
        user: 42,
        elapsed: 10,
        attachment_limit: 1024,
    }
}
fn field(name: &str, value: &str) -> Values {
    Values::from([(name.into(), value.into())])
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn installation_is_atomic_isolated_and_survives_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let open = || App::open(dir.path().into(), &[7, 8], false, Default::default());
    let bytes = build(
        "hello",
        concat!(
            "# @pattern ^.{1,10}$\ngreeting: こんにちは\n",
            "# @required\n# @secret\napi_key: ''\n"
        ),
    )?;
    let app = open()?;
    let first = app.view(7)?.revision;
    assert!(
        app.install(
            7,
            &first,
            &bytes,
            local(b"wrong"),
            Values::new(),
            Default::default()
        )
        .is_err()
    );
    app.install(
        7,
        &first,
        &bytes,
        local(&bytes),
        field("hello", "hi"),
        Default::default(),
    )?;
    let view = app.view(7)?;
    assert_eq!(view.plugins[0].permissions.level, 0);
    let installed = view.revision;
    assert!(app.change(7, &first, "hello", Change::Remove).is_err());
    assert!(app.change(7, &installed, "hello", Change::Enable).is_err());
    assert!(app.view(8)?.plugins.is_empty());
    let secret = "only-the-host-should-know";
    app.change(
        7,
        &installed,
        "hello",
        Change::Settings(field("api_key", secret)),
    )?;
    app.change(7, &app.view(7)?.revision, "hello", Change::Enable)?;
    let old = app.discord_commands(7).remove(0).1;
    let active = app.view(7)?.revision;
    assert!(
        app.change(
            7,
            &active,
            "hello",
            Change::Settings(field("greeting", "12345678901"))
        )
        .is_err()
    );
    app.change(
        7,
        &active,
        "hello",
        Change::Settings(field("greeting", "こんばんは")),
    )?;
    assert!(
        app.run(7, discord(&old), "hi", field("name", "そら"))
            .await
            .is_err()
    );
    assert!(!fs::read_to_string(dir.path().join("guilds/7.json"))?.contains(secret));
    drop(app);
    let app = open()?;
    let view = app.view(7)?;
    assert!(view.plugins[0].listing.fields[1].configured);
    assert!(!serde_json::to_string(&view)?.contains(secret));
    let reply = app
        .run(7, web(&view.revision), "hi", field("name", "そら"))
        .await?;
    assert!(matches!(reply,Reply::Text(text) if text=="こんばんは、そらさん！"));
    let other = build("dice", "value: 1")?;
    assert!(
        app.install(
            7,
            &view.revision,
            &other,
            local(&other),
            field("dice", "hi"),
            Default::default()
        )
        .is_err()
    );
    assert!(app.view(7)?.plugins.len() == 1);
    app.change(7, &view.revision, "hello", Change::Remove)?;
    assert!(app.discord_commands(7).is_empty());
    drop(app);
    assert!(open()?.view(7)?.plugins.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn voice_requires_exact_review_and_guild_grants() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let data = dir.path().join("bot");
    let approved = dir.path().join("reviews.json");
    let bytes = package::pack(
        &Runtime::new()?,
        &author::build(Path::new("plugins/voicevox"))?,
        None,
    )?;
    let channel = build(
        "voice-channel",
        include_str!("../plugins/voice-channel/config.yaml"),
    )?;
    let origin = "https://registry.example/";
    let publisher = "author";
    let approval = json!({"publisher":publisher,"registry":origin,"digest":digest(&bytes)});
    let channel_approval =
        json!({"publisher":publisher,"registry":origin,"digest":digest(&channel)});
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        let catalog = axum::routing::get(|| async {
            axum::Json(json!({
                "official.voice.speakers": {
                    "description": "話者", "media": "application/json", "autocomplete":true
                },
                "official.voice.synthesize": {
                    "description": "音声", "media": "audio/wav", "filename": "voice.wav"
                }
            }))
        });
        let api = axum::Router::new().route("/v1/operations", catalog)
            .route("/v1/call/official.voice.speakers", axum::routing::post(|| async {
                axum::Json(json!([
                    {"name":"ずんだもん","styles":[{"id":1,"name":"あまあま"},{"id":3,"name":"ノーマル"}]},
                    {"name":"別の人","styles":[{"id":5,"name":"通常"}]}
                ]))
            }));
        axum::serve(listener, api).await.unwrap();
    });
    let open = || async {
        let api = Services::connect(&url, "x".repeat(32)).await?;
        App::open(
            data.clone(),
            &[7],
            false,
            nelfie::policy::HostPolicy {
                official: Some(OfficialHost::new(api, &approved)?),
                ..Default::default()
            },
        )
    };
    let all = ["official.voice.speakers", "official.voice.synthesize"];
    let install = |app: &App, scopes: &[&str], publisher: &str| {
        let selection = Selection {
            publisher: publisher.into(),
            id: "voicevox".into(),
            version: app.inspect(&bytes)?.manifest.version,
            digest: digest(&bytes),
        };
        let delivery = Delivery::Registry {
            origin: origin.into(),
            selection,
            grants: scopes.iter().map(|s| s.to_string()).collect(),
        };
        app.install(
            7,
            &app.view(7)?.revision,
            &bytes,
            delivery,
            Values::new(),
            Default::default(),
        )
    };
    let local = App::open(data.clone(), &[7], false, Default::default())?;
    assert!(install(&local, &all, publisher).is_err());
    drop(local);
    fs::write(&approved, json!([approval, channel_approval]).to_string())?;
    let app = open().await?;
    assert!(install(&app, &all, "other").is_err());
    assert!(install(&app, &all[..1], publisher).is_err());
    install(&app, &all, publisher)?;
    app.change(7, &app.view(7)?.revision, "voicevox", Change::Enable)?;
    assert!(app.discord_commands(7).is_empty());
    let add_channel = |providers| {
        let selection = Selection {
            publisher: publisher.into(),
            id: "voice-channel".into(),
            version: app.inspect(&channel)?.manifest.version,
            digest: digest(&channel),
        };
        let delivery = Delivery::Registry {
            origin: origin.into(),
            selection,
            grants: [
                "voicevox/speech@1.speakers",
                "voicevox/speech@1.synthesize",
                "discord.voice",
                "discord.voice.announcements",
                "discord.messages.read",
                "storage.channel",
                "user.settings",
            ]
            .map(str::to_owned)
            .into(),
        };
        app.install(
            7,
            &app.view(7)?.revision,
            &channel,
            delivery,
            Values::new(),
            providers,
        )
    };
    assert!(add_channel(Values::new()).is_err());
    add_channel(field("voicevox/speech@1", "voicevox"))?;
    app.change(7, &app.view(7)?.revision, "voice-channel", Change::Enable)?;
    let commands = app.discord_commands(7);
    assert_eq!(commands.len(), 3);
    let source = &commands[0].1;
    let (_, styles) = app
        .complete(
            7,
            discord(source),
            "vc speaker",
            Values::from([
                ("speaker".into(), "ずんだもん".into()),
                ("style".into(), "あ".into()),
            ]),
            "style".into(),
        )
        .await?;
    assert_eq!(styles, vec![("あまあま".into(), "あまあま".into())]);
    let mut args = Values::from([
        ("speaker".into(), "ずんだもん".into()),
        ("style".into(), "ノーマル".into()),
    ]);
    args.insert("speed".into(), "3".into());
    assert!(
        app.run(7, discord(source), "vc speaker", args.clone())
            .await
            .is_err()
    );
    args.insert("speed".into(), "1.5".into());
    app.run(7, discord(source), "vc speaker", args).await?;
    drop(app);
    let app = open().await?;
    let source = &app.discord_commands(7)[0].1;
    let Reply::Embed { embed: mine, .. } = app
        .run(7, discord(source), "vc status", Values::new())
        .await?
    else {
        panic!()
    };
    assert!(
        mine.description.unwrap().contains("ノーマル")
            && mine.fields.iter().any(|f| f.value == "1.50 倍")
    );
    let other = Origin::Discord {
        can_manage: false,
        channel: 100,
        user: 11,
        source,
        elapsed: 5,
        attachment_limit: 1024,
    };
    let Reply::Embed { embed: theirs, .. } = app.run(7, other, "vc status", Values::new()).await?
    else {
        panic!()
    };
    assert!(theirs.description.as_deref().unwrap().contains("あまあま"));
    app.run(7, discord(source), "vc reset", Values::new())
        .await?;
    let Reply::Embed { embed: reset, .. } = app
        .run(7, discord(source), "vc status", Values::new())
        .await?
    else {
        panic!()
    };
    assert_eq!(reset, theirs);
    drop(app);
    fs::write(&approved, json!([channel_approval]).to_string())?;
    let app = open().await?;
    assert!(app.discord_commands(7).is_empty());
    let view = app.view(7)?;
    let reader = view
        .plugins
        .iter()
        .find(|p| p.listing.manifest.id == "voice-channel")
        .unwrap();
    assert_eq!(reader.availability, Availability::Available);
    assert_eq!(reader.permissions.level, 3);
    assert_eq!(reader.permissions.scopes["discord.messages.read"], 3);
    assert_eq!(reader.permissions.scopes["user.settings"], 2);
    assert_eq!(reader.stopped_by.as_deref(), Some("voicevox"));
    assert!(
        app.change(7, &view.revision, "voice-channel", Change::Enable)
            .is_err()
    );
    assert!(
        view.plugins
            .iter()
            .any(|p| p.availability == Availability::PendingReview)
    );
    assert!(
        app.change(7, &app.view(7)?.revision, "voicevox", Change::Enable)
            .is_err()
    );
    drop(app);
    fs::write(&approved, json!([approval, channel_approval]).to_string())?;
    let app = open().await?;
    app.change(7, &app.view(7)?.revision, "voicevox", Change::Enable)?;
    assert!(app.discord_commands(7).is_empty());
    app.change(7, &app.view(7)?.revision, "voice-channel", Change::Enable)?;
    assert_eq!(app.discord_commands(7).len(), 3);
    server.abort();
    Ok(())
}

#[test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
fn upgrades_pin_the_publisher_and_never_expose_a_former_secret() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = dir.path().join("example");
    author::new(&project)?;
    let rt = Runtime::new()?;
    let v1 = package::pack(
        &rt,
        &author::build(&project)?,
        Some("name: default\n# @secret\nkey: ''"),
    )?;
    let manifest = project.join("Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?.replace("0.1.0", "0.2.0"),
    )?;
    let v2 = package::pack(
        &rt,
        &author::build(&project)?,
        Some("name: default\nkey: public"),
    )?;
    let app = App::open(dir.path().join("data"), &[7], false, Default::default())?;
    let install = |bytes: &[u8], version: &str, publisher: &str| {
        let selection = Selection {
            publisher: publisher.into(),
            id: "example".into(),
            version: version.parse()?,
            digest: digest(bytes),
        };
        app.install(
            7,
            &app.view(7)?.revision,
            bytes,
            Delivery::Registry {
                origin: "https://registry.example/".into(),
                selection,
                grants: Default::default(),
            },
            Values::new(),
            Default::default(),
        )
    };
    install(&v1, "0.1.0", "author")?;
    let values = Values::from([
        ("name".into(), "custom".into()),
        ("key".into(), "private".into()),
    ]);
    app.change(
        7,
        &app.view(7)?.revision,
        "example",
        Change::Settings(values),
    )?;
    app.change(7, &app.view(7)?.revision, "example", Change::Enable)?;
    let before = app.view(7)?.revision;
    assert!(install(&v2, "0.2.0", "other").is_err());
    assert!(install(&v2, "0.3.0", "author").is_err());
    assert_eq!(app.view(7)?.revision, before);
    install(&v2, "0.2.0", "author")?;
    let view = app.view(7)?;
    assert_eq!(view.plugins.len(), 1);
    assert!(view.plugins[0].enabled);
    assert_eq!(view.plugins[0].listing.fields[0].value, "custom");
    assert_eq!(view.plugins[0].listing.fields[1].value, "public");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn quiz_keeps_one_aliased_root_and_applies_nested_settings_atomically() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let app = App::open(dir.path().into(), &[7], false, Default::default())?;
    let bytes = build("quiz", include_str!("../plugins/quiz/config.yaml"))?;
    let approved = || Delivery::Local {
        digest: digest(&bytes),
        grants: ["discord.buttons".into(), "discord.forms".into()].into(),
    };
    let start = app.view(7)?.revision;
    assert!(
        app.install(
            7,
            &start,
            &bytes,
            approved(),
            field("quiz list", "bad"),
            Default::default()
        )
        .is_err()
    );
    app.install(
        7,
        &start,
        &bytes,
        approved(),
        field("quiz", "trivia"),
        Default::default(),
    )?;
    app.change(7, &app.view(7)?.revision, "quiz", Change::Enable)?;
    assert_eq!(app.view(7)?.plugins[0].permissions.level, 1);
    let registrations = app.discord_commands(7);
    assert_eq!(registrations.len(), 1);
    let (root, old) = &registrations[0];
    assert_eq!(root.name, "trivia");
    let group = root.options.iter().find(|o| o.name == "play").unwrap();
    assert!(
        group
            .options
            .as_ref()
            .unwrap()
            .iter()
            .any(|o| o.name == "answer")
    );
    let settings = Values::from([
        ("scoring.points".into(), "40".into()),
        ("scoring.multiplier".into(), "0.25".into()),
        ("questions.0.answer".into(), "更新後".into()),
        ("test_key".into(), "dummy1234".into()),
    ]);
    let mut invalid = settings.clone();
    invalid.insert("questions.1.answer".into(), "a".repeat(41));
    let revision = app.view(7)?.revision;
    assert!(
        app.change(7, &revision, "quiz", Change::Settings(invalid))
            .is_err()
    );
    app.change(7, &revision, "quiz", Change::Settings(settings))?;
    let state = app.view(7)?;
    let view = serde_json::to_value(&state)?;
    assert!(!view.to_string().contains("dummy1234"));
    assert_eq!(view["plugins"][0]["groups"]["scoring"], "採点と解説");
    let args = Values::from([
        ("number".into(), "1".into()),
        ("text".into(), "更新後".into()),
        ("hint".into(), "true".into()),
    ]);
    assert!(
        app.run(7, discord(old), "trivia play answer", args.clone())
            .await
            .is_err()
    );
    assert!(
        app.run(7, web(&state.revision), "quiz play answer", args.clone())
            .await
            .is_err()
    );
    let Reply::Text(response) = app
        .run(7, web(&state.revision), "trivia play answer", args)
        .await?
    else {
        panic!("expected a text response")
    };
    assert_eq!(response, "正解！ 10 点です。");
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn quiz_controls_require_consent_and_bind_the_answer_to_the_original_request() -> Result<()> {
    use Actor::Discord;
    let dir = tempfile::tempdir()?;
    let open = || App::open(dir.path().into(), &[7, 8], false, Default::default());
    let app = open()?;
    let bytes = build("quiz", include_str!("../plugins/quiz/config.yaml"))?;
    let install = |app: &App, guild, grants| {
        app.install(
            guild,
            &app.view(guild)?.revision,
            &bytes,
            Delivery::Local {
                digest: digest(&bytes),
                grants,
            },
            Values::new(),
            Default::default(),
        )
    };
    assert!(install(&app, 7, ["discord.buttons".into()].into()).is_err());
    let enable = |app: &App, guild| {
        install(
            app,
            guild,
            ["discord.buttons".into(), "discord.forms".into()].into(),
        )?;
        app.change(guild, &app.view(guild)?.revision, "quiz", Change::Enable)
    };
    enable(&app, 7)?;
    enable(&app, 8)?;
    let revision = app.view(7)?.revision;
    let source = &app.discord_commands(7)[0].1;
    let args = Values::from([
        ("number".into(), "1".into()),
        ("hint".into(), "true".into()),
    ]);
    let Reply::Buttons { buttons, .. } =
        app.run(7, discord(source), "quiz play show", args).await?
    else {
        panic!("expected buttons")
    };
    let answer = &buttons[0].custom_id;
    let next = &buttons[1].custom_id;
    assert_eq!(revision, app.view(7)?.revision);
    assert!(!serde_json::to_string(&app.view(7)?)?.contains(answer));
    assert!(app.interact(8, Discord(42), answer, None).await.is_err());
    assert!(app.interact(7, Discord(43), answer, None).await.is_err());
    assert!(
        app.interact(7, Actor::Web("42".into()), answer, None)
            .await
            .is_err()
    );
    let fields = || Some(field("text", "東京"));
    assert!(
        app.interact(7, Discord(42), answer, fields())
            .await
            .is_err()
    );
    let Reply::Form { custom_id, .. } = app.interact(7, Discord(42), answer, None).await? else {
        panic!("expected form")
    };
    assert!(
        app.interact(7, Discord(43), &custom_id, fields())
            .await
            .is_err()
    );
    assert!(
        app.interact(7, Discord(42), &custom_id, None)
            .await
            .is_err()
    );
    let submit = || app.interact(7, Discord(42), &custom_id, fields());
    let (first, second) = tokio::join!(submit(), submit());
    assert_ne!(first.is_ok(), second.is_ok());
    assert!(matches!(first.or(second)?,Reply::Text(s) if s=="正解！ 5 点です。"));
    app.change(
        7,
        &revision,
        "quiz",
        Change::Settings(field("title", "再起動後")),
    )?;
    drop(app);
    let app = open()?;
    assert!(
        app.interact(7, Discord(42), &custom_id, fields())
            .await
            .is_err()
    );
    assert!(
        matches!(app.interact(7,Discord(42),next,None).await?,Reply::Buttons{content,..} if content.contains("再起動後  ·  Question 2"))
    );
    assert!(matches!(
        app.interact(7, Discord(42), answer, None).await?,
        Reply::Form { .. }
    ));
    app.change(7, &app.view(7)?.revision, "quiz", Change::Remove)?;
    enable(&app, 7)?;
    assert!(app.interact(7, Discord(42), next, None).await.is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn only_explicit_stable_actions_cross_a_package_upgrade() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = dir.path().join("survey");
    author::new(&project)?;
    fs::write(
        project.join("src/lib.rs"),
        r#"
        #[nelfie_sdk::plugin]
        mod commands {
            use nelfie_sdk::{Button,Message};
            /// Survey
            #[command]
            fn survey() -> Message {
                Message::new("survey")
                    .button(Button::new("vote",actions::vote,300).everyone())
                    .button(Button::new("version",actions::version,300))
                    .button(Button::new("short",actions::short,1))
            }
            #[form(title="Vote",id="vote.v1")]
            fn vote(#[arg("Choice")] choice:String) -> String {
                format!("{} {choice}",env!("CARGO_PKG_VERSION"))
            }
            #[button]
            fn version()->String{env!("CARGO_PKG_VERSION").into()}
            #[button(id="short.v1")]
            fn short()->String{version()}
        }
    "#,
    )?;
    let app = App::open(dir.path().join("bot"), &[7], false, Default::default())?;
    let install = |version: &str| -> Result<()> {
        let toml = project.join("Cargo.toml");
        fs::write(&toml, fs::read_to_string(&toml)?.replace("0.1.0", version))?;
        let bytes = package::pack(&Runtime::new()?, &author::build(&project)?, None)?;
        let delivery = Delivery::Registry {
            origin: "https://registry.example/".into(),
            selection: Selection {
                publisher: "author".into(),
                id: "survey".into(),
                version: version.parse()?,
                digest: digest(&bytes),
            },
            grants: ["discord.buttons".into(), "discord.forms".into()].into(),
        };
        app.install(
            7,
            &app.view(7)?.revision,
            &bytes,
            delivery,
            Values::new(),
            Default::default(),
        )
    };
    install("0.1.0")?;
    app.change(7, &app.view(7)?.revision, "survey", Change::Enable)?;
    let source = &app.discord_commands(7)[0].1;
    let Reply::Buttons { buttons, .. } =
        app.run(7, discord(source), "survey", Values::new()).await?
    else {
        panic!()
    };
    let press = |n: usize, user| app.interact(7, Actor::Discord(user), &buttons[n].custom_id, None);
    let Reply::Form { custom_id: old, .. } = press(0, 12).await? else {
        panic!()
    };
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert!(press(2, 42).await.is_err());
    install("0.2.0")?;
    assert!(press(1, 42).await.is_err());
    assert!(press(2, 42).await.is_err());
    let vote = || Some(field("choice", "A"));
    assert!(
        app.interact(7, Actor::Discord(12), &old, vote())
            .await
            .is_err()
    );
    let Reply::Form { custom_id, .. } = press(0, 12).await? else {
        panic!()
    };
    assert!(
        app.interact(7, Actor::Discord(42), &custom_id, vote())
            .await
            .is_err()
    );
    assert!(
        matches!(app.interact(7,Actor::Discord(12),&custom_id,vote()).await?,Reply::Text(s) if s=="0.2.0 A")
    );
    for change in [Change::Disable, Change::Enable] {
        app.change(7, &app.view(7)?.revision, "survey", change)?;
    }
    assert!(press(0, 12).await.is_err());
    Ok(())
}
