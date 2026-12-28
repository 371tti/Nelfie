use crate::app::updates::{MAX_UPDATES, Planned, Update};
use anyhow::{Context, Result, bail};
use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::Semaphore;
use tower_http::services::{ServeDir, ServeFile};

use crate::{
    App, Reply,
    app::{Actor, Change, Delivery, GuildView, Origin, Source},
    auth::{Auth, Identity},
    config::Values,
    package::{Listing, MAX_PACKAGE},
    policy::{self, Availability, Grants},
    registry::{Action as RegistryAction, Offer, RegistryClient, Review, Selection},
    runtime::{Requirement, valid_id},
};

#[derive(Clone)]
struct Web {
    app: App,
    auth: Auth,
    registry: Option<RegistryClient>,
    compilers: Arc<Semaphore>,
    reviews: Arc<tokio::sync::Mutex<()>>,
}

struct Failure(anyhow::Error);
impl From<anyhow::Error> for Failure {
    fn from(error: anyhow::Error) -> Self {
        Self(error)
    }
}
type Api<T> = Result<T, Failure>;
fn error(code: StatusCode, message: &str) -> Response {
    (code, Json(json!({"error":message}))).into_response()
}
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        if let Some(key) = self.0.downcast_ref::<crate::config::SettingKey>() {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({
                    "field":key.0, "error":format!("{:#}", self.0)
                })),
            )
                .into_response();
        }
        error(StatusCode::BAD_REQUEST, &format!("{:#}", self.0))
    }
}

async fn guard(
    State(w): State<Web>,
    Path(params): Path<HashMap<String, String>>,
    mut request: Request,
    next: Next,
) -> Response {
    let guild = match params.get("guild").map(|s| s.parse::<u64>()).transpose() {
        Ok(id) => id,
        Err(_) => return error(StatusCode::BAD_REQUEST, "Guild ID が不正です"),
    };
    let headers = request.headers();
    if request.method() == Method::POST && !headers.get("x-nelfie").is_some_and(|v| v == "1") {
        return error(StatusCode::FORBIDDEN, "管理画面から操作してください");
    }
    let session = match w
        .auth
        .authorize(headers, guild, request.method() != Method::GET)
        .await
    {
        Ok(session) => session,
        Err(response) => return response,
    };
    request.extensions_mut().insert(session.actor.clone());
    request.extensions_mut().insert(session);
    let response = next.run(request).await;
    if response.status().is_client_error()
        && !response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v == "application/json")
    {
        return error(response.status(), "リクエストの形式またはサイズが不正です");
    }
    response
}

fn read_header(headers: &HeaderMap, name: &str) -> Result<String> {
    Ok(headers
        .get(name)
        .and_then(|h| h.to_str().ok())
        .context("確認情報がありません。画面を再読み込みしてください")?
        .to_owned())
}

fn revision(headers: &HeaderMap) -> Result<String> {
    let tag = read_header(headers, "if-match")?;
    Ok(tag
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .context("構成のバージョンが不正です")?
        .to_owned())
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Api<T> {
    Ok(tokio::task::spawn_blocking(f)
        .await
        .context("ホスト処理に失敗しました")??)
}
impl Web {
    async fn compile<T: Send + 'static>(
        &self,
        f: impl FnOnce(App) -> Result<T> + Send + 'static,
    ) -> Api<T> {
        let permit = self
            .compilers
            .clone()
            .try_acquire_owned()
            .context("検証処理が混み合っています")?;
        let app = self.app.clone();
        blocking(move || {
            let _permit = permit;
            f(app)
        })
        .await
    }
}

async fn guild(State(w): State<Web>, Path(id): Path<u64>) -> Api<Json<GuildView>> {
    Ok(Json(blocking(move || w.app.view(id)).await?))
}
#[derive(Serialize)]
struct CatalogItem<T> {
    update: bool,
    budget: crate::resources::Budget,
    #[serde(flatten)]
    package: T,
    availability: Availability,
    permissions: policy::Permissions,
}

impl Web {
    // Serialize fetching and applying snapshots with moderation writes. A slow
    // response from before a review must not undo the new decision.
    async fn fetch_reviews(&self, registry: &RegistryClient, viewer: &str) -> Result<Vec<Offer>> {
        let offers = registry.list(viewer).await.map_err(|e| {
            eprintln!("パッケージレジストリの取得に失敗しました。{e:#}");
            anyhow::anyhow!(
                "パッケージ一覧を取得できません。導入済みのプラグインは引き続き利用できます。"
            )
        })?;
        if !self.app.official_host() {
            return Ok(offers);
        }
        let app = self.app.clone();
        let origin = registry.origin();
        tokio::task::spawn_blocking(move || {
            app.sync_reviews(&origin, &offers)?;
            Ok(offers)
        })
        .await?
    }
}

async fn catalog(w: &Web, user: &Identity) -> Result<Vec<CatalogItem<Offer>>> {
    let Some(registry) = &w.registry else {
        return Ok(Vec::new());
    };
    let _guard = w.reviews.lock().await;
    let offers = w.fetch_reviews(registry, &user.profile.id).await?;
    Ok(offers
        .into_iter()
        .filter(|offer| user.admin || offer.stats.review != Review::Rejected)
        .map(|offer| {
            let source = Source {
                registry: registry.origin(),
                publisher: offer.publisher.clone(),
            };
            CatalogItem {
                update: false,
                budget: w.app.budget(&offer.listing.manifest),
                availability: if offer.stats.review == Review::Rejected {
                    Availability::Rejected
                } else {
                    w.app.availability(Some(&source), &offer.listing)
                },
                permissions: policy::permissions(&offer.listing.manifest),
                package: offer,
            }
        })
        .collect())
}

impl CatalogItem<Offer> {
    fn reviewed(&self) -> bool {
        self.availability == Availability::Available
            && self.package.stats.review == Review::Approved
    }
}

async fn guild_catalog(w: &Web, user: &Identity, guild: u64) -> Result<Vec<CatalogItem<Offer>>> {
    let mut items = catalog(w, user).await?;
    if let Some(registry) = &w.registry {
        let digests = w.app.update_digests(
            guild,
            &registry.origin(),
            items.iter().filter(|o| o.reviewed()).map(|o| &o.package),
        )?;
        for item in &mut items {
            item.update = digests.contains(&item.package.listing.digest);
        }
    }
    Ok(items)
}

async fn guild_registry(
    State(w): State<Web>,
    Path(guild): Path<u64>,
    Extension(user): Extension<Identity>,
) -> Api<Json<Vec<CatalogItem<Offer>>>> {
    Ok(Json(guild_catalog(&w, &user, guild).await?))
}

async fn reviewed(w: &Web, user: &Identity) -> Result<Vec<Offer>> {
    Ok(catalog(w, user)
        .await?
        .into_iter()
        .filter(CatalogItem::reviewed)
        .map(|o| o.package)
        .collect())
}

#[derive(Deserialize)]
struct PlanQuery {
    revision: String,
    digest: Option<String>,
}

async fn plan_updates(
    State(w): State<Web>,
    Path((guild, id)): Path<(u64, String)>,
    Extension(user): Extension<Identity>,
    axum::extract::Query(query): axum::extract::Query<PlanQuery>,
) -> Api<Json<Vec<Planned>>> {
    let registry = w.registry.as_ref().context("レジストリが未設定です")?;
    let offers = reviewed(&w, &user).await?;
    Ok(Json(w.app.plan_updates(
        guild,
        &query.revision,
        &registry.origin(),
        &id,
        query.digest.as_deref(),
        &offers,
    )?))
}

async fn update(
    State(w): State<Web>,
    Path(guild): Path<u64>,
    Extension(user): Extension<Identity>,
    headers: HeaderMap,
    Json(updates): Json<Vec<Update>>,
) -> Api<StatusCode> {
    let revision = revision(&headers)?;
    let registry = w.registry.as_ref().context("レジストリが未設定です")?;
    if !(1..=MAX_UPDATES).contains(&updates.len()) {
        return Err(Failure(anyhow::anyhow!(
            "一度に更新できるのは 1〜8 件です。"
        )));
    }
    let offers = reviewed(&w, &user).await?;
    let permit = w
        .compilers
        .clone()
        .try_acquire_owned()
        .context("検証処理が混み合っています")?;
    let mut items = Vec::new();
    for update in updates {
        let s = &update.selection;
        if !offers.iter().any(|o| {
            o.publisher == s.publisher
                && o.listing.manifest.id == s.id
                && o.listing.manifest.version == s.version
                && o.listing.digest == s.digest
        }) {
            return Err(Failure(anyhow::anyhow!(
                "{} の審査状態または配布物が変更されました。更新を再確認してください。",
                s.id
            )));
        }
        let bytes = registry.download(s).await?;
        items.push((update, bytes));
    }
    let origin = registry.origin();
    blocking(move || {
        let _permit = permit;
        w.app.update(guild, &revision, origin, items)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn registry_list(
    State(w): State<Web>,
    Extension(user): Extension<Identity>,
) -> Api<Json<Vec<CatalogItem<Offer>>>> {
    Ok(Json(catalog(&w, &user).await?))
}

#[derive(Deserialize)]
struct ProviderSearch {
    id: String,
    requirement: Requirement,
}

async fn registry_providers(
    State(w): State<Web>,
    Path(guild): Path<u64>,
    Extension(user): Extension<Identity>,
    Json(search): Json<ProviderSearch>,
) -> Api<Json<Vec<CatalogItem<Offer>>>> {
    if !valid_id(&search.id) {
        return Err(Failure(anyhow::anyhow!("呼び出し元の ID が不正です")));
    }
    search.requirement.validate(&search.id)?;
    let mut catalog = guild_catalog(&w, &user, guild).await?;
    let excluded = w.app.excluded_providers(guild, &search.id)?;
    catalog.retain(|item| {
        let provider = &item.package.listing.manifest;
        item.availability == Availability::Available
            && !excluded.contains(&provider.id)
            && search.requirement.accepts(provider)
    });
    Ok(Json(catalog))
}

#[derive(Deserialize)]
struct Candidates {
    id: String,
    requires: Vec<Requirement>,
}

async fn candidates(
    State(w): State<Web>,
    Path(id): Path<u64>,
    Json(input): Json<Candidates>,
) -> Api<Json<std::collections::BTreeMap<String, Vec<String>>>> {
    Ok(Json(w.app.candidates(id, &input.id, &input.requires)?))
}

async fn registry_access(State(w): State<Web>) -> Json<bool> {
    Json(w.registry.is_some_and(|r| r.writable()))
}

async fn publish(
    State(w): State<Web>,
    Extension(user): Extension<Identity>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Api<StatusCode> {
    let registry = w.registry.context("レジストリが未設定です")?;
    let github = read_header(&headers, "x-nelfie-github")?;
    let description = String::from_utf8(
        hex::decode(read_header(&headers, "x-nelfie-description")?).context("説明が不正です")?,
    )
    .context("説明が不正です")?;
    registry
        .publish(
            bytes.to_vec(),
            None,
            &github,
            &description,
            Some(&user.profile),
        )
        .await?;
    Ok(StatusCode::CREATED)
}

async fn community(
    State(w): State<Web>,
    Extension(user): Extension<Identity>,
    Json(action): Json<RegistryAction>,
) -> Api<Response> {
    if action.admin_only() && !user.admin {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "管理者モードで操作してください",
        ));
    }
    let registry = w.registry.as_ref().context("レジストリが未設定です")?;
    let _lock = if matches!(action, RegistryAction::Review { .. }) {
        Some(w.reviews.lock().await)
    } else {
        None
    };
    let data = registry.act(&user.profile.id, &action).await?;
    if let Some(retry) = data.retry_at {
        return Ok((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error":"通報は1時間に1回までです。","retry_at":retry})),
        )
            .into_response());
    }
    if let RegistryAction::Review { digest, review } = action {
        let offers = w.fetch_reviews(registry, &user.profile.id).await.context(
            "審査結果を登録しましたが、Bot への同期が完了していません。再読み込みしてください。",
        )?;
        if !offers
            .iter()
            .any(|o| o.listing.digest == digest && o.stats.review == review)
        {
            return Err(Failure(anyhow::anyhow!(
                "審査状態が変更されました。再読み込みしてください。"
            )));
        }
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    Ok(Json(data).into_response())
}

async fn inspect(State(w): State<Web>, bytes: Bytes) -> Api<Json<CatalogItem<Listing>>> {
    let listing = w
        .compile(move |app| Ok(app.inspect(&bytes)?.listing()))
        .await?;
    Ok(Json(CatalogItem {
        update: false,
        budget: w.app.budget(&listing.manifest),
        availability: w.app.availability(None, &listing),
        permissions: policy::permissions(&listing.manifest),
        package: listing,
    }))
}
async fn upload(
    State(w): State<Web>,
    Path(id): Path<u64>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Api<StatusCode> {
    let expected = revision(&headers)?;
    let digest = read_header(&headers, "x-nelfie-digest")?;
    let aliases = serde_json::from_str(&read_header(&headers, "x-nelfie-aliases")?)
        .context("コマンド名の指定が不正です")?;
    let providers = serde_json::from_str(&read_header(&headers, "x-nelfie-providers")?)
        .context("提供元の指定が不正です")?;
    let grants = serde_json::from_str(&read_header(&headers, "x-nelfie-grants")?)
        .context("操作権限の指定が不正です")?;
    w.compile(move |app| {
        app.install(
            id,
            &expected,
            &bytes,
            Delivery::Local { digest, grants },
            aliases,
            providers,
        )
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Install {
    #[serde(flatten)]
    selection: Selection,
    #[serde(default)]
    aliases: Values,
    #[serde(default)]
    grants: Grants,
    #[serde(default)]
    providers: Values,
}
async fn install(
    State(w): State<Web>,
    Path(id): Path<u64>,
    headers: HeaderMap,
    Extension(user): Extension<Identity>,
    Json(input): Json<Install>,
) -> Api<StatusCode> {
    let expected = revision(&headers)?;
    let registry = w
        .registry
        .as_ref()
        .context("パッケージレジストリが設定されていません")?;
    let selected = &input.selection;
    if !catalog(&w, &user).await?.iter().any(|item| {
        let offer = &item.package;
        item.availability == Availability::Available
            && offer.publisher == selected.publisher
            && offer.listing.manifest.id == selected.id
            && offer.listing.manifest.version == selected.version
            && offer.listing.digest == selected.digest
    }) {
        return Err(Failure(anyhow::anyhow!(
            "このバージョンを導入できません。最新の審査状態と利用条件を確認してください。"
        )));
    }
    let bytes = registry.download(&input.selection).await?;
    let delivery = Delivery::Registry {
        origin: registry.origin(),
        selection: input.selection,
        grants: input.grants,
    };
    w.compile(move |app| {
        app.install(
            id,
            &expected,
            &bytes,
            delivery,
            input.aliases,
            input.providers,
        )
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Action {
    values: Option<Values>,
}
async fn change(
    State(w): State<Web>,
    Path((id, plugin, action)): Path<(u64, String, String)>,
    headers: HeaderMap,
    Json(input): Json<Action>,
) -> Api<StatusCode> {
    let expected = revision(&headers)?;
    blocking(move || {
        let change = match (action.as_str(), input.values) {
            ("enable", None) => Change::Enable,
            ("disable", None) => Change::Disable,
            ("remove", None) => Change::Remove,
            ("apis", Some(values)) => Change::Apis(values),
            ("providers", Some(values)) => Change::Providers(values),
            ("settings", Some(values)) => Change::Settings(values),
            _ => bail!("操作が不正です"),
        };
        w.app.change(id, &expected, &plugin, change)
    })
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
#[derive(Deserialize)]
struct Run {
    command: String,
    arguments: Values,
}
#[derive(Deserialize)]
struct Completion {
    command: String,
    arguments: Values,
    focused: String,
}
async fn complete(
    State(w): State<Web>,
    Path(id): Path<u64>,
    headers: HeaderMap,
    Extension(session): Extension<String>,
    Json(input): Json<Completion>,
) -> Api<Json<Vec<(String, String)>>> {
    let expected = revision(&headers)?;
    let origin = Origin::Web {
        session,
        revision: &expected,
    };
    let (_, choices) = w
        .app
        .complete(id, origin, &input.command, input.arguments, input.focused)
        .await?;
    Ok(Json(choices))
}

async fn run(
    State(w): State<Web>,
    Path(id): Path<u64>,
    headers: HeaderMap,
    Extension(session): Extension<String>,
    Json(input): Json<Run>,
) -> Api<Response> {
    let expected = revision(&headers)?;
    let reply = w
        .app
        .run(
            id,
            Origin::Web {
                session,
                revision: &expected,
            },
            &input.command,
            input.arguments,
        )
        .await?;
    Ok(render(reply)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Interaction {
    custom_id: String,
    fields: Option<Values>,
}
async fn interact(
    State(w): State<Web>,
    Path(id): Path<u64>,
    Extension(session): Extension<String>,
    Json(input): Json<Interaction>,
) -> Api<Response> {
    Ok(render(
        w.app
            .interact(id, Actor::Web(session), &input.custom_id, input.fields)
            .await?,
    )?)
}

fn render(reply: Reply) -> Result<Response> {
    Ok(match reply {
        Reply::Embed { embed, buttons } => {
            Json(json!({"content":crate::embed_text(&embed),"embed":embed,"buttons":buttons}))
                .into_response()
        }
        Reply::Buttons { content, buttons } => {
            Json(json!({"content":content,"buttons":buttons})).into_response()
        }
        Reply::Form {
            custom_id,
            title,
            fields,
        } => Json(json!({"form":{"custom_id":custom_id,"title":title,"fields":fields}}))
            .into_response(),
        Reply::Text(content) => Json(json!({"content":content})).into_response(),
        Reply::Attachments(mut files) if files.len() == 1 => {
            let file = files.pop().unwrap();
            (
                [
                    (header::CONTENT_TYPE, file.media.clone()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!(
                            "attachment; filename*=UTF-8''{}",
                            percent_encoding::utf8_percent_encode(
                                &file.filename,
                                percent_encoding::NON_ALPHANUMERIC
                            )
                        ),
                    ),
                ],
                Bytes::from_owner(file),
            )
                .into_response()
        }
        Reply::Attachments(files) => {
            use std::io::{Cursor, Write};
            let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
            for (index, file) in files.iter().enumerate() {
                zip.start_file(
                    format!("{}-{}", index + 1, file.filename),
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Stored),
                )?;
                zip.write_all(&file.bytes)?;
            }
            (
                [
                    (header::CONTENT_TYPE, "application/zip"),
                    (
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=files.zip",
                    ),
                ],
                zip.finish()?.into_inner(),
            )
                .into_response()
        }
    })
}

pub fn router(
    app: App,
    auth: Auth,
    registry: Option<RegistryClient>,
    local: bool,
    web_dir: &std::path::Path,
) -> Router {
    let w = Web {
        app,
        auth: auth.clone(),
        registry,
        compilers: Arc::new(Semaphore::new(2)),
        reviews: Arc::default(),
    };
    if w.app.official_host()
        && let Some(client) = w.registry.clone()
    {
        let sync = w.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                let _guard = sync.reviews.lock().await;
                if let Err(error) = sync.fetch_reviews(&client, "nelfie").await {
                    eprintln!("公式レジストリの審査同期に失敗しました。{error:#}");
                }
            }
        });
    }
    let mut api = Router::new()
        .route("/api/registry", get(registry_list))
        .route("/api/registry/access", get(registry_access))
        .route("/api/registry/community", post(community))
        .route(
            "/api/guilds/{guild}/registry",
            get(guild_registry).post(registry_providers),
        )
        .route("/api/guilds/{guild}", get(guild))
        .route("/api/guilds/{guild}/run", post(run))
        .route("/api/guilds/{guild}/providers", post(candidates))
        .route("/api/guilds/{guild}/complete", post(complete))
        .route("/api/guilds/{guild}/interact", post(interact))
        .route("/api/guilds/{guild}/install", post(install))
        .route("/api/guilds/{guild}/updates/{id}", get(plan_updates))
        .route("/api/guilds/{guild}/updates", post(update))
        .route(
            "/api/guilds/{guild}/plugins/{plugin}/{action}",
            post(change),
        )
        .layer(DefaultBodyLimit::max(128 << 10));
    if w.registry.as_ref().is_some_and(RegistryClient::writable) {
        api = api.merge(
            Router::new()
                .route("/api/registry/publish", post(publish))
                .route("/api/registry/inspect", post(inspect))
                .layer(DefaultBodyLimit::max(MAX_PACKAGE)),
        );
    }
    if local {
        api = api.merge(
            Router::new()
                .route("/api/inspect", post(inspect))
                .route("/api/guilds/{guild}/upload", post(upload))
                .layer(DefaultBodyLimit::max(MAX_PACKAGE)),
        );
    }
    api.route_layer(middleware::from_fn_with_state(w.clone(), guard))
        .with_state(w)
        .merge(auth.routes())
        .merge(dashboard(web_dir))
        .layer(middleware::from_fn(response_headers))
}

fn dashboard(web_dir: &std::path::Path) -> Router {
    let dashboard = ServeFile::new(web_dir.join("index.html"));
    Router::new()
        .route_service("/guilds/{guild}", dashboard.clone())
        .route_service("/guilds/{guild}/plugins/{plugin}", dashboard.clone())
        .route_service("/registry", dashboard)
        .fallback_service(ServeDir::new(web_dir))
        .layer(middleware::from_fn(cache_assets))
}

async fn cache_assets(request: Request, next: Next) -> Response {
    // Match only real asset paths. Dashboard routes can end in a plugin ID.
    let path = request.uri().path();
    let cache = if path.starts_with("/liner-css/static/fonts/") && path.ends_with(".woff2") {
        "public, max-age=2592000"
    } else if path == "/favicon.ico"
        || (path.starts_with("/static/icons/") || path.starts_with("/liner-css/static/icons/"))
            && path.ends_with(".svg")
    {
        "public, max-age=86400"
    } else {
        // HTML, JS and CSS revalidate through ServeDir's Last-Modified handling.
        "no-cache"
    };
    let mut response = next.run(request).await;
    if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, cache.parse().unwrap());
    }
    response
}

async fn response_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    let policy = "default-src 'self'; img-src 'self' blob: https://cdn.discordapp.com; media-src blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'";
    headers.insert(header::CONTENT_SECURITY_POLICY, policy.parse().unwrap());
    headers.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    headers
        .entry(header::CACHE_CONTROL)
        .or_insert("no-store".parse().unwrap());
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    #[tokio::test]
    async fn only_public_assets_can_be_reused_without_revalidation() {
        let routes = Router::new()
            .route("/api/me", get(|| async { Json(json!({"user":"private"})) }))
            .merge(dashboard(std::path::Path::new("web")))
            .layer(middleware::from_fn(response_headers));
        let request = |path: &str| Request::get(path).body(axum::body::Body::empty()).unwrap();
        for (path, policy) in [
            (
                "/liner-css/static/fonts/UDEVGothicHSLG-Regular.woff2",
                "public, max-age=2592000",
            ),
            ("/static/icons/package.svg", "public, max-age=86400"),
            ("/app.js", "no-cache"),
            ("/management.css", "no-cache"),
            ("/guilds/42/plugins/example.svg", "no-cache"),
        ] {
            let response = routes.clone().oneshot(request(path)).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let headers = response.headers();
            assert_eq!(headers[header::CACHE_CONTROL], policy);
            let mut check = request(path);
            check.headers_mut().insert(
                header::IF_MODIFIED_SINCE,
                headers[header::LAST_MODIFIED].clone(),
            );
            let cached = routes.clone().oneshot(check).await.unwrap();
            assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
            assert_eq!(cached.headers()[header::CACHE_CONTROL], policy);
        }
        for path in ["/api/me", "/static/icons/missing.svg"] {
            let response = routes.clone().oneshot(request(path)).await.unwrap();
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        }
    }
}
