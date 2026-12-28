//! Install actual Wasm packages against a loopback official API.
use super::{App, Change, Delivery};
use crate::{
    author,
    config::Values,
    package,
    policy::{self, OfficialHost},
    registry::Selection,
    runtime::Runtime,
    services::Services,
};
use anyhow::Result;
use serde_json::json;
use std::{fs, path::Path};

pub(super) fn artifact(id: &str) -> Result<Vec<u8>> {
    let path = Path::new("plugins").join(id);
    let yaml = path.join("config.yaml");
    let config = yaml
        .exists()
        .then(|| fs::read_to_string(yaml))
        .transpose()?;
    package::pack(&Runtime::new()?, &author::build(&path)?, config.as_deref())
}

pub(super) async fn official(dir: &Path, base: &str, plugins: &[&str]) -> Result<(App, Values)> {
    let mut artifacts = vec![];
    let origin = "https://registry.example/";
    let mut approvals = vec![];
    for &id in plugins {
        let bytes = artifact(id)?;
        approvals
            .push(json!({"registry":origin,"publisher":"dev","digest":package::digest(&bytes)}));
        artifacts.push((id, bytes));
    }
    let path = dir.join("approvals.json");
    fs::write(&path, serde_json::to_vec(&approvals)?)?;
    let host = OfficialHost::new(Services::connect(base, "k".repeat(32)).await?, &path)?;
    let app = App::open(
        dir.join("data"),
        &[42],
        false,
        crate::policy::HostPolicy {
            official: Some(host),
            ..Default::default()
        },
    )?;
    let change = |id, update| app.change(42, &app.view(42)?.revision, id, update);
    let mut grants = Values::new();
    for (id, zip) in artifacts {
        let pkg = app.inspect(&zip)?;
        let manifest = &pkg.manifest;
        if id == "openai-provider" {
            // This plugin has no commands. Its provider can still send data externally.
            assert_eq!(policy::permissions(manifest).level, 3);
        }
        for op in manifest.provides.iter().filter(|op| op.discoverable) {
            grants.insert(op.name.clone(), pkg.digest.clone());
        }
        let delivery = Delivery::Registry {
            origin: origin.into(),
            selection: Selection {
                publisher: "dev".into(),
                id: id.into(),
                version: manifest.version.clone(),
                digest: pkg.digest,
            },
            grants: policy::required(manifest),
        };
        let mut providers = Values::new();
        for requirement in &manifest.requires {
            let api = &requirement.api;
            providers.insert(api.clone(), api.split_once('/').unwrap().0.into());
        }
        app.install(
            42,
            &app.view(42)?.revision,
            &zip,
            delivery,
            Values::new(),
            providers,
        )?;
        if id == "openai-provider" {
            change(
                id,
                Change::Settings([("api_key".into(), "test-only-secret".into())].into()),
            )?;
        }
        change(id, Change::Enable)?;
    }
    Ok((app, grants))
}

#[tokio::test]
#[ignore = "requires the Rust wasm32-unknown-unknown target"]
async fn registry_replaces_stale_reviews_without_reenabling_plugins() -> Result<()> {
    use crate::registry::{Offer, Profile, Publication, Review};
    use axum::{Router, routing::get};
    let dir = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move {
        let router = Router::new().route("/v1/operations", get(async || "{}"));
        axum::serve(listener, router).await.unwrap();
    });
    let (app, _) = official(dir.path(), &url, &["poll"]).await?;
    let origin = "https://registry.example/";
    let current = || Ok::<_, anyhow::Error>(app.view(42)?.plugins.pop().unwrap());
    let plugin = current()?;
    assert!(plugin.enabled);
    let mut offer = Offer {
        listing: plugin.listing,
        publisher: "dev".into(),
        publication: Publication {
            github: "https://github.com/dev/test".into(),
            description: "poll".into(),
            author: Profile {
                id: "dev".into(),
                name: "dev".into(),
                avatar: None,
            },
        },
        stats: Default::default(),
    };
    for (review, expected) in [
        (Review::Pending, policy::Availability::PendingReview),
        (Review::Approved, policy::Availability::Available),
        (Review::Rejected, policy::Availability::Rejected),
    ] {
        offer.stats.review = review;
        app.sync_reviews(origin, std::slice::from_ref(&offer))?;
        let plugin = current()?;
        assert!(!plugin.enabled);
        assert!(plugin.availability == expected);
        assert_eq!(plugin.listing.digest, offer.listing.digest);
    }
    Ok(())
}
