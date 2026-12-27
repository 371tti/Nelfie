use std::{
    collections::{HashMap, HashSet},
    fs,
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Bytes, to_bytes},
    extract::{Path, Request, State},
    http::{HeaderMap, StatusCode, header},
    routing::get,
};
use reqwest::{Client, RequestBuilder, Url};
use semver::Version;
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Visitor},
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    package::{Listing, MAX_PACKAGE, Package},
    runtime::{Definitions, Runtime, valid_id},
};

mod community;
use community::Community;
pub use community::{Action, Profile, Publication, ResultData, Review, Stats};

fn bot_token() -> Result<Option<String>> {
    match std::env::var("NELFIE_REGISTRY_BOT_TOKEN") {
        Ok(t) => {
            ensure!(
                t.len() >= 32 && t.bytes().all(|c| c.is_ascii_graphic()),
                "レジストリ連携トークンが不正です"
            );
            Ok(Some(t))
        }
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Offer {
    #[serde(flatten)]
    pub listing: Listing,
    pub publisher: String,
    pub publication: Publication,
    #[serde(default)]
    pub stats: Stats,
}

fn validate_index<'a>(offers: impl IntoIterator<Item = &'a Offer> + Clone) -> Result<()> {
    let mut definitions = Definitions::default();
    let mut owners = HashMap::new();
    let mut versions = HashSet::new();
    for offer in offers.clone() {
        let manifest = &offer.listing.manifest;
        ensure!(
            *owners.entry(&manifest.id).or_insert(&offer.publisher) == &offer.publisher,
            "プラグイン ID {} の公開者が重複しています",
            manifest.id
        );
        ensure!(
            versions.insert((&manifest.id, &manifest.version)),
            "プラグイン {} のバージョンが重複しています",
            manifest.id
        );
        definitions.register(manifest)?;
    }
    for offer in offers {
        definitions.check_references(&offer.listing.manifest)?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct Selection {
    pub publisher: String,
    pub id: String,
    pub version: Version,
    pub digest: String,
}

#[derive(Clone)]
pub struct RegistryClient {
    client: Client,
    endpoint: Url,
    token: Option<String>,
}

impl RegistryClient {
    pub fn new(url: &str) -> Result<Self> {
        let mut endpoint = Url::parse(url)?;
        let local = endpoint.host_str() == Some("localhost")
            || endpoint.host_str().is_some_and(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            });
        ensure!(
            endpoint.has_host()
                && endpoint.username().is_empty()
                && endpoint.password().is_none()
                && endpoint.query().is_none()
                && endpoint.fragment().is_none()
                && (endpoint.scheme() == "https" || (local && endpoint.scheme() == "http")),
            "パッケージレジストリには HTTPS またはループバックの HTTP URL を指定してください"
        );
        endpoint
            .path_segments_mut()
            .unwrap()
            .pop_if_empty()
            .extend(["v1", "packages"]);
        let mut builder = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60));
        if local {
            builder = builder.no_proxy();
        }
        Ok(Self {
            client: builder.build()?,
            endpoint,
            token: None,
        })
    }

    pub fn for_bot(url: &str) -> Result<Self> {
        let mut client = Self::new(url)?;
        client.token = bot_token()?;
        Ok(client)
    }

    pub fn writable(&self) -> bool {
        self.token.is_some()
    }

    pub async fn act(&self, actor: &str, action: &Action) -> Result<ResultData> {
        let url = self.endpoint.join("packages/community")?;
        let token = self
            .token
            .as_ref()
            .context("レジストリへの書き込みが設定されていません")?;
        let data = Self::request(
            self.client
                .post(url)
                .bearer_auth(token)
                .header("X-Nelfie-Actor", actor)
                .json(action),
            4 << 20,
        )
        .await?;
        Ok(serde_json::from_slice(&data)?)
    }

    pub fn origin(&self) -> String {
        self.endpoint.join("../").unwrap().into()
    }

    async fn request(request: RequestBuilder, limit: usize) -> Result<Vec<u8>> {
        let mut response = request.send().await?;
        let status = response.status();
        ensure!(
            status.is_success()
                || matches!(
                    status,
                    StatusCode::CONFLICT
                        | StatusCode::UNPROCESSABLE_ENTITY
                        | StatusCode::BAD_REQUEST
                ),
            "パッケージレジストリのリクエストに失敗しました ({status})"
        );
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                data.len() + chunk.len() <= limit,
                "パッケージレジストリの応答が大きすぎます"
            );
            data.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            let reason: String = String::from_utf8_lossy(&data)
                .chars()
                .filter(|c| !c.is_control())
                .take(512)
                .collect();
            anyhow::bail!("{reason} ({status})");
        }
        Ok(data)
    }

    pub async fn list(&self, viewer: &str) -> Result<Vec<Offer>> {
        let mut request = self.client.get(self.endpoint.clone());
        if let Some(token) = &self.token {
            request = request.bearer_auth(token).header("X-Nelfie-Actor", viewer);
        }
        let data = Self::request(request, 16 << 20).await?;
        let offers: Vec<Offer> = serde_json::from_slice(&data)?;
        for offer in &offers {
            ensure!(valid_id(&offer.publisher), "公開者 ID が不正です");
            offer.listing.manifest.validate()?;
            offer.publication.validate()?;
            ensure!(
                offer.publisher == offer.publication.author.id,
                "公開者 ID が一致しません"
            );
        }
        validate_index(&offers)?;
        Ok(offers)
    }

    pub async fn download(&self, selection: &Selection) -> Result<Vec<u8>> {
        ensure!(
            valid_id(&selection.publisher) && valid_id(&selection.id),
            "不正なパッケージ ID です"
        );
        let mut url = self.endpoint.clone();
        url.path_segments_mut().unwrap().extend([
            &selection.publisher,
            &selection.id,
            &selection.version.to_string(),
        ]);
        Self::request(self.client.get(url), MAX_PACKAGE).await
    }

    pub async fn publish(
        &self,
        bytes: Vec<u8>,
        token: Option<&str>,
        github: &str,
        description: &str,
        actor: Option<&Profile>,
    ) -> Result<()> {
        ensure!(bytes.len() <= MAX_PACKAGE, "配布物が大きすぎます");
        let token = token
            .or(self.token.as_deref())
            .context("公開用トークンがありません")?;
        let mut request = self.client.post(self.endpoint.clone());
        if let Some(actor) = actor {
            request = request.header("X-Nelfie-Profile", hex::encode(serde_json::to_vec(actor)?));
        }
        let request = request
            .header("X-Nelfie-Github", github)
            .header("X-Nelfie-Description", hex::encode(description))
            .bearer_auth(token)
            .header(header::CONTENT_TYPE, "application/zip")
            .body(bytes);
        Self::request(request, 65536).await?;
        Ok(())
    }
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
        crate::storage::replace(&tmp.path().join("package.zip"), &data).map_err(internal)?;
        crate::storage::replace(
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

pub async fn serve(addr: SocketAddr, data: PathBuf) -> Result<()> {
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
    fn published_contracts_are_immutable_and_references_cannot_define_them() -> Result<()> {
        use serde_json::json;
        let v1: Offer = serde_json::from_value(json!({
            "publication":{"github":"https://github.com/alice/math","description":"Math","author":{"id":"alice","name":"Alice"}},"publisher":"alice","digest":"digest","fields":[],"groups":{},
            "id":"math","version":"1.0.0","description":"Math","commands":[],
            "provides":[{"name":"math/integer@1.double","description":"Double an integer",
                "parameters":{"type":"object","properties":{"n":{"type":"integer","minimum":1}}},
                "output":"json","result":{"type":"integer"},"uses":[],"discoverable":true}]
        }))?;
        let mut v2 = v1.clone();
        v2.listing.manifest.version = Version::new(2, 0, 0);
        v2.listing.manifest.provides[0].description = "Twice the input".into();
        validate_index([&v1, &v2])?;
        v2.listing.manifest.provides[0].parameters["properties"]["n"]["minimum"] = json!(2);
        assert!(validate_index([&v2, &v1]).is_err());
        v2.listing.manifest.provides[0].name = "math/integer@2.double".into();
        validate_index([&v1, &v2])?;
        let mut other = v1.clone();
        other.publisher = "bob".into();
        other.listing.manifest.id = "alternate".into();
        other.listing.manifest.provides[0].name = "alternate/integer@1.double".into();
        other.listing.manifest.provides[0].implements = Some("math/integer@1".into());
        assert!(validate_index([&other]).is_err());
        validate_index([&other, &v1])?;
        other.listing.manifest.provides[0].result = Some(json!({"type":"string"}));
        assert!(validate_index([&other, &v1]).is_err());
        Ok(())
    }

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
        use crate::{author, package};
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

    #[tokio::test]
    async fn restricts_registry_transport() {
        assert_eq!(
            RegistryClient::new("https://EXAMPLE.org:443/registry")
                .unwrap()
                .origin(),
            "https://example.org/registry/"
        );
        assert!(RegistryClient::new("http://127.0.0.1.example.org").is_err());
        assert!(RegistryClient::new("https://user@example.org").is_err());
        assert!(RegistryClient::new("http://[::1]:8080").is_ok());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client =
            RegistryClient::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let app = Router::new()
            .route(
                "/v1/packages",
                get(async || axum::response::Redirect::temporary("/other")),
            )
            .route("/other", get(async || "[]"));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert!(client.list("local-admin").await.is_err());
    }
}
