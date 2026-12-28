// Exercise both directions of a breaking API upgrade with real Wasm components.
use super::*;
use crate::{
    Reply,
    app::{Change, Origin},
    author, package,
    registry::{Profile, Publication},
    runtime::Runtime,
};
use std::fs;

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn upgrade_caller_and_provider_together() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let open = || App::open(root.join("data"), &[42], false, Default::default());
    let app = open()?;
    let origin = "https://example.org/";
    let releases = [
        (
            "source",
            r#"
            #[nelfie_sdk::plugin]
            mod api {
                /// Read the API version.
                #[provide(path="source/info@1.get", result="{\"type\":\"integer\"}")]
                fn get(_: &nelfie_sdk::Context, _: std::collections::BTreeMap<String,String>) -> Result<nelfie_sdk::ApiOutput,String> {
                    Ok(nelfie_sdk::ApiOutput::Json("1".into()))
                }
            }
        "#,
        ),
        (
            "reader",
            r#"
            #[nelfie_sdk::plugin]
            #[requires(api="source/info@1",json="get")]
            mod commands {
                /// Show the API version.
                #[command(uses="source/info@1.get")]
                fn info(ctx: &nelfie_sdk::Context) -> Result<nelfie_sdk::Embed,String> {
                    let value: u32 = ctx.json("source/info@1.get", &std::collections::BTreeMap::<String,String>::new())?;
                    Ok(nelfie_sdk::Embed::new("Source").color(0x123456).field("API",value.to_string(),true))
                }
                /// Reject invalid messages.
                #[command]
                fn invalid() -> nelfie_sdk::Embed {
                    nelfie_sdk::Embed::new("bad").field("too long","a".repeat(1025),false)
                }
            }
        "#,
        ),
    ];
    let rt = Runtime::new()?;
    let mut offers = Vec::new();
    let mut packages = BTreeMap::new();
    for (id, source) in releases {
        let path = root.join(id);
        author::new(&path)?;
        let cargo = path.join("Cargo.toml");
        for version in [1, 2] {
            if version == 2 {
                fs::write(
                    &cargo,
                    fs::read_to_string(&cargo)?.replace("0.1.0", "0.2.0"),
                )?;
            }
            fs::write(
                path.join("src/lib.rs"),
                source
                    .replace("@1", &format!("@{version}"))
                    .replace("\"1\"", &format!("\"{version}\"")),
            )?;
            let bytes = package::pack(&rt, &author::build(&path)?, None)?;
            let listing = app.inspect(&bytes)?.listing();
            if version == 1 {
                let delivery = Delivery::Registry {
                    origin: origin.into(),
                    selection: Selection {
                        publisher: "dev".into(),
                        id: id.into(),
                        version: listing.manifest.version.clone(),
                        digest: listing.digest,
                    },
                    grants: policy::required(&listing.manifest),
                };
                let providers = listing
                    .manifest
                    .requires
                    .iter()
                    .map(|r| (r.api.clone(), "source".into()))
                    .collect();
                app.install(
                    42,
                    &app.view(42)?.revision,
                    &bytes,
                    delivery,
                    Values::new(),
                    providers,
                )?;
                app.change(42, &app.view(42)?.revision, id, Change::Enable)?;
            } else {
                offers.push(Offer {
                    listing,
                    publisher: "dev".into(),
                    publication: Publication {
                        github: "https://github.com/dev/test".into(),
                        description: id.into(),
                        author: Profile {
                            id: "dev".into(),
                            name: "dev".into(),
                            avatar: None,
                        },
                    },
                    stats: Default::default(),
                });
                packages.insert(id, bytes);
            }
        }
    }
    let revision = app.view(42)?.revision;
    let plan = |name| -> Result<Vec<_>> {
        app.plan_updates(42, &revision, origin, name, None, &offers)?
            .into_iter()
            .map(|p| {
                let id = p.offer.listing.manifest.id.clone();
                let mut item = serde_json::to_value(&p)?;
                item["grants"] = serde_json::to_value(policy::required(&p.offer.listing.manifest))?;
                Ok((
                    serde_json::from_value::<Update>(item)?,
                    packages[id.as_str()].clone(),
                ))
            })
            .collect()
    };
    // A one-sided upgrade breaks the API. The catalog must agree with the full plan.
    assert!(app.update_digests(42, origin, &offers[..1])?.is_empty());
    assert_eq!(app.update_digests(42, origin, &offers)?.len(), 2);
    assert!(
        app.update_digests(42, "https://other.example/", &offers)?
            .is_empty()
    );
    let mut partial = plan("reader")?;
    assert_eq!(partial.len(), 2);
    partial.retain(|(item, _)| item.selection.id == "reader");
    assert!(app.update(42, &revision, origin.into(), partial).is_err());
    assert_eq!(app.view(42)?.revision, revision);
    app.update(42, &revision, origin.into(), plan("source")?)?;
    assert!(app.update_digests(42, origin, &offers)?.is_empty());
    drop(app);
    let app = open()?;
    let revision = app.view(42)?.revision;
    let run = |name| {
        app.run(
            42,
            Origin::Web {
                session: "local".into(),
                revision: &revision,
            },
            name,
            Values::new(),
        )
    };
    let Reply::Embed { embed, .. } = run("info").await? else {
        panic!()
    };
    assert_eq!(embed.color, Some(0x123456));
    assert!(embed.fields[0].inline);
    assert_eq!(embed.fields[0].value, "2");
    assert!(run("invalid").await.is_err());
    Ok(())
}
