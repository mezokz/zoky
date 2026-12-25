use std::time::Instant;

use serde::Serialize;

use crate::core::ChatMessage;
use crate::llm::{LlmClient, LlmError};

pub struct Brain {
    client: LlmClient,
}

impl Brain {
    pub fn new(client: LlmClient) -> Self {
        Self { client }
    }

    pub async fn handle(
        &self,
        request: &str,
        history: &[ChatMessage],
    ) -> Result<TurnResult, BrainError> {
        let (reply, tokens_per_second) = self.conversation_reply(request, history).await?;
        Ok(TurnResult {
            reply,
            tokens_per_second,
        })
    }

    async fn conversation_reply(
        &self,
        request: &str,
        history: &[ChatMessage],
    ) -> Result<(String, Option<f64>), LlmError> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.extend_from_slice(history);
        messages.push(ChatMessage::user(request));

        let start = Instant::now();
        let reply = self.client.complete(&messages).await?;
        let elapsed_secs = start.elapsed().as_secs_f64();

        let tokens_per_second = if elapsed_secs > 0.0 {
            match self.client.count_tokens(&reply).await {
                Ok(tokens) => Some(tokens as f64 / elapsed_secs),
                Err(error) => {
                    tracing::warn!(error = %error, "не удалось посчитать токены ответа");
                    None
                }
            }
        } else {
            None
        };

        Ok((reply, tokens_per_second))
    }
}

#[derive(Debug, Serialize)]
pub struct TurnResult {
    pub reply: String,
    pub tokens_per_second: Option<f64>,
}

#[derive(Debug, thiserror::Error)]
pub enum BrainError {
    #[error(transparent)]
    Llm(#[from] LlmError),
}
