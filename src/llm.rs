use std::time::Duration;

use crate::core::ChatMessage;
use serde_json::{Value, json};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
const ERROR_BODY_LIMIT: usize = 500;

pub struct LlmClient {
    endpoint: String,
    tokenize_root: String,
    model: String,
    http: reqwest::Client,
}

impl LlmClient {
    pub fn new(base_url: &str, model: &str) -> Result<Self, LlmError> {
        let base = base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(LlmError::InvalidBaseUrl("пустой URL".to_owned()));
        }
        let url = reqwest::Url::parse(base)
            .map_err(|error| LlmError::InvalidBaseUrl(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(LlmError::InvalidBaseUrl(
                "поддерживаются только http и https".to_owned(),
            ));
        }
        let model = model.trim();
        if model.is_empty() {
            return Err(LlmError::MissingModel);
        }

        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .no_proxy()
            .build()
            .map_err(|error| LlmError::Transport(error.to_string()))?;

        let root = base.strip_suffix("/v1").unwrap_or(base);

        Ok(Self {
            endpoint: format!("{base}/chat/completions"),
            tokenize_root: root.to_owned(),
            model: model.to_owned(),
            http,
        })
    }

    pub async fn count_tokens(&self, content: &str) -> Result<usize, LlmError> {
        let url = format!("{}/tokenize", self.tokenize_root);
        let response = self
            .http
            .post(&url)
            .json(&json!({ "content": content }))
            .send()
            .await
            .map_err(|error| LlmError::Transport(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| LlmError::Transport(error.to_string()))?;
        if !status.is_success() {
            return Err(LlmError::Status {
                status: status.as_u16(),
                body: truncate(&text),
            });
        }
        let payload: Value = serde_json::from_str(&text)
            .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
        if let Some(count) = payload.pointer("/tokens_count").and_then(Value::as_u64) {
            return Ok(count as usize);
        }
        let tokens = payload
            .pointer("/tokens")
            .and_then(Value::as_array)
            .map_or(0, |array| array.len());
        Ok(tokens)
    }

    pub async fn complete(
        &self,
        messages: &[ChatMessage],
        schema: &Value,
    ) -> Result<String, LlmError> {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": false,
            "temperature": 0.1,
            "max_tokens": 512,
            "response_format": { "type": "json_object", "schema": schema },
            "chat_template_kwargs": { "enable_thinking": false },
        });

        let (mut status, mut text) = self.post(&body).await?;
        // Шаблоны некоторых моделей не уживаются со схемой — тогда без неё.
        if status.as_u16() == 400 {
            body["response_format"] = json!({ "type": "json_object" });
            (status, text) = self.post(&body).await?;
        }
        if !status.is_success() {
            return Err(LlmError::Status {
                status: status.as_u16(),
                body: truncate(&text),
            });
        }

        let payload: Value = serde_json::from_str(&text)
            .map_err(|error| LlmError::InvalidResponse(error.to_string()))?;
        let content = payload
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if content.trim().is_empty() {
            let reason = payload
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let detail = if reason == "length" {
                " (исчерпан контекст)"
            } else {
                ""
            };
            return Err(LlmError::InvalidResponse(format!(
                "модель вернула пустой ответ{detail}"
            )));
        }
        Ok(content.to_owned())
    }

    async fn post(&self, body: &Value) -> Result<(reqwest::StatusCode, String), LlmError> {
        let response = self
            .http
            .post(&self.endpoint)
            .json(body)
            .send()
            .await
            .map_err(|error| LlmError::Transport(error.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| LlmError::Transport(error.to_string()))?;
        Ok((status, text))
    }
}

fn truncate(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= ERROR_BODY_LIMIT {
        trimmed.to_owned()
    } else {
        let mut result: String = trimmed.chars().take(ERROR_BODY_LIMIT).collect();
        result.push('…');
        result
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    #[error("некорректный базовый URL модели: {0}")]
    InvalidBaseUrl(String),
    #[error("не указана модель")]
    MissingModel,
    #[error("не удалось обратиться к модели: {0}")]
    Transport(String),
    #[error("модель вернула ошибку HTTP {status}: {body}")]
    Status { status: u16, body: String },
    #[error("некорректный ответ модели: {0}")]
    InvalidResponse(String),
}
