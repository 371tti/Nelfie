use crate::{
    package::{Listing, MAX_PACKAGE},
    runtime::{Definitions, valid_id},
};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, RequestBuilder, StatusCode, Url, header};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

mod community;
pub use community::{Action, Profile, Publication, Report, ResultData, Review, Score, Stats, Vote};

pub fn bot_token() -> Result<Option<String>> {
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
    pub stats: Stats,
}

pub fn validate_index<'a>(offers: impl IntoIterator<Item = &'a Offer> + Clone) -> Result<()> {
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
        if status.is_server_error() {
            response.error_for_status_ref()?;
        }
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
        let mut request = self
            .client
            .get(self.endpoint.clone())
            .header(header::CACHE_CONTROL, "no-cache");
        if let Some(token) = &self.token {
            request = request.bearer_auth(token).header("X-Nelfie-Actor", viewer);
        }
        let data = Self::request(request, 16 << 20).await?;
        let offers: Vec<Offer> = serde_json::from_slice(&data)?;
        let mut digests = HashSet::new();
        for offer in &offers {
            let digest = &offer.listing.digest;
            ensure!(
                digest.len() == 64
                    && digest.bytes().all(|b| b.is_ascii_hexdigit())
                    && digests.insert(digest),
                "配布物のダイジェストが不正または重複しています"
            );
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};

    #[test]
    fn published_contracts_are_immutable_and_references_cannot_define_them() -> Result<()> {
        use serde_json::json;
        let v1: Offer = serde_json::from_value(json!({
            "stats": Stats::default(),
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
