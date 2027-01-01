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
    thinking: bool,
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
            thinking: false,
        })
    }

    pub fn with_thinking(mut self, enabled: bool) -> Self {
        self.thinking = enabled;
        self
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

    /// Потоковый вариант complete: отдаёт видимые дельты текста по мере
    /// генерации и возвращает полный ответ модели.
    pub async fn complete_stream(
        &self,
        messages: &[ChatMessage],
        schema: &Value,
        mut on_delta: impl FnMut(&str),
    ) -> Result<String, LlmError> {
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "stream": true,
            "temperature": 0.1,
            "max_tokens": 512,
            "response_format": { "type": "json_object", "schema": schema },
            "chat_template_kwargs": { "enable_thinking": self.thinking },
        });

        let mut response = self.post_stream(&body).await?;
        if response.status().as_u16() == 400 {
            let _ = response.text().await;
            body["response_format"] = json!({ "type": "json_object" });
            response = self.post_stream(&body).await?;
        }
        if !response.status().is_success() {
            let status = response.status();
            let text = response
                .text()
                .await
                .map_err(|error| LlmError::Transport(error.to_string()))?;
            return Err(LlmError::Status {
                status: status.as_u16(),
                body: truncate(&text),
            });
        }

        let mut buffer: Vec<u8> = Vec::new();
        let mut content = String::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| LlmError::Transport(error.to_string()))?
        {
            buffer.extend_from_slice(&chunk);
            while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = buffer.drain(..=position).collect();
                let line = String::from_utf8_lossy(&line);
                let Some(data) = line.trim().strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data == "[DONE]" {
                    continue;
                }
                let Ok(payload) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                if let Some(error) = payload
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                {
                    return Err(LlmError::InvalidResponse(error.to_owned()));
                }
                if let Some(delta) = payload
                    .pointer("/choices/0/delta/content")
                    .and_then(Value::as_str)
                    && !delta.is_empty()
                {
                    content.push_str(delta);
                    on_delta(delta);
                }
            }
        }
        if content.trim().is_empty() {
            return Err(LlmError::InvalidResponse(
                "модель вернула пустой ответ".to_owned(),
            ));
        }
        Ok(content)
    }

    async fn post_stream(&self, body: &Value) -> Result<reqwest::Response, LlmError> {
        self.http
            .post(&self.endpoint)
            .json(body)
            .send()
            .await
            .map_err(|error| LlmError::Transport(error.to_string()))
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
