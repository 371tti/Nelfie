use crate::{App, registry::Profile};
use anyhow::{Result, bail, ensure};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashMap,
    env,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use twilight_model::{guild::Permissions, user::CurrentUserGuild};

const MAX_AGE: u64 = 3600;
const STATE_AGE: u64 = 300;
const API: &str = "https://discord.com/api/v10";

#[derive(Clone)]
pub struct Auth(Arc<Inner>);

struct Inner {
    login: Login,
    client: Client,
    app: App,
    admins: Vec<u64>,
    local_upload: bool,
    sessions: Mutex<HashMap<String, Session>>,
    states: Mutex<HashMap<String, Instant>>,
}

enum Login {
    Local {
        key: String,
        host: String,
    },
    Discord {
        id: String,
        secret: String,
        redirect: String,
        secure: bool,
    },
}

#[derive(Clone)]
struct Session {
    user: Identity,
    eligible: bool,
    token: Option<String>,
    expires: Instant,
    guilds: Arc<tokio::sync::Mutex<Option<GuildCheck>>>,
}

enum GuildCheck {
    Valid(Instant, Arc<[CurrentUserGuild]>),
    Limited(Instant),
}

impl Session {
    async fn guilds(
        &self,
        request: reqwest::RequestBuilder,
        fresh: bool,
    ) -> Api<Arc<[CurrentUserGuild]>> {
        // Coalesce concurrent reads, including the dashboard's command-sync poll.
        // Never fall back to stale permissions on a failed recheck.
        let mut cached = self.guilds.lock().await;
        let now = Instant::now();
        match cached.as_ref() {
            Some(GuildCheck::Valid(until, guilds)) if !fresh && *until > now => {
                return Ok(guilds.clone());
            }
            Some(GuildCheck::Limited(until)) if *until > now => {
                return Err(rate_limit((*until - now).as_secs_f64()));
            }
            _ => {}
        }
        *cached = None;
        let token = self.token.as_deref().ok_or_else(unauthorized)?;
        let result: Api<Vec<CurrentUserGuild>> = discord(request.bearer_auth(token)).await;
        match result {
            Ok(guilds) => {
                let guilds: Arc<[_]> = guilds.into();
                *cached = Some(GuildCheck::Valid(
                    Instant::now() + Duration::from_secs(15),
                    guilds.clone(),
                ));
                Ok(guilds)
            }
            Err(response) => {
                if let Some(seconds) = response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|h| h.to_str().ok())
                    .and_then(|s| s.parse().ok())
                {
                    *cached = Some(GuildCheck::Limited(
                        Instant::now() + Duration::from_secs(seconds),
                    ));
                }
                Err(response)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Identity {
    pub actor: String,
    pub profile: Profile,
    pub admin: bool,
}

#[derive(Serialize)]
struct Guild {
    id: String,
    name: String,
    icon: Option<String>,
}

type Api<T> = Result<T, Response>;

fn random_key() -> String {
    hex::encode(rand::random::<[u8; 32]>())
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":message}))).into_response()
}
fn unauthorized() -> Response {
    error(StatusCode::UNAUTHORIZED, "ログインしてください。")
}
fn forbidden() -> Response {
    error(StatusCode::FORBIDDEN, "操作する権限がありません。")
}
fn upstream(_: reqwest::Error) -> Response {
    error(StatusCode::BAD_GATEWAY, "Discord に接続できませんでした。")
}

fn rate_limit(seconds: f64) -> Response {
    let seconds = seconds.ceil().clamp(1., 86400.) as u64;
    let mut response = error(
        StatusCode::TOO_MANY_REQUESTS,
        &format!(
            "Discord の認証リクエストが混み合っています。{seconds} 秒後に再試行してください。"
        ),
    );
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, seconds.into());
    response
}

async fn discord<T: serde::de::DeserializeOwned>(request: reqwest::RequestBuilder) -> Api<T> {
    let response = request.send().await.map_err(upstream)?;
    match response.status() {
        StatusCode::OK => response.json().await.map_err(upstream),
        StatusCode::UNAUTHORIZED | StatusCode::BAD_REQUEST => Err(unauthorized()),
        StatusCode::TOO_MANY_REQUESTS => {
            let delay = response
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|d| d.is_finite());
            let seconds = match delay {
                Some(value) => value,
                None => response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|body| body["retry_after"].as_f64())
                    .unwrap_or(5.0),
            };
            Err(rate_limit(seconds))
        }
        _ => Err(error(
            StatusCode::BAD_GATEWAY,
            "Discord で認証を確認できませんでした。",
        )),
    }
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|s| s.split(';'))
        .filter_map(|s| s.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

impl Auth {
    pub async fn new(
        addr: SocketAddr,
        app: App,
        local_upload: bool,
        mut admins: Vec<u64>,
        bot: Option<&twilight_http::Client>,
    ) -> Result<Self> {
        let login = match (
            env::var_os("DISCORD_CLIENT_ID"),
            env::var_os("DISCORD_CLIENT_SECRET"),
            env::var_os("DISCORD_REDIRECT_URI"),
        ) {
            (None, None, None) => {
                ensure!(
                    addr.ip().is_loopback(),
                    "ローカルログインはループバックのみ使用できます"
                );
                let key = random_key();
                eprintln!("ローカルログイン URL (共有禁止) http://{addr}/auth/login?key={key}");
                Login::Local {
                    key,
                    host: addr.to_string(),
                }
            }
            (Some(id), Some(secret), Some(redirect)) => {
                let id = id
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid DISCORD_CLIENT_ID"))?;
                let secret = secret
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid DISCORD_CLIENT_SECRET"))?;
                let redirect = redirect
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("invalid DISCORD_REDIRECT_URI"))?;
                ensure!(
                    id.parse::<u64>()? > 0 && !secret.trim().is_empty(),
                    "invalid Discord credentials"
                );
                let url = Url::parse(&redirect)?;
                let secure = url.scheme() == "https";
                let local = url.host_str() == Some("localhost")
                    || url.host_str().is_some_and(|host| {
                        host.trim_matches(['[', ']'])
                            .parse::<IpAddr>()
                            .is_ok_and(|ip| ip.is_loopback())
                    });
                ensure!(
                    (secure || (url.scheme() == "http" && local && addr.ip().is_loopback()))
                        && url.path() == "/auth/callback"
                        && url.query().is_none()
                        && url.fragment().is_none()
                        && url.username().is_empty()
                        && url.password().is_none(),
                    "invalid DISCORD_REDIRECT_URI"
                );
                Login::Discord {
                    id,
                    secret,
                    redirect,
                    secure,
                }
            }
            _ => bail!(
                "DISCORD_CLIENT_ID, DISCORD_CLIENT_SECRET, DISCORD_REDIRECT_URI をすべて指定してください"
            ),
        };
        if let Some(ids) = env::var_os("NELFIE_ADMIN_IDS") {
            for part in ids
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("NELFIE_ADMIN_IDS が不正です"))?
                .split(',')
            {
                let id = part.trim().parse::<u64>()?;
                ensure!(id != 0, "管理者の ID が不正です");
                admins.push(id);
            }
        }
        if let Some(bot) = bot {
            if matches!(login, Login::Discord { .. }) {
                let app = bot.current_user_application().await?.model().await?;
                if let Some(owner) = app
                    .team
                    .map(|t| t.owner_user_id)
                    .or_else(|| app.owner.map(|u| u.id))
                {
                    admins.push(owner.get());
                }
            }
            for id in app.guilds() {
                let guild = bot
                    .guild(twilight_model::id::Id::new(id))
                    .await?
                    .model()
                    .await?;
                app.joined(id, guild.name, guild.icon.map(|hash| hash.to_string()))?;
            }
        }
        Self::build(login, app, local_upload, admins)
    }

    fn build(login: Login, app: App, local_upload: bool, admins: Vec<u64>) -> Result<Self> {
        Ok(Self(Arc::new(Inner {
            login,
            app,
            admins,
            local_upload,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()?,
            sessions: Mutex::default(),
            states: Mutex::default(),
        })))
    }

    /// Public origin only. The local login key never goes to Discord.
    pub fn web_origin(&self) -> String {
        match &self.0.login {
            Login::Local { host, .. } => format!("http://{host}"),
            Login::Discord { redirect, .. } => {
                Url::parse(redirect).unwrap().origin().ascii_serialization()
            }
        }
    }

    pub fn routes(&self) -> Router {
        Router::new()
            .route("/api/me", get(me))
            .route("/auth/login", get(login))
            .route("/auth/callback", get(callback))
            .route("/auth/logout", post(logout))
            .route("/api/admin-mode", post(admin_mode))
            .with_state(self.clone())
    }

    fn cookie_name(&self, name: &str) -> String {
        match &self.0.login {
            // Cookies are shared across loopback ports; keep concurrent local bots independent.
            Login::Local { host, .. } => format!("{name}-{}", host.rsplit_once(':').unwrap().1),
            Login::Discord { secure: true, .. } => format!("__Host-{name}"),
            Login::Discord { secure: false, .. } => name.into(),
        }
    }

    fn set_cookie(&self, name: &str, value: &str, age: u64) -> String {
        let secure = if matches!(self.0.login, Login::Discord { secure: true, .. }) {
            "; Secure"
        } else {
            ""
        };
        let name = self.cookie_name(name);
        format!("{name}={value}; Path=/; Max-Age={age}; HttpOnly; SameSite=Lax{secure}")
    }

    fn issue(&self, profile: Profile, eligible: bool, token: Option<String>, age: u64) -> Response {
        let key = random_key();
        let now = Instant::now();
        let mut sessions = self.0.sessions.lock().unwrap();
        sessions.retain(|_, s| s.expires > now);
        sessions.insert(
            key.clone(),
            Session {
                user: Identity {
                    actor: random_key(),
                    profile,
                    admin: false,
                },
                eligible,
                token,
                expires: now + Duration::from_secs(age),
                guilds: Default::default(),
            },
        );
        let mut response = (
            [
                (header::SET_COOKIE, self.set_cookie("nelfie", &key, age)),
                (header::REFERRER_POLICY, "no-referrer".into()),
                (header::CACHE_CONTROL, "no-store".into()),
            ],
            Redirect::to("/"),
        )
            .into_response();
        response.headers_mut().append(
            header::SET_COOKIE,
            self.set_cookie("nelfie_state", "", 0).parse().unwrap(),
        );
        response
    }

    fn manageable(&self, guild: &CurrentUserGuild) -> bool {
        self.0.app.manages(guild.id.get())
            && (guild.owner || guild.permissions.contains(Permissions::ADMINISTRATOR))
    }

    async fn user_guilds(&self, session: &Session, fresh: bool) -> Api<Vec<Guild>> {
        let request = self
            .0
            .client
            .get(format!("{API}/users/@me/guilds?limit=200"));
        let guilds = session.guilds(request, fresh).await?;
        Ok(guilds
            .iter()
            .filter(|g| self.manageable(g))
            .map(|g| Guild {
                id: g.id.to_string(),
                name: g.name.clone(),
                icon: g.icon.map(|v| v.to_string()),
            })
            .collect())
    }

    fn session(&self, headers: &HeaderMap) -> Api<Session> {
        let expired = || {
            match &self.0.login{
            Login::Local{..} => (StatusCode::UNAUTHORIZED,Json(json!({"local_login":true,"error":"起動したターミナルのログイン URL を開いてください。"}))).into_response(),
            Login::Discord{..} => unauthorized(),
        }
        };
        let key = cookie(headers, &self.cookie_name("nelfie")).ok_or_else(expired)?;
        let session = self
            .0
            .sessions
            .lock()
            .unwrap()
            .get(key)
            .filter(|s| s.expires > Instant::now())
            .cloned()
            .ok_or_else(expired)?;
        Ok(session)
    }

    async fn identity(&self, headers: &HeaderMap) -> Api<(Session, Vec<Guild>)> {
        let session = self.session(headers)?;
        let guilds = match &self.0.login {
            Login::Discord { .. } if !session.user.admin => {
                self.user_guilds(&session, false).await?
            }
            _ => self
                .0
                .app
                .profiles()
                .into_iter()
                .map(|(id, name, icon)| Guild {
                    id: id.to_string(),
                    name,
                    icon,
                })
                .collect(),
        };
        Ok((session, guilds))
    }

    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
        guild: Option<u64>,
        fresh: bool,
    ) -> Api<Identity> {
        let session = self.session(headers)?;
        let Some(id) = guild else {
            return Ok(session.user);
        };
        if !self.0.app.manages(id) {
            return Err(forbidden());
        }
        if session.user.admin
            || matches!(self.0.login, Login::Local { .. })
            || self
                .user_guilds(&session, fresh)
                .await?
                .iter()
                .any(|g| g.id == id.to_string())
        {
            Ok(session.user)
        } else {
            Err(forbidden())
        }
    }
}

#[derive(Deserialize)]
struct Mode {
    enabled: bool,
}

async fn admin_mode(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Json(mode): Json<Mode>,
) -> Api<StatusCode> {
    if headers.get("x-nelfie").is_none_or(|h| h != "1") {
        return Err(forbidden());
    }
    let key = cookie(&headers, &auth.cookie_name("nelfie")).ok_or_else(unauthorized)?;
    let mut sessions = auth.0.sessions.lock().unwrap();
    let session = sessions
        .get_mut(key)
        .filter(|s| s.expires > Instant::now())
        .ok_or_else(unauthorized)?;
    if !session.eligible {
        return Err(forbidden());
    }
    session.user.admin = mode.enabled;
    Ok(StatusCode::NO_CONTENT)
}

async fn me(State(auth): State<Auth>, headers: HeaderMap) -> Api<Response> {
    let (session, guilds) = auth.identity(&headers).await?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"user":session.user.profile.name,"profile":session.user.profile,"admin":session.user.admin,"can_admin":session.eligible,"guilds":guilds,"local":auth.0.local_upload})),
    )
        .into_response())
}

#[derive(Deserialize)]
struct LocalQuery {
    key: Option<String>,
}

async fn login(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Query(query): Query<LocalQuery>,
) -> Api<Response> {
    match &auth.0.login {
        Login::Local { key, host, .. } => {
            if headers.get(header::HOST).and_then(|h| h.to_str().ok()) != Some(host.as_str())
                || !bool::from(
                    key.as_bytes()
                        .ct_eq(query.key.unwrap_or_default().as_bytes()),
                )
            {
                return Err(error(
                    StatusCode::FORBIDDEN,
                    "起動したターミナルのログイン URL を開いてください。",
                ));
            }
            Ok(auth.issue(
                Profile {
                    id: "local-admin".into(),
                    name: "ローカル管理者".into(),
                    avatar: None,
                },
                true,
                None,
                MAX_AGE,
            ))
        }
        Login::Discord { id, redirect, .. } => {
            let state = random_key();
            let now = Instant::now();
            let mut states = auth.0.states.lock().unwrap();
            states.retain(|_, until| *until > now);
            if states.len() >= 4096 {
                return Err(error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "しばらく待ってから再試行してください。",
                ));
            }
            states.insert(state.clone(), now + Duration::from_secs(STATE_AGE));
            let mut url = Url::parse("https://discord.com/oauth2/authorize").unwrap();
            url.query_pairs_mut().extend_pairs([
                ("client_id", id.as_str()),
                ("response_type", "code"),
                ("scope", "identify guilds"),
                ("redirect_uri", redirect),
                ("state", &state),
            ]);
            Ok((
                [
                    (
                        header::SET_COOKIE,
                        auth.set_cookie("nelfie_state", &state, STATE_AGE),
                    ),
                    (header::CACHE_CONTROL, "no-store".into()),
                ],
                Redirect::to(url.as_str()),
            )
                .into_response())
        }
    }
}

#[derive(Deserialize)]
struct Callback {
    code: String,
    state: String,
}
#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: u64,
}
#[derive(Deserialize)]
struct User {
    id: String,
    avatar: Option<String>,
    username: String,
}

async fn callback(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Query(query): Query<Callback>,
) -> Api<Response> {
    let Login::Discord {
        id,
        secret,
        redirect,
        ..
    } = &auth.0.login
    else {
        return Err(forbidden());
    };
    if cookie(&headers, &auth.cookie_name("nelfie_state")) != Some(query.state.as_str())
        || auth
            .0
            .states
            .lock()
            .unwrap()
            .remove(&query.state)
            .is_none_or(|until| until <= Instant::now())
    {
        return Err(forbidden());
    }
    let token: Token = discord(
        auth.0
            .client
            .post(format!("{API}/oauth2/token"))
            .basic_auth(id, Some(secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", &query.code),
                ("redirect_uri", redirect),
            ]),
    )
    .await?;
    let user: User = discord(
        auth.0
            .client
            .get(format!("{API}/users/@me"))
            .bearer_auth(&token.access_token),
    )
    .await?;
    let id = user.id.parse::<u64>().map_err(|_| forbidden())?;
    Ok(auth.issue(
        Profile {
            id: format!("discord-{id}"),
            name: user.username,
            avatar: user.avatar,
        },
        auth.0.admins.contains(&id),
        Some(token.access_token),
        token.expires_in.min(MAX_AGE),
    ))
}

async fn logout(State(auth): State<Auth>, headers: HeaderMap) -> Api<Response> {
    if headers.get("x-nelfie").is_none_or(|h| h != "1") {
        return Err(forbidden());
    }
    if let Some(key) = cookie(&headers, &auth.cookie_name("nelfie")) {
        auth.0.sessions.lock().unwrap().remove(key);
    }
    Ok((
        [(header::SET_COOKIE, auth.set_cookie("nelfie", "", 0))],
        StatusCode::NO_CONTENT,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    #[tokio::test]
    async fn local_session_is_scoped_and_logout_revokes_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::open(dir.path().into(), &[42], false, Default::default()).unwrap();
        app.joined(42, "テスト".into(), Some("icon-hash".into()))
            .unwrap();
        let auth = Auth::build(
            Login::Local {
                key: "secret".into(),
                host: "127.0.0.1:9000".into(),
            },
            app,
            true,
            vec![],
        )
        .unwrap();
        let api = auth.routes();
        let login = |path: &str| {
            api.clone().oneshot(
                Request::get(path)
                    .header(header::HOST, "127.0.0.1:9000")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(login("/auth/login").await.unwrap().status(), 403);
        let response = login("/auth/login?key=secret").await.unwrap();
        assert_eq!(response.status(), 303);
        let mut headers = HeaderMap::new();
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.contains("HttpOnly; SameSite=Lax"));
        headers.insert(
            header::COOKIE,
            cookie.split(';').next().unwrap().parse().unwrap(),
        );
        auth.authorize(&headers, Some(42), false).await.unwrap();
        let response = me(State(auth.clone()), headers.clone()).await.unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap();
        let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            data["guilds"],
            json!([{"id":"42","name":"テスト","icon":"icon-hash"}])
        );
        assert_eq!(
            auth.authorize(&headers, Some(43), false)
                .await
                .unwrap_err()
                .status(),
            403
        );
        assert_eq!(
            logout(State(auth.clone()), headers.clone())
                .await
                .unwrap_err()
                .status(),
            403
        );
        headers.insert("x-nelfie", "1".parse().unwrap());
        assert_eq!(
            logout(State(auth.clone()), headers.clone())
                .await
                .unwrap()
                .status(),
            204
        );
        assert_eq!(
            auth.authorize(&headers, None, false)
                .await
                .unwrap_err()
                .status(),
            401
        );
    }

    #[test]
    fn normal_access_requires_both_bot_membership_and_guild_administration() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::open_all(dir.path().into(), Default::default()).unwrap();
        let auth = Auth::build(
            Login::Discord {
                id: "42".into(),
                secret: "secret".into(),
                redirect: "https://example.org/auth/callback".into(),
                secure: true,
            },
            app.clone(),
            false,
            vec![],
        )
        .unwrap();
        let guild = |owner: bool, permissions: Permissions| {
            serde_json::from_value::<CurrentUserGuild>(json!({
                "id": "42", "name": "Guild", "icon": null, "features": [],
                "owner": owner, "permissions": permissions.bits().to_string(),
            }))
            .unwrap()
        };
        let owner = guild(true, Permissions::empty());
        let admin = guild(
            false,
            Permissions::ADMINISTRATOR | Permissions::VIEW_CHANNEL,
        );
        assert!(!auth.manageable(&owner));
        assert!(!auth.manageable(&admin));
        app.joined(42, "Guild".into(), None).unwrap();
        assert!(auth.manageable(&owner));
        assert!(auth.manageable(&admin));
        assert!(!auth.manageable(&guild(false, Permissions::MANAGE_GUILD)));
        assert!(!auth.manageable(&guild(false, Permissions::VIEW_CHANNEL)));
        app.left(42);
        assert!(!auth.manageable(&admin));
    }

    #[tokio::test]
    async fn admin_mode_is_opt_in_and_bound_to_the_authorized_session() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::open_all(dir.path().into(), Default::default()).unwrap();
        let auth = Auth::build(
            Login::Discord {
                id: "42".into(),
                secret: "secret".into(),
                redirect: "https://example.org/auth/callback".into(),
                secure: true,
            },
            app.clone(),
            false,
            vec![1],
        )
        .unwrap();
        let login = |id: u64| {
            let response = auth.issue(
                Profile {
                    id: format!("discord-{id}"),
                    name: "same".into(),
                    avatar: None,
                },
                auth.0.admins.contains(&id),
                Some("test".into()),
                60,
            );
            let cookie = response.headers()[header::SET_COOKIE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, cookie.parse().unwrap());
            headers.insert("x-nelfie", "1".parse().unwrap());
            headers
        };
        let allowed = login(1);
        let other = login(2);
        let toggle =
            |h: HeaderMap, enabled| admin_mode(State(auth.clone()), h, Json(Mode { enabled }));
        assert!(!auth.authorize(&allowed, None, false).await.unwrap().admin);
        assert_eq!(toggle(other.clone(), true).await.unwrap_err().status(), 403);
        toggle(allowed.clone(), true).await.unwrap();
        assert!(auth.identity(&allowed).await.unwrap().1.is_empty());
        for guild in [42, 43] {
            assert!(app.joined(guild, format!("server-{guild}"), None).unwrap());
            assert!(
                auth.authorize(&allowed, Some(guild), false)
                    .await
                    .unwrap()
                    .admin
            );
        }
        assert_eq!(
            auth.authorize(&allowed, Some(44), false)
                .await
                .unwrap_err()
                .status(),
            403
        );
        assert!(
            !app.joined(42, "renamed".into(), Some("icon".into()))
                .unwrap()
        );
        let (_, visible) = auth.identity(&allowed).await.unwrap();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].name, "renamed");
        assert_eq!(visible[0].icon.as_deref(), Some("icon"));
        app.left(42);
        assert_eq!(auth.identity(&allowed).await.unwrap().1.len(), 1);
        assert_eq!(
            auth.authorize(&allowed, Some(42), false)
                .await
                .unwrap_err()
                .status(),
            403
        );
        assert!(app.view(42).is_err());
        assert!(!auth.authorize(&other, None, false).await.unwrap().admin);
        toggle(allowed.clone(), false).await.unwrap();
        assert!(!auth.authorize(&allowed, None, false).await.unwrap().admin);
    }

    #[tokio::test]
    async fn guild_reads_share_checks_but_writes_refresh_and_rate_limits_fail_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::default());
        let count = calls.clone();
        let upstream = Router::new().route("/", get(move || {
            let n = count.fetch_add(1, Ordering::SeqCst);
            async move {
                match n {
                    0 => Json(json!([{"id":"42","name":"guild","features":[],"owner":true,"permissions":"8"}])).into_response(),
                    1 => Json(json!([])).into_response(),
                    _ => (StatusCode::TOO_MANY_REQUESTS, Json(json!({"retry_after":7.5}))).into_response()
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let client = Client::new();
        let session = Session {
            token: Some("test".into()),
            eligible: false,
            expires: Instant::now() + Duration::from_secs(60),
            guilds: Default::default(),
            user: Identity {
                actor: "test".into(),
                admin: false,
                profile: Profile {
                    id: "1".into(),
                    name: "a".into(),
                    avatar: None,
                },
            },
        };
        let second = session.clone();
        let (a, b) = tokio::join!(
            session.guilds(client.get(&url), false),
            second.guilds(client.get(&url), false)
        );
        assert_eq!(a.unwrap().len(), 1);
        assert_eq!(b.unwrap().len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(
            session
                .guilds(client.get(&url), true)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            session
                .guilds(client.get(&url), false)
                .await
                .unwrap()
                .is_empty()
        );
        for fresh in [true, false, true] {
            let response = session.guilds(client.get(&url), fresh).await.unwrap_err();
            assert_eq!(response.status(), 429);
            assert_eq!(response.headers()[header::RETRY_AFTER], "8");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn oauth_state_needs_same_browser_and_valid_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let app = App::open_all(dir.path().into(), Default::default()).unwrap();
        let auth = Auth::build(
            Login::Discord {
                id: "42".into(),
                secret: "secret".into(),
                redirect: "https://example.org/auth/callback".into(),
                secure: true,
            },
            app,
            false,
            vec![],
        )
        .unwrap();
        let api = auth.routes();
        let start = api
            .clone()
            .oneshot(Request::get("/auth/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let cookie = start.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.starts_with("__Host-nelfie_state=") && cookie.contains("; Secure"));
        let cookie = cookie.split(';').next().unwrap();
        let (_, state) = cookie.split_once('=').unwrap();
        let path = format!("/auth/callback?state={state}&code=fake");
        let callback = |value: &str| {
            api.clone().oneshot(
                Request::get(&path)
                    .header(header::COOKIE, value)
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(callback("unrelated=1").await.unwrap().status(), 403);
        *auth.0.states.lock().unwrap().get_mut(state).unwrap() = Instant::now();
        assert_eq!(callback(cookie).await.unwrap().status(), 403);
        assert!(auth.0.states.lock().unwrap().is_empty());
    }
}
