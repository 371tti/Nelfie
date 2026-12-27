// A fixed outbound grant. No URL, credential, request headers or raw HTTP
// errors cross the Wasm boundary. Only the provider owns the credential.
use super::{Actor, App};
use crate::services::{Data, MAX_JSON, UserError};
use anyhow::{Context, Result, ensure};
use reqwest::StatusCode;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(super) struct Responses {
    pub(super) client: reqwest::Client,
    endpoint: reqwest::Url,
    recent: Mutex<VecDeque<(Instant, u64, Actor)>>,
}

impl Responses {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(35))
                .build()?,
            endpoint: "https://api.openai.com/v1/responses".parse()?,
            recent: Mutex::default(),
        })
    }

    fn reserve(&self, guild: u64, actor: &Actor) -> Result<()> {
        let mut recent = self.recent.lock().unwrap();
        let now = Instant::now();
        while recent
            .front()
            .is_some_and(|(at, _, _)| now.duration_since(*at).as_secs() >= 60)
        {
            recent.pop_front();
        }
        let requests = recent.iter().filter(|(_, id, _)| *id == guild);
        ensure!(
            requests.clone().count() < 30
                && requests.filter(|(_, _, who)| who == actor).count() < 6,
            UserError("生成回数の上限です。少し待ってから再度お試しください。".into())
        );
        recent.push_back((now, guild, actor.clone()));
        Ok(())
    }
}

impl App {
    pub(super) async fn post_responses(
        &self,
        guild: u64,
        id: &str,
        revision: &str,
        actor: &Actor,
        scope: Option<&super::turn::Scope>,
        mut input: serde_json::Value,
    ) -> Result<Data> {
        let key = {
            let state = self.guild(guild)?;
            let provider = state
                .plugins
                .get(id)
                .filter(|p| p.saved.enabled && p.revision == revision)
                .context("提供元の設定が変わりました")?;
            self.0
                .storage
                .unseal(&provider.context(guild), &provider.saved.secrets)?
                .remove("api_key")
                .context(UserError("提供元に API キーを設定してください。".into()))?
        };
        let http = &self.0.responses;
        http.reserve(guild, actor)?;
        self.0.images.resolve(scope, &mut input)?;
        let failure = || UserError("OpenAI に接続できませんでした。".into());
        let response = http
            .client
            .post(http.endpoint.clone())
            .bearer_auth(key)
            .json(&input)
            .send()
            .await
            .map_err(|_| failure())?;
        let status = response.status();
        ensure!(
            status.is_success(),
            UserError(
                match status {
                    StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN =>
                        "OpenAI の API キーとモデルの利用権限を確認してください。",
                    StatusCode::TOO_MANY_REQUESTS => "OpenAI の利用上限に達しました。",
                    StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND =>
                        "OpenAI が入力を受け付けませんでした。モデルと入力を確認してください。",
                    _ => "OpenAI で生成に失敗しました。",
                }
                .into()
            )
        );
        let bytes = crate::services::body(response, MAX_JSON)
            .await
            .map_err(|_| failure())?;
        // A successful HTTP response can still contain a truncated function call.
        // Never pass partial arguments or upstream error text to a plugin.
        let response: serde_json::Value = serde_json::from_slice(&bytes).map_err(|_| failure())?;
        let message = match response["status"].as_str() {
            Some("completed") => return Ok(Data::Json(String::from_utf8(bytes)?)),
            Some("incomplete") => match response["incomplete_details"]["reason"].as_str() {
                Some("max_output_tokens") => {
                    "AI の出力上限に達しました。内容を短くするか、管理者に max_output_tokens の設定を確認してもらってください。"
                }
                Some("content_filter") => {
                    "OpenAI のコンテンツフィルターにより生成が中断されました。"
                }
                _ => "OpenAI の応答が途中で終了しました。内容を変えてお試しください。",
            },
            _ => "OpenAI で生成が完了しませんでした。",
        };
        Err(UserError(message.into()).into())
    }
}

#[cfg(test)]
mod tests;
