use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};

use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;
use zoky_app::config::Settings;
use zoky_app::core::ChatMessage;
use zoky_app::{Brain, LOCAL_MODEL_ID, LlamaServer, LlmClient, TurnResult};

const MAX_HISTORY_MESSAGES: usize = 20;

pub struct AppState {
    settings: RwLock<Settings>,
    settings_error: Mutex<Option<String>>,
    status: Mutex<LlmStatus>,
    server: Mutex<Option<LlamaServer>>,
    lifecycle: AsyncMutex<()>,
    history: AsyncMutex<Vec<ChatMessage>>,
}

impl AppState {
    pub fn new() -> Self {
        let (settings, settings_error) = match Settings::load() {
            Ok(settings) => (settings, None),
            Err(error) => {
                tracing::error!(error = %error, "failed to load settings");
                (Settings::default(), Some(error.to_string()))
            }
        };
        let status = initial_status(&settings);

        Self {
            settings: RwLock::new(settings),
            settings_error: Mutex::new(settings_error),
            status: Mutex::new(status),
            server: Mutex::new(None),
            lifecycle: AsyncMutex::new(()),
            history: AsyncMutex::new(Vec::new()),
        }
    }

    pub fn spawn_restart(self: &Arc<Self>) {
        let state = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            state.restart_local_server().await;
        });
    }

    pub async fn restart_local_server(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_server_now();
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();

        let model_path = settings.local.model_path.trim();
        if model_path.is_empty() {
            self.set_status(LlmStatus::NotConfigured);
            return;
        }

        self.set_status(LlmStatus::Starting);
        match LlamaServer::start(
            Path::new(model_path),
            settings.local.gpu_layers,
            settings.local.context_size,
        )
        .await
        {
            Ok(server) => {
                let base_url = server.base_url().to_owned();
                *self
                    .server
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(server);
                self.set_status(LlmStatus::Ready {
                    base_url,
                    tokens_per_second: None,
                });
            }
            Err(error) => {
                tracing::error!(error = %error, "failed to start llama-server");
                self.set_status(LlmStatus::Error(error.to_string()));
            }
        }
    }

    pub fn stop_server_now(&self) {
        let server = self.server.lock().ok().and_then(|mut guard| guard.take());
        if let Some(server) = server {
            server.stop();
        }
    }

    pub fn restart_llm(self: &Arc<Self>) {
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        self.set_status(initial_status(&settings));
        self.spawn_restart();
    }

    pub async fn send_message(&self, text: &str) -> Result<TurnResult, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Пустое сообщение".to_owned());
        }

        let base_url = self.ready_base_url()?;
        let client =
            LlmClient::new(&base_url, LOCAL_MODEL_ID).map_err(|error| error.to_string())?;
        let brain = Brain::new(client);

        let mut history = self.history.lock().await;
        let result = brain
            .handle(text, &history)
            .await
            .map_err(|error| error.to_string())?;
        history.push(ChatMessage::user(text));
        history.push(ChatMessage::assistant(result.reply.clone()));
        if history.len() > MAX_HISTORY_MESSAGES {
            let excess = history.len() - MAX_HISTORY_MESSAGES;
            history.drain(..excess);
        }
        self.set_status(LlmStatus::Ready {
            base_url,
            tokens_per_second: result.tokens_per_second,
        });
        Ok(result)
    }

    fn ready_base_url(&self) -> Result<String, String> {
        let status = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        match status {
            LlmStatus::Ready { base_url, .. } => {
                let mut guard = self
                    .server
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let Some(server) = guard.as_mut() else {
                    drop(guard);
                    let message = "llama-server не запущен. Нажмите «Повторить запуск».".to_owned();
                    self.set_status(LlmStatus::Error(message.clone()));
                    return Err(message);
                };
                if let Err(error) = server.check_alive() {
                    let message = error.to_string();
                    tracing::error!(error = %message, "llama-server exited unexpectedly");
                    guard.take();
                    drop(guard);
                    self.set_status(LlmStatus::Error(message.clone()));
                    return Err(message);
                }
                Ok(base_url)
            }
            LlmStatus::Starting => Err("Модель ещё запускается".to_owned()),
            LlmStatus::NotConfigured => {
                Err("Модель не настроена. Выберите файл модели.".to_owned())
            }
            LlmStatus::Error(message) => Err(message),
        }
    }

    pub async fn save_settings(
        self: &Arc<Self>,
        settings: Settings,
    ) -> Result<SettingsView, String> {
        settings.validate().map_err(|error| error.to_string())?;
        settings.save().map_err(|error| error.to_string())?;

        *self
            .settings
            .write()
            .unwrap_or_else(|error| error.into_inner()) = settings.clone();
        *self
            .settings_error
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        self.restart_llm();

        Ok(self.settings_view())
    }

    pub fn settings_view(&self) -> SettingsView {
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let settings_error = self
            .settings_error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        SettingsView {
            settings,
            settings_error,
        }
    }

    pub fn status_view(&self) -> LlmStatusView {
        self.status
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .view()
    }

    fn set_status(&self, status: LlmStatus) {
        *self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = status;
    }
}

fn initial_status(settings: &Settings) -> LlmStatus {
    if settings.local.model_path.trim().is_empty() {
        LlmStatus::NotConfigured
    } else {
        LlmStatus::Starting
    }
}

#[derive(Debug, Clone)]
enum LlmStatus {
    NotConfigured,
    Starting,
    Ready {
        base_url: String,
        tokens_per_second: Option<f64>,
    },
    Error(String),
}

impl LlmStatus {
    fn view(&self) -> LlmStatusView {
        match self {
            Self::NotConfigured => LlmStatusView {
                kind: "not_configured".to_owned(),
                message: "Модель не настроена".to_owned(),
                detail: None,
                tokens_per_second: None,
            },
            Self::Starting => LlmStatusView {
                kind: "starting".to_owned(),
                message: "Запуск модели".to_owned(),
                detail: None,
                tokens_per_second: None,
            },
            Self::Ready {
                tokens_per_second, ..
            } => LlmStatusView {
                kind: "ready".to_owned(),
                message: "Модель готова".to_owned(),
                detail: None,
                tokens_per_second: *tokens_per_second,
            },
            Self::Error(message) => LlmStatusView {
                kind: "error".to_owned(),
                message: "Модель не запустилась".to_owned(),
                detail: Some(message.clone()),
                tokens_per_second: None,
            },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct LlmStatusView {
    pub kind: String,
    pub message: String,
    pub detail: Option<String>,
    pub tokens_per_second: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct SettingsView {
    pub settings: Settings,
    pub settings_error: Option<String>,
}
