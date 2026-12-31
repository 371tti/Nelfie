// A fixed outbound API endpoint. No credential, request headers or raw HTTP
// errors cross the Wasm boundary. Only the provider owns the credential.
use super::App;
use crate::services::{Data, MAX_JSON, UserError};
use anyhow::Result;
use reqwest::StatusCode;
use serde_json::Value;
use std::time::Duration;

pub(super) struct Responses {
    pub(super) client: reqwest::Client,
    endpoint: reqwest::Url,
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
        })
    }
}

// A missing properties map and JSON null are distinct in JSON Schema.
// Normalize only the schema nodes traversed by Chat's file label mapper.
// Do not rewrite user data, defaults, enum values or tool call arguments.
fn normalize_parameters(schema: &mut Value) {
    let Some(node) = schema.as_object_mut() else {
        return;
    };
    match node.get_mut("properties") {
        Some(Value::Null) => {
            node.remove("properties");
        }
        Some(Value::Object(fields)) => {
            for field in fields.values_mut() {
                normalize_parameters(field);
            }
        }
        _ => {}
    }
    if let Some(items) = node.get_mut("items") {
        normalize_parameters(items);
    }
}

impl App {
    pub(super) async fn post_responses(
        &self,
        guild: u64,
        key: String,
        scope: Option<&super::turn::Scope>,
        image_urls: &std::collections::BTreeMap<String, String>,
        mut input: serde_json::Value,
    ) -> Result<Data> {
        let http = &self.0.responses;
        if let Some(tools) = input.get_mut("tools").and_then(Value::as_array_mut) {
            for tool in tools {
                if tool["type"] == "function"
                    && let Some(schema) = tool.get_mut("parameters")
                {
                    normalize_parameters(schema);
                }
            }
        }
        self.0.images.resolve(scope, image_urls, &mut input)?;
        let response = http
            .client
            .post(http.endpoint.clone())
            .bearer_auth(key)
            .json(&input)
            .send()
            .await
            .map_err(|error| {
                UserError(
                    if error.is_timeout() {
                        "OpenAI の応答がタイムアウトしました。"
                    } else {
                        "OpenAI に接続できませんでした。"
                    }
                    .into(),
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            let reason = upstream_error(response).await;
            eprintln!("Guild {guild} OpenAI HTTP {} {reason}", status.as_u16());
            return Err(reason.into());
        }
        let bytes = crate::services::body(response, MAX_JSON)
            .await
            .map_err(|_| UserError("OpenAI の応答を読み取れませんでした。".into()))?;
        // A successful HTTP response can still contain a truncated function call.
        // Never pass partial arguments or upstream error text to a plugin.
        let response: Value = serde_json::from_slice(&bytes)
            .map_err(|_| UserError("OpenAI の応答形式が不正です。".into()))?;
        let message = match response["status"].as_str() {
            Some("completed") => return Ok(Data::Json(String::from_utf8(bytes)?)),
            Some("incomplete") => match response["incomplete_details"]["reason"].as_str() {
                Some("max_output_tokens") => {
                    "AI の出力上限に達しました。依頼を分けるか、短い回答を指定してください。"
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

async fn upstream_error(response: reqwest::Response) -> UserError {
    // Upstream messages can quote the submitted input or credential.
    // Only classify known error codes, never log the response body.
    let reason = match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            "OpenAI の API キーとモデルの利用権限を確認してください。"
        }
        StatusCode::TOO_MANY_REQUESTS => {
            if let Some(seconds) = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
            {
                return UserError(format!(
                    "OpenAI の利用上限に達しました。{seconds} 秒後に再度お試しください。"
                ));
            }
            "OpenAI の利用上限に達しました。"
        }
        StatusCode::BAD_REQUEST => {
            let error = crate::services::body(response, 16 << 10)
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            match error.as_ref().and_then(|v| v["error"]["code"].as_str()) {
                Some("invalid_function_parameters") => {
                    "ツールの引数定義が不正です。/chat ask の tool を off にしてお試しください。"
                }
                Some("context_length_exceeded") => {
                    "会話がモデルの入力上限を超えました。履歴を圧縮してください。"
                }
                Some("invalid_image" | "invalid_image_format" | "image_too_large") => {
                    "OpenAI が入力画像を読み込めませんでした。"
                }
                _ => "OpenAI が入力を受け付けませんでした。モデルと入力を確認してください。",
            }
        }
        StatusCode::NOT_FOUND => "OpenAI のモデル名と利用権限を確認してください。",
        _ => "OpenAI で生成に失敗しました。",
    };
    UserError(reason.into())
}

#[cfg(test)]
mod tests;
