//! Actual Wasm components, no Discord or official credentials.
use anyhow::Result;
use nelfie::{
    App, Reply,
    app::{Change, Delivery, Origin},
    author,
    config::Values,
    package,
    runtime::{Requirement, Runtime},
};
use std::{fs, path::Path};

fn build(root: &Path, id: &str, source: &str) -> Result<Vec<u8>> {
    let project = root.join(id);
    author::new(&project)?;
    fs::write(project.join("src/lib.rs"), source)?;
    package::pack(&Runtime::new()?, &author::build(&project)?, None)
}

fn link(api: &str, id: &str) -> Values {
    [(api.to_owned(), id.to_owned())].into()
}

fn install(app: &App, zip: &[u8], scopes: &[&str], providers: Values) -> Result<()> {
    app.install(
        42,
        &app.view(42)?.revision,
        zip,
        Delivery::Local {
            digest: package::digest(zip),
            grants: scopes.iter().map(|s| s.to_string()).collect(),
        },
        Values::new(),
        providers,
    )
}

fn change(app: &App, name: &str, change: Change) -> Result<()> {
    app.change(42, &app.view(42)?.revision, name, change)
}

async fn run(app: &App, name: &str) -> Result<String> {
    let origin = Origin::Web {
        session: "test".into(),
        revision: &app.view(42)?.revision,
    };
    let Reply::Text(text) = app.run(42, origin, name, Values::new()).await? else {
        panic!()
    };
    Ok(text)
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn only_approved_operations_run_and_losing_a_provider_stops_the_chain() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let open = || App::open(root.join("data"), &[42, 43], false, Default::default());
    let provider_source = r#"
        #[nelfie_sdk::plugin]
        mod api {
            use nelfie_sdk::{ApiOutput, Context};
            /// Get a value.
            #[provide(path="alpha/text@1.get",result="{\"type\":\"string\"}")]
            fn get(_: &Context, _: std::collections::BTreeMap<String,String>) -> Result<ApiOutput,String> {
                Ok(ApiOutput::Json(format!("{:?}",env!("CARGO_PKG_NAME"))))
            }
            /// Get a value.
            #[provide(path="alpha/text@2.get",result="{\"type\":\"integer\"}")]
            fn newer(_: &Context, _: std::collections::BTreeMap<String,String>) -> Result<ApiOutput,String> {
                Ok(ApiOutput::Json("2".into()))
            }
        }
    "#;
    let a = build(root, "alpha", provider_source)?;
    let b = build(
        root,
        "beta",
        &provider_source
            .replace(
                r#"alpha/text@1.get""#,
                r#"beta/text@1.get",implements="alpha/text@1""#,
            )
            .replace(
                r#"alpha/text@2.get""#,
                r#"beta/text@2.get",implements="alpha/text@2""#,
            ),
    )?;
    let relay = build(
        root,
        "relay",
        r#"
        #[nelfie_sdk::plugin]
        #[requires(api="alpha/text@1",json="get")]
        mod api {
            use nelfie_sdk::{ApiOutput, Context};
            /// Get a value.
            #[provide(path="relay/text@1.get",implements="alpha/text@1",result="{\"type\":\"string\"}",uses="alpha/text@1.get")]
            fn get(ctx: &Context, input: std::collections::BTreeMap<String,String>) -> Result<ApiOutput,String> {
                ctx.call("alpha/text@1.get",&input)
            }
        }
    "#,
    )?;
    let reader = build(
        root,
        "reader",
        r#"
        #[nelfie_sdk::plugin]
        #[requires(api="alpha/text@1",json="get",plugin="relay",version="^0.1")]
        mod commands {
            use nelfie_sdk::Context;
            /// Read a value via relay.
            #[command(uses="alpha/text@1.get")]
            fn read(ctx:&Context) -> Result<String,String> {
                let api = ctx.api("alpha/text@1.get")?.ok_or("missing contract")?;
                if api.output != nelfie_sdk::ApiKind::Json || api.result.unwrap()["type"] != "string" {
                    return Err("wrong contract".into());
                }
                ctx.json(&api.name,&std::collections::BTreeMap::<String,String>::new())
            }
            /// Another command cannot use read's grant.
            #[command]
            fn denied(ctx:&Context) -> Result<String,String> {
                if ctx.api("alpha/text@1.get")?.is_some() { return Ok("leak".into()) }
                ctx.json("alpha/text@1.get",&std::collections::BTreeMap::<String,String>::new())
            }
        }
    "#,
    )?;
    let app = open()?;
    for (id, zip) in [("alpha", &a), ("beta", &b)] {
        install(&app, zip, &[], Values::new())?;
        change(&app, id, Change::Enable)?;
    }
    let req = |api: &str, output: &str, version: &str| -> Requirement {
        serde_json::from_value(serde_json::json!({"api":api,"operations":{"get":output},
            "plugin":"alpha","version":version}))
        .unwrap()
    };
    let choices = |guild, api, output, version| -> Result<Vec<String>> {
        Ok(app
            .candidates(guild, "reader", &[req(api, output, version)])?
            .remove(api)
            .unwrap())
    };
    assert_eq!(choices(42, "alpha/text@2", "json", "^0.1")?, ["alpha"]);
    assert!(choices(43, "alpha/text@2", "json", "^0.1")?.is_empty());
    assert!(choices(42, "alpha/text@1", "file", "^0.1")?.is_empty());
    assert!(choices(42, "alpha/text@1", "json", "^1")?.is_empty());
    let grants = &["alpha/text@1.get"];
    let binding = |target: &str| link("alpha/text@1", target);
    install(&app, &relay, grants, binding("alpha"))?;
    change(&app, "relay", Change::Enable)?;
    assert!(install(&app, &reader, grants, binding("alpha")).is_err());
    install(&app, &reader, grants, binding("relay"))?;
    change(&app, "reader", Change::Enable)?;
    assert_eq!(run(&app, "read").await?, "alpha");
    assert!(run(&app, "denied").await.is_err());
    let before = app.view(42)?.revision;
    assert!(change(&app, "relay", Change::Providers(binding("relay"))).is_err());
    assert_eq!(app.view(42)?.revision, before);
    change(&app, "relay", Change::Providers(binding("beta")))?;
    assert_eq!(run(&app, "read").await?, "beta");
    change(&app, "alpha", Change::Disable)?;
    assert_eq!(run(&app, "read").await?, "beta");
    change(&app, "beta", Change::Remove)?;
    assert!(app.discord_commands(42).is_empty());
    drop(app);
    let app = open()?;
    install(&app, &b, &[], Values::new())?;
    change(&app, "beta", Change::Enable)?;
    assert!(change(&app, "relay", Change::Enable).is_err());
    change(&app, "relay", Change::Providers(binding("beta")))?;
    assert!(change(&app, "reader", Change::Enable).is_err());
    change(&app, "relay", Change::Enable)?;
    assert!(app.discord_commands(42).is_empty());
    change(&app, "reader", Change::Enable)?;
    assert_eq!(run(&app, "read").await?, "beta");
    drop(app);
    let restricted = |max_level| {
        App::open(
            root.join("data"),
            &[42, 43],
            false,
            nelfie::policy::HostPolicy {
                max_level,
                ..Default::default()
            },
        )
    };
    let app = restricted(1)?;
    let view = app.view(42)?;
    assert_eq!(view.max_permission_level, 1);
    assert_eq!(
        view.plugins
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.listing.manifest.id.as_str())
            .collect::<Vec<_>>(),
        ["beta"]
    );
    assert!(change(&app, "relay", Change::Enable).is_err());
    drop(app);
    let app = restricted(0)?;
    assert!(
        app.view(42)?
            .plugins
            .iter()
            .all(|p| !p.enabled && p.availability == nelfie::policy::Availability::LevelExceeded)
    );
    assert!(install(&app, &a, &[], Values::new()).is_err());
    drop(app);
    assert!(open()?.view(42)?.plugins.iter().all(|p| !p.enabled));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn a_command_api_serves_required_and_discovered_calls_without_ai() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let provider = build(
        root,
        "math",
        r##"
        #[nelfie_sdk::plugin]
        mod ops {
            /// Double an integer.
            #[command(api="math/integer@1.double", discoverable)]
            fn double(#[arg("value", min=1)] n:i64) -> String { (n*2).to_string() }
            /// Invalid return value.
            #[provide(path="math/integer@1.invalid",result=r#"{"type":"integer"}"#)]
            fn invalid(_: &nelfie_sdk::Context, _: std::collections::BTreeMap<String,String>) -> Result<nelfie_sdk::ApiOutput,String> {
                nelfie_sdk::json_output(&"text")
            }
        }
    "##,
    )?;
    let fixed = build(
        root,
        "fixed",
        r#"
        #[nelfie_sdk::plugin]
        #[requires(api="math/integer@1",json="double",json="invalid")]
        mod consumer {
            use nelfie_sdk::Context;
            /// Use the binding selected at install time.
            #[command(uses="math/integer@1.double")]
            fn fixed(ctx:&Context) -> Result<String,String> {
                ctx.json("math/integer@1.double", &std::collections::BTreeMap::from([("n",21)]))
            }
            /// The result violates the declared schema.
            #[command(uses="math/integer@1.invalid")]
            fn invalid(ctx:&Context) -> Result<String,String> {
                ctx.json("math/integer@1.invalid", &std::collections::BTreeMap::<String,String>::new())
            }
        }
    "#,
    )?;
    let optional = build(
        root,
        "dynamic",
        r#"
        #[nelfie_sdk::plugin]
        mod consumer {
            use nelfie_sdk::Context;
            /// Discover a permitted operation.
            #[command(uses="api.optional")]
            fn dynamic(ctx:&Context) -> Result<String,String> {
                let api = ctx.api("math/integer@1.double")?;
                if ctx.apis()?.last().map(|a| &a.name) != api.as_ref().map(|a| &a.name) {
                    return Err("inconsistent discovery".into())
                }
                let Some(api) = api else { return Ok("empty".into()) };
                ctx.json(&api.name, &std::collections::BTreeMap::from([("n",21)]))
            }
            /// A known operation ID does not grant access.
            #[command(uses="api.optional")]
            fn direct(ctx:&Context) -> Result<String,String> {
                ctx.json("math/integer@1.double", &std::collections::BTreeMap::from([("n",21)]))
            }
            /// Invalid input must never reach the handler.
            #[command(uses="api.optional")]
            fn bad(ctx:&Context) -> Result<String,String> {
                ctx.json("math/integer@1.double", &std::collections::BTreeMap::from([("n",0)]))
            }
        }
    "#,
    )?;
    let app = App::open(root.join("data"), &[42], false, Default::default())?;
    install(&app, &provider, &[], Values::new())?;
    change(&app, "math", Change::Enable)?;
    install(
        &app,
        &fixed,
        &["math/integer@1.double", "math/integer@1.invalid"],
        link("math/integer@1", "math"),
    )?;
    install(&app, &optional, &["api.optional"], Values::new())?;
    for id in ["fixed", "dynamic"] {
        change(&app, id, Change::Enable)?;
    }
    assert_eq!(run(&app, "fixed").await?, "42");
    assert!(run(&app, "invalid").await.is_err());
    assert_eq!(run(&app, "dynamic").await?, "empty");
    assert!(run(&app, "direct").await.is_err());
    let approve = |name| {
        change(
            &app,
            "dynamic",
            Change::Apis(link(name, &package::digest(&provider))),
        )
    };
    assert!(approve("math/integer@1.invalid").is_err());
    approve("math/integer@1.double")?;
    assert_eq!(run(&app, "dynamic").await?, "42");
    assert!(run(&app, "bad").await.is_err());
    change(&app, "math", Change::Disable)?;
    assert_eq!(run(&app, "dynamic").await?, "empty");
    assert!(run(&app, "fixed").await.is_err());
    Ok(())
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn resource_requests_follow_the_package_and_record_writes_are_atomic() -> Result<()> {
    use nelfie::{
        policy::{Availability, HostPolicy},
        services::UserError,
    };
    let dir = tempfile::tempdir()?;
    let bytes = build(
        dir.path(),
        "metered",
        r#"
        #[nelfie_sdk::plugin(fuel = 5_000_000, storage_kib = 64)]
        mod commands {
            use nelfie_sdk::{CommandResponse, Context, Embed, SavedReply};
            /// Store a channel record and a preference in one reply.
            #[command(uses="storage.channel",uses="user.settings")]
            fn write(ctx: &Context, #[arg("characters")] size:i64) -> Result<CommandResponse,String> {
                ctx.stage_preference(&"p".repeat(8192))?;
                Embed::new("Stored").save_channel("あ".repeat(size as usize))
            }
            /// Add a personal record.
            #[command(uses="storage.personal")]
            fn personal(#[arg("bytes")] size:i64) -> CommandResponse {
                CommandResponse::SavePersonal(("x".repeat(size as usize), SavedReply::Text("ok".to_owned())))
            }
            /// Intentionally exceed the guest budget.
            #[command]
            fn spin() -> String {
                loop { std::hint::spin_loop() }
            }
        }
    "#,
    )?;
    let open = |fuel, storage| {
        let mut host = HostPolicy::default();
        host.resources.max_fuel = std::num::NonZeroU32::new(fuel).unwrap();
        host.resources.max_storage_kib = std::num::NonZeroU32::new(storage).unwrap();
        App::open(dir.path().join("data"), &[42], false, host)
    };
    let grants = &["storage.channel", "storage.personal", "user.settings"];
    for (fuel, storage) in [(4_999_999, 64), (5_000_000, 63)] {
        let app = open(fuel, storage)?;
        assert!(install(&app, &bytes, grants, Values::new()).is_err());
        assert!(app.view(42)?.plugins.is_empty());
    }
    let app = open(5_000_000, 64)?;
    install(&app, &bytes, grants, Values::new())?;
    change(&app, "metered", Change::Enable)?;
    let source = &app.discord_commands(42)[0].1;
    let exec = |name: &'static str, n: usize| {
        app.run(
            42,
            Origin::Discord {
                source,
                user: 5,
                channel: 10,
                elapsed: 1,
                attachment_limit: 0,
                can_manage: false,
            },
            name,
            link("size", &n.to_string()),
        )
    };
    let used = || app.view(42).unwrap().plugins[0].storage_bytes;
    exec("personal", 8192).await?;
    // The channel write fits by itself. A simultaneous preference pushes the
    // combined UTF-8 payload over quota. Neither part may be committed.
    let Err(error) = exec("write", 16385).await else {
        panic!("expected quota error")
    };
    assert!(
        error
            .downcast_ref::<UserError>()
            .unwrap()
            .0
            .contains("64 KiB")
    );
    assert_eq!(used(), 8192);
    exec("write", 16384).await?;
    assert_eq!(used(), 65536);
    exec("write", 16384).await?;
    exec("personal", 0).await?;
    assert_eq!(used(), 57344);
    let err = run(&app, "spin").await.unwrap_err();
    assert!(
        err.downcast_ref::<UserError>()
            .unwrap()
            .0
            .contains("計算量")
    );
    drop(app);
    let restricted = open(5_000_000, 63)?;
    let view = &restricted.view(42)?.plugins[0];
    assert_eq!(view.availability, Availability::ResourceExceeded);
    assert!(!view.enabled);
    assert_eq!(view.storage_bytes, 57344);
    assert!(change(&restricted, "metered", Change::Enable).is_err());
    Ok(())
}
