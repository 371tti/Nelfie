use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use clap::Parser;
use nelfie::{
    package::{MAX_PACKAGE, Package},
    registry::{
        Action, Offer, Profile, Publication, ResultData, Review, Stats, bot_token, validate_index,
    },
    runtime::{Runtime, valid_id},
};
use semver::Version;
use serde::de::{MapAccess, Visitor};
use sha2::{Digest, Sha256};
use std::{
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, RwLock},
};
use subtle::ConstantTimeEq;
mod community;
use community::Community;

#[derive(Parser)]
#[command(version, about = "Nelfie パッケージレジストリ")]
struct Options {
    #[command(flatten)]
    file: nelfie::settings::ConfigFile,
    #[arg(long)]
    addr: Option<SocketAddr>,
    #[arg(long)]
    data: Option<PathBuf>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    addr: SocketAddr,
    data: PathBuf,
}

#[derive(Default)]
struct Publishers(Vec<(String, [u8; 32])>);

impl Publishers {
    fn parse(json: &str) -> Result<Self> {
        // A normal JSON map silently keeps only the last duplicate publisher.
        struct Entries;
        impl<'de> Visitor<'de> for Entries {
            type Value = Publishers;
            fn expecting(&self, out: &mut std::fmt::Formatter) -> std::fmt::Result {
                out.write_str("公開者 ID とトークンの対応表")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Publishers, M::Error> {
                let mut publishers = Publishers::default();
                while let Some((id, token)) = map.next_entry::<String, String>()? {
                    let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
                    if !valid_id(&id)
                        || id.starts_with("discord-")
                        || id == "local-admin"
                        || token.len() < 32
                        || !token.bytes().all(|b| b.is_ascii_graphic())
                        || publishers
                            .0
                            .iter()
                            .any(|(key, value)| *key == id || *value == digest)
                    {
                        return Err(serde::de::Error::custom(
                            "公開者 ID またはトークンが不正、または重複しています",
                        ));
                    }
                    publishers.0.push((id, digest));
                }
                Ok(publishers)
            }
        }
        let mut de = serde_json::Deserializer::from_str(json);
        let publishers = serde::Deserializer::deserialize_map(&mut de, Entries)?;
        de.end()?;
        Ok(publishers)
    }

    fn authenticate(&self, authorization: &str) -> Option<String> {
        let token = authorization.strip_prefix("Bearer ")?;
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.0
            .iter()
            .find(|(_, value)| bool::from(value.ct_eq(&digest)))
            .map(|(id, _)| id.clone())
    }
}

struct Registry {
    _lock: fs::File,
    dir: PathBuf,
    runtime: Runtime,
    publishers: Publishers,
    bot: Option<String>,
    community: RwLock<Community>,
    offers: RwLock<Vec<Offer>>,
    compilers: Arc<tokio::sync::Semaphore>,
}

fn filename(publisher: &str, id: &str, version: &Version) -> String {
    format!("{publisher}!{id}!{version}.release")
}

impl Registry {
    fn open(dir: PathBuf, publishers: Publishers) -> Result<Self> {
        let runtime = Runtime::new()?;
        fs::create_dir_all(&dir)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("registry.lock"))?;
        lock.try_lock()
            .context("同じ保存先でレジストリを複数起動できません")?;
        let path = dir.join("community.json");
        let community = if path.try_exists()? {
            serde_json::from_slice(&fs::read(path)?)?
        } else {
            Community::default()
        };
        let mut offers = vec![];
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            ensure!(
                !path.extension().is_some_and(|ext| ext == "zip"),
                "旧形式の ZIP があります。GitHub URL と説明を付けて再公開してください"
            );
            if !path.extension().is_some_and(|ext| ext == "release") {
                continue;
            }
            let name = path
                .file_name()
                .unwrap()
                .to_str()
                .context("配布物のファイル名が不正です")?;
            let (publisher, _) = name.split_once('!').context("公開者 ID がありません")?;
            ensure!(
                valid_id(publisher)
                    && fs::metadata(path.join("package.zip"))?.len() <= MAX_PACKAGE as u64,
                "配布物が不正です: {name}"
            );
            let listing = Package::load(&runtime, &fs::read(path.join("package.zip"))?)?.listing();
            let publication: Publication =
                serde_json::from_slice(&fs::read(path.join("publication.json"))?)?;
            publication.validate()?;
            ensure!(
                publication.author.id == publisher,
                "公開者 ID が一致しません"
            );
            ensure!(
                name == filename(publisher, &listing.manifest.id, &listing.manifest.version),
                "配布物の名前が一致しません: {name}"
            );
            offers.push(Offer {
                listing,
                publisher: publisher.into(),
                publication,
                stats: Stats::default(),
            });
        }
        validate_index(&offers)?;
        Ok(Self {
            _lock: lock,
            dir,
            runtime,
            publishers,
            bot: None,
            community: RwLock::new(community),
            offers: RwLock::new(offers),
            compilers: Arc::new(tokio::sync::Semaphore::new(2)),
        })
    }
}

impl Registry {
    fn trusted(&self, headers: &HeaderMap) -> bool {
        self.bot.as_ref().is_some_and(|token| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|h| h.to_str().ok())
                .and_then(|h| h.strip_prefix("Bearer "))
                .is_some_and(|v| bool::from(v.as_bytes().ct_eq(token.as_bytes())))
        })
    }
}

async fn community_action(
    State(registry): State<Arc<Registry>>,
    headers: HeaderMap,
    Json(action): Json<Action>,
) -> axum::response::Result<Json<ResultData>> {
    if !registry.trusted(&headers) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let actor = headers
        .get("X-Nelfie-Actor")
        .and_then(|v| v.to_str().ok())
        .ok_or(StatusCode::UNAUTHORIZED)?
        .to_owned();
    let result = tokio::task::spawn_blocking(move || registry.act(&actor, action))
        .await
        .map_err(internal)?
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(Json(result))
}

async fn list(State(registry): State<Arc<Registry>>, headers: HeaderMap) -> Json<Vec<Offer>> {
    let mut offers = registry.offers.read().unwrap().clone();
    let viewer = if registry.trusted(&headers) {
        headers.get("X-Nelfie-Actor").and_then(|v| v.to_str().ok())
    } else {
        None
    };
    registry
        .community
        .read()
        .unwrap()
        .decorate(&mut offers, viewer);
    offers.sort_by(|a, b| {
        a.publisher
            .cmp(&b.publisher)
            .then(a.listing.manifest.id.cmp(&b.listing.manifest.id))
            .then(b.listing.manifest.version.cmp(&a.listing.manifest.version))
    });
    Json(offers)
}

fn internal(error: impl std::fmt::Display) -> StatusCode {
    eprintln!("パッケージレジストリでエラーが発生しました。{error}");
    StatusCode::INTERNAL_SERVER_ERROR
}

fn publication(registry: &Registry, headers: &HeaderMap) -> axum::response::Result<Publication> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .ok_or(StatusCode::BAD_REQUEST)
    };
    let author = if registry.trusted(headers) {
        serde_json::from_slice::<Profile>(
            &hex::decode(header("X-Nelfie-Profile")?).map_err(|_| StatusCode::BAD_REQUEST)?,
        )
        .map_err(|_| StatusCode::BAD_REQUEST)?
    } else {
        let id = headers
            .get(header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| registry.publishers.authenticate(h))
            .ok_or(StatusCode::UNAUTHORIZED)?;
        Profile {
            id: id.clone(),
            name: id,
            avatar: None,
        }
    };
    let publication = Publication {
        github: header("X-Nelfie-Github")?.to_owned(),
        description: String::from_utf8(
            hex::decode(header("X-Nelfie-Description")?).map_err(|_| StatusCode::BAD_REQUEST)?,
        )
        .map_err(|_| StatusCode::BAD_REQUEST)?,
        author,
    };
    publication
        .validate()
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
    Ok(publication)
}

async fn publish(
    State(registry): State<Arc<Registry>>,
    request: Request,
) -> axum::response::Result<StatusCode> {
    let publication = publication(&registry, request.headers())?;
    let publisher = publication.author.id.clone();
    let permit = registry
        .compilers
        .clone()
        .try_acquire_owned()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let data = to_bytes(request.into_body(), MAX_PACKAGE)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    tokio::task::spawn_blocking(move || -> axum::response::Result<StatusCode> {
        let _permit = permit;
        let listing = Package::load(&registry.runtime, &data)
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?
            .listing();
        let path = registry.dir.join(filename(
            &publisher,
            &listing.manifest.id,
            &listing.manifest.version,
        ));
        let tmp = tempfile::tempdir_in(&registry.dir).map_err(internal)?;
        nelfie::storage::replace(&tmp.path().join("package.zip"), &data).map_err(internal)?;
        nelfie::storage::replace(
            &tmp.path().join("publication.json"),
            &serde_json::to_vec(&publication).map_err(internal)?,
        )
        .map_err(internal)?;
        // Published archives are immutable. Claim the ID and commit the new
        // archive under the same lock, even for different version numbers.
        let mut offers = registry.offers.write().unwrap();
        let offer = Offer {
            listing,
            publisher,
            publication,
            stats: Stats::default(),
        };
        validate_index(offers.iter().chain([&offer]))
            .map_err(|error| (StatusCode::CONFLICT, error.to_string()))?;
        fs::rename(tmp.path(), path).map_err(internal)?;
        offers.push(offer);
        Ok(StatusCode::CREATED)
    })
    .await
    .map_err(internal)?
}

async fn download(
    State(registry): State<Arc<Registry>>,
    Path((publisher, id, version)): Path<(String, String, Version)>,
) -> Result<([(header::HeaderName, &'static str); 1], Bytes), StatusCode> {
    if !valid_id(&publisher) || !valid_id(&id) || version.to_string().len() > 64 {
        return Err(StatusCode::BAD_REQUEST);
    }
    {
        let offers = registry.offers.read().unwrap();
        let offer = offers
            .iter()
            .find(|o| {
                o.publisher == publisher
                    && o.listing.manifest.id == id
                    && o.listing.manifest.version == version
            })
            .ok_or(StatusCode::NOT_FOUND)?;
        if registry
            .community
            .read()
            .unwrap()
            .review(&offer.listing.digest)
            == Review::Rejected
        {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let data = tokio::fs::read(
        registry
            .dir
            .join(filename(&publisher, &id, &version))
            .join("package.zip"),
    )
    .await
    .map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
        _ => internal(e),
    })?;
    Ok((
        [(header::CONTENT_TYPE, "application/zip")],
        Bytes::from(data),
    ))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Options::parse();
    let Some(settings) = args.file.load::<Settings>(
        "config/registry.toml",
        include_str!("../../../config/registry.example.toml"),
    )?
    else {
        return Ok(());
    };
    let addr = args.addr.unwrap_or(settings.addr);
    let data = args.data.unwrap_or(settings.data);
    let publishers = match std::env::var("NELFIE_REGISTRY_PUBLISHERS") {
        Ok(json) => Publishers::parse(&json)?,
        Err(std::env::VarError::NotPresent) => Publishers::default(),
        Err(error) => return Err(error.into()),
    };
    let mut registry = Registry::open(data.join("packages"), publishers)?;
    registry.bot = bot_token()?;
    if let Some(token) = &registry.bot {
        ensure!(
            registry
                .publishers
                .authenticate(&format!("Bearer {token}"))
                .is_none(),
            "公開用と連携用のトークンは別にしてください"
        );
    }
    let app = Router::new()
        .route("/v1/packages", get(list).post(publish))
        .route(
            "/v1/packages/community",
            axum::routing::post(community_action),
        )
        .route("/v1/packages/{publisher}/{id}/{version}", get(download))
        .with_state(Arc::new(registry));
    axum::serve(tokio::net::TcpListener::bind(addr).await?, app).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn publisher_identity_is_unique() {
        let token = "abcdefghijklmnopqrstuvwxyz123456";
        for json in [
            format!(r#"{{"a":"{token}","b":"{token}"}}"#),
            format!(r#"{{"a":"{token}","a":"{token}2"}}"#),
            format!(r#"{{"../":"{token}"}}"#),
        ] {
            assert!(Publishers::parse(&json).is_err());
        }
        let table = Publishers::parse(&format!(r#"{{"a":"{token}"}}"#)).unwrap();
        assert_eq!(
            table.authenticate(&format!("Bearer {token}")).as_deref(),
            Some("a")
        );
        assert!(table.authenticate(&format!("Bearer {token}2")).is_none());
    }

    #[tokio::test]
    #[ignore = "requires the Rust wasm32-unknown-unknown target"]
    async fn one_publisher_owns_all_versions_even_after_restart() -> Result<()> {
        use nelfie::{author, package};
        let tmp = tempfile::tempdir()?;
        let project = tmp.path().join("sample");
        author::new(&project)?;
        let runtime = Runtime::new()?;
        let pack = || package::pack(&runtime, &author::build(&project)?, None);
        let v1 = pack()?;
        let manifest = project.join("Cargo.toml");
        fs::write(
            &manifest,
            fs::read_to_string(&manifest)?.replace("0.1.0", "0.2.0"),
        )?;
        let v2 = pack()?;
        let dir = tmp.path().join("packages");
        let open = || {
            Registry::open(
                dir.clone(),
                Publishers::parse(&format!(
                    r#"{{"alice":"{}","bob":"{}"}}"#,
                    "a".repeat(32),
                    "b".repeat(32)
                ))?,
            )
            .map(Arc::new)
        };
        let request = |token: &str, zip: &[u8]| {
            Request::builder()
                .header(
                    header::AUTHORIZATION,
                    format!("Bearer {}", token.repeat(32)),
                )
                .header("X-Nelfie-Github", "https://github.com/example/sample")
                .header("X-Nelfie-Description", hex::encode("サンプル"))
                .body(axum::body::Body::from(zip.to_owned()))
                .unwrap()
        };
        let registry = open()?;
        assert!(open().is_err());
        use axum::response::IntoResponse;
        let submit = |registry, req| async move {
            publish(State(registry), req).await.into_response().status()
        };
        let (a, b) = tokio::join!(
            submit(registry.clone(), request("a", &v1)),
            submit(registry.clone(), request("b", &v2))
        );
        let (winner, other, missing) = match (a, b) {
            (StatusCode::CREATED, StatusCode::CONFLICT) => ("a", "b", &v2),
            (StatusCode::CONFLICT, StatusCode::CREATED) => ("b", "a", &v1),
            result => panic!("{result:?}"),
        };
        drop(registry);
        let registry = open()?;
        assert_eq!(
            submit(registry.clone(), request(other, missing)).await,
            StatusCode::CONFLICT
        );
        assert_eq!(
            submit(registry.clone(), request(winner, missing)).await,
            StatusCode::CREATED
        );
        assert_eq!(
            submit(registry.clone(), request(winner, missing)).await,
            StatusCode::CONFLICT
        );
        assert_eq!(registry.offers.read().unwrap().len(), 2);
        drop(registry);
        fs::write(dir.join("intruder!sample!0.1.0.zip"), v1)?;
        assert!(open().is_err());
        Ok(())
    }
}
