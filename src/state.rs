use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::Emitter;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use zoky_app::apps::{
    InstalledApp, find_exact_app, find_matching_apps_with_confidence, launch_installed_app,
    list_installed_apps,
};
use zoky_app::audio::{AudioServer, provision_audio_server, start_audio_server};
use zoky_app::brain::{
    ActionSummary, AgentAction, allows_media, has_unspecified_target, request_parts,
};
use zoky_app::config::Settings;
use zoky_app::core::ChatMessage;
use zoky_app::stt::transcribe;
use zoky_app::voice::{CancelToken, RecordOutcome, record_phrase};
use zoky_app::{Brain, LOCAL_MODEL_ID, LlamaServer, LlmClient, TurnResult};

use crate::scenarios::{self, Scenario};
use crate::{builder, desktop};

const MAX_CLARIFICATION_MESSAGES: usize = 6;

#[derive(Debug, Clone)]
struct PendingClarification {
    /// Короткий фрагмент диалога: исходный запрос, вопрос ассистента и ответы.
    /// Используется только на следующем ходу и затем очищается.
    history: Vec<ChatMessage>,
    /// Если уточнение связано с закрытием приложения, здесь лежат варианты.
    close_options: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct SttInstallState {
    downloaded: u64,
    total: Option<u64>,
    error: Option<String>,
}

enum PendingVoiceAction {
    Terminal(String),
    CreateAndOpenFolder { name: String, file_manager: String },
}

struct ScenarioRun {
    name: String,
    steps: Vec<String>,
    next: usize,
    voice: bool,
}

pub struct AppState {
    settings: RwLock<Settings>,
    settings_error: Mutex<Option<String>>,
    status: Mutex<LlmStatus>,
    server: Mutex<Option<LlamaServer>>,
    lifecycle: AsyncMutex<()>,
    pending_clarification: Mutex<Option<PendingClarification>>,
    message_turn: AsyncMutex<()>,
    pub(crate) scenario_path: Result<PathBuf, String>,
    pub engine: builder::Engine,
    legacy_mode: AtomicBool,
    pending_scenario: Mutex<Option<ScenarioRun>>,
    install_running: AtomicBool,
    install_cancel: AtomicBool,
    install_cancel_notify: Notify,
    stt_install_running: AtomicBool,
    stt_install_cancel: AtomicBool,
    stt_install_cancel_notify: Notify,
    stt_install_state: Mutex<SttInstallState>,
    stt_server: AsyncMutex<Option<AudioServer>>,
    voice_cancel: Mutex<Option<Arc<CancelToken>>>,
    pending_terminal: Mutex<Option<PendingVoiceAction>>,
    playerctl: PathBuf,
    #[cfg(test)]
    command_test_config: Option<(String, Settings)>,
}

impl AppState {
    pub fn new() -> Self {
        let (mut settings, settings_error) = match Settings::load() {
            Ok(settings) => (settings, None),
            Err(error) => {
                tracing::error!(error = %error, "failed to load settings");
                (Settings::default(), Some(error.to_string()))
            }
        };
        if let Err(error) = zoky_app::config::migrate_legacy_model_paths(&mut settings) {
            tracing::warn!(error = %error, "failed to migrate legacy model path");
        }
        settings.normalize();
        Self::with_settings(settings, settings_error, scenarios::storage_path())
    }

    fn with_settings(
        settings: Settings,
        settings_error: Option<String>,
        scenario_path: Result<PathBuf, String>,
    ) -> Self {
        let status = initial_status(&settings);
        let engine = scenario_path
            .as_deref()
            .map(builder::Engine::with_history)
            .unwrap_or_default();
        Self {
            settings: RwLock::new(settings),
            settings_error: Mutex::new(settings_error),
            status: Mutex::new(status),
            server: Mutex::new(None),
            lifecycle: AsyncMutex::new(()),
            pending_clarification: Mutex::new(None),
            message_turn: AsyncMutex::new(()),
            scenario_path,
            engine,
            legacy_mode: AtomicBool::new(
                std::env::var("ZOKY_LEGACY_SCENARIOS").as_deref() == Ok("1"),
            ),
            pending_scenario: Mutex::new(None),
            install_running: AtomicBool::new(false),
            install_cancel: AtomicBool::new(false),
            install_cancel_notify: Notify::new(),
            stt_install_running: AtomicBool::new(false),
            stt_install_cancel: AtomicBool::new(false),
            stt_install_cancel_notify: Notify::new(),
            stt_install_state: Mutex::new(SttInstallState::default()),
            stt_server: AsyncMutex::new(None),
            voice_cancel: Mutex::new(None),
            pending_terminal: Mutex::new(None),
            playerctl: PathBuf::from("playerctl"),
            #[cfg(test)]
            command_test_config: None,
        }
    }

    /// Запускает модель при старте только если файл модели действительно есть.
    pub fn spawn_startup(self: &Arc<Self>) {
        let should_start = matches!(
            &*self
                .status
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
            LlmStatus::Starting
        );
        if should_start {
            self.spawn_restart();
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
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();

        if settings.local.disabled {
            self.stop_server_now();
            self.set_status(LlmStatus::Disabled);
            return;
        }
        let model_path = settings.local.model_path.trim();
        if model_path.is_empty() {
            self.set_status(LlmStatus::NotConfigured { detail: None });
            self.stop_server_now();
            return;
        }
        if !Path::new(model_path).is_file() {
            self.set_status(LlmStatus::ModelMissing {
                path: model_path.to_owned(),
            });
            self.stop_server_now();
            return;
        }

        self.set_status(LlmStatus::Starting);
        self.stop_server_now();
        if let Err(error) =
            zoky_app::runtime::provision_llama_server(settings.local.gpu_layers > 0, |_, _| {})
                .await
        {
            tracing::error!(error = %error, "failed to provision llama-server");
            self.set_status(LlmStatus::Error(error));
            return;
        }
        match LlamaServer::start(
            Path::new(model_path),
            settings.local.gpu_layers,
            settings.local.context_size,
        )
        .await
        {
            Ok(server) => {
                let base_url = server.base_url().to_owned();
                let mut current = self
                    .server
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                *current = Some(server);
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
        if self.install_running.load(Ordering::SeqCst) {
            return;
        }
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        self.set_status(initial_status(&settings));
        self.spawn_restart();
    }

    /// Запускает фоновую установку стандартной модели в `~/zoky/models`.
    pub fn start_default_model_install(self: &Arc<Self>) -> Result<(), String> {
        if self.install_running.swap(true, Ordering::SeqCst) {
            return Err("Установка модели уже идёт".to_owned());
        }
        self.install_cancel.store(false, Ordering::SeqCst);
        self.set_status(LlmStatus::Installing {
            downloaded: 0,
            total: None,
        });

        let state = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let progress_state = Arc::clone(&state);
            let progress = move |downloaded: u64, total: Option<u64>| {
                if !progress_state.install_cancel.load(Ordering::SeqCst) {
                    progress_state.set_status(LlmStatus::Installing { downloaded, total });
                }
            };

            let result = zoky_app::config::provision_default_model(
                &state.install_cancel,
                &state.install_cancel_notify,
                progress,
            )
            .await;
            state.install_running.store(false, Ordering::SeqCst);

            if state.install_cancel.load(Ordering::SeqCst) {
                return;
            }

            match result {
                Ok(path) => {
                    let path = path
                        .canonicalize()
                        .unwrap_or(path)
                        .to_string_lossy()
                        .into_owned();
                    let save_result = {
                        let mut settings = state
                            .settings
                            .write()
                            .unwrap_or_else(|error| error.into_inner());
                        settings.local.model_path = path;
                        settings.save()
                    };
                    match save_result {
                        Ok(()) => {
                            *state
                                .settings_error
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = None;
                            state.restart_local_server().await;
                        }
                        Err(error) => {
                            state.set_status(LlmStatus::Error(format!(
                                "Не удалось сохранить путь к модели: {error}"
                            )));
                        }
                    }
                }
                Err(error) if error == zoky_app::config::MODEL_INSTALL_CANCELLED => {}
                Err(error) => {
                    state.set_status(LlmStatus::NotConfigured {
                        detail: Some(format!("Не удалось установить модель: {error}")),
                    });
                }
            }
        });

        Ok(())
    }

    /// Отменяет текущую загрузку стандартной модели.
    pub fn cancel_default_model_install(&self) {
        if !self.install_running.load(Ordering::SeqCst) {
            return;
        }
        self.install_cancel.store(true, Ordering::SeqCst);
        self.install_cancel_notify.notify_one();
        self.set_status(LlmStatus::NotConfigured {
            detail: Some("Установка модели отменена".to_owned()),
        });
    }

    pub fn stt_model_status(&self) -> SttModelStatusView {
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let path = settings.stt_model_path.trim().to_owned();
        let installed = !path.is_empty() && Path::new(&path).is_file();
        let installing = self.stt_install_running.load(Ordering::SeqCst);
        let state = self
            .stt_install_state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        SttModelStatusView {
            path,
            installed,
            installing,
            downloaded: state.downloaded,
            total: state.total,
            error: if installed || installing {
                None
            } else {
                state.error
            },
        }
    }

    /// Запускает фоновую установку стандартной STT-модели.
    pub fn start_stt_model_install(self: &Arc<Self>) -> Result<(), String> {
        if self.stt_install_running.swap(true, Ordering::SeqCst) {
            return Err("Установка STT-модели уже идёт".to_owned());
        }
        self.stt_install_cancel.store(false, Ordering::SeqCst);
        *self
            .stt_install_state
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = SttInstallState::default();

        let state = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let progress_state = Arc::clone(&state);
            let progress = move |downloaded: u64, total: Option<u64>| {
                if !progress_state.stt_install_cancel.load(Ordering::SeqCst) {
                    let mut install = progress_state
                        .stt_install_state
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    install.downloaded = downloaded;
                    install.total = total;
                }
            };
            let result = zoky_app::config::provision_stt_model(
                &state.stt_install_cancel,
                &state.stt_install_cancel_notify,
                progress,
            )
            .await;
            state.stt_install_running.store(false, Ordering::SeqCst);

            if state.stt_install_cancel.load(Ordering::SeqCst) {
                return;
            }

            match result {
                Ok(path) => {
                    let path = path
                        .canonicalize()
                        .unwrap_or(path)
                        .to_string_lossy()
                        .into_owned();
                    let save_result = {
                        let mut settings = state
                            .settings
                            .write()
                            .unwrap_or_else(|error| error.into_inner());
                        settings.stt_model_path = path;
                        settings.save()
                    };
                    match save_result {
                        Ok(()) => {
                            *state
                                .settings_error
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) = None;
                            state.stop_voice_server().await;
                            *state
                                .stt_install_state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner()) =
                                SttInstallState::default();
                        }
                        Err(error) => {
                            let mut install = state
                                .stt_install_state
                                .lock()
                                .unwrap_or_else(|error| error.into_inner());
                            install.error =
                                Some(format!("Не удалось сохранить путь STT-модели: {error}"));
                        }
                    }
                }
                Err(error) => {
                    let mut install = state
                        .stt_install_state
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    install.error = Some(format!("Не удалось установить STT-модель: {error}"));
                }
            }
        });
        Ok(())
    }

    pub fn cancel_stt_model_install(&self) {
        if !self.stt_install_running.load(Ordering::SeqCst) {
            return;
        }
        self.stt_install_cancel.store(true, Ordering::SeqCst);
        self.stt_install_cancel_notify.notify_one();
        *self
            .stt_install_state
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = SttInstallState::default();
    }

    async fn stop_voice_server(&self) {
        let server = self.stt_server.lock().await.take();
        if let Some(mut server) = server {
            let _ = tauri::async_runtime::spawn_blocking(move || server.stop()).await;
        }
    }

    pub fn stop_voice_server_now(&self) {
        if let Ok(mut guard) = self.stt_server.try_lock()
            && let Some(mut server) = guard.take()
        {
            server.stop();
        }
    }

    async fn ensure_audio_server(self: &Arc<Self>) -> Result<String, String> {
        let mut guard = self.stt_server.lock().await;
        if let Some(server) = guard.as_ref() {
            if server.is_alive() {
                return Ok(server.base_url().to_owned());
            }
            guard.take();
        }

        let model_path = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .stt_model_path
            .trim()
            .to_owned();
        if model_path.is_empty() || !Path::new(&model_path).is_file() {
            return Err(
                "STT-модель не установлена. Установите её или выберите файл в настройках."
                    .to_owned(),
            );
        }

        provision_audio_server(|_, _| {}).await?;
        let server = start_audio_server(Path::new(&model_path))
            .await
            .map_err(|error| error.to_string())?;
        let base_url = server.base_url().to_owned();
        *guard = Some(server);
        Ok(base_url)
    }

    /// Записывает фразу и отправляет её в audio.cpp. Сервер поднимается
    /// параллельно записи, а отмена сразу обрывает и запись, и ожидание.
    pub async fn voice_listen(
        self: &Arc<Self>,
        app: &tauri::AppHandle,
        manual: bool,
    ) -> Result<VoiceListenResult, String> {
        let token = Arc::new(CancelToken::new());
        {
            let mut guard = self
                .voice_cancel
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(previous) = guard.replace(Arc::clone(&token)) {
                previous.cancel();
            }
        }
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        let model_path = settings.stt_model_path.trim();
        if model_path.is_empty() || !Path::new(model_path).is_file() {
            self.clear_voice_token(&token);
            return Err(
                "STT-модель не установлена. Установите её или выберите файл в настройках."
                    .to_owned(),
            );
        }

        let state_for_server = Arc::clone(self);
        let ensure_task =
            tauri::async_runtime::spawn(
                async move { state_for_server.ensure_audio_server().await },
            );

        let level_app = app.clone();
        let record_token = Arc::clone(&token);
        let record = record_phrase(
            settings.microphone.trim(),
            &record_token,
            manual,
            move |level| {
                let _ = level_app.emit("voice-level", level);
            },
        )
        .await;
        let _ = app.emit("voice-level", 0.0_f32);
        let samples = match record {
            Ok(RecordOutcome::Phrase(samples)) => samples,
            Ok(RecordOutcome::NoSpeech) => {
                self.clear_voice_token(&token);
                return Ok(VoiceListenResult {
                    cancelled: false,
                    text: None,
                });
            }
            Ok(RecordOutcome::Cancelled) => {
                self.clear_voice_token(&token);
                return Ok(VoiceListenResult {
                    cancelled: true,
                    text: None,
                });
            }
            Err(error) => {
                self.clear_voice_token(&token);
                return Err(error.to_string());
            }
        };
        let _ = app.emit("voice-thinking", true);

        let base_url = tokio::select! {
            _ = token.wait() => {
                self.clear_voice_token(&token);
                return Ok(VoiceListenResult { cancelled: true, text: None });
            }
            result = ensure_task => match result {
                Ok(Ok(base_url)) => base_url,
                Ok(Err(error)) => {
                    self.clear_voice_token(&token);
                    return Err(error);
                }
                Err(error) => {
                    self.clear_voice_token(&token);
                    return Err(format!("Подготовка STT завершилась аварийно: {error}"));
                }
            },
        };

        let text = tokio::select! {
            _ = token.wait() => {
                self.clear_voice_token(&token);
                return Ok(VoiceListenResult { cancelled: true, text: None });
            }
            result = transcribe(&base_url, &samples, "ru") => match result {
                Ok(text) => text,
                Err(error) => {
                    self.clear_voice_token(&token);
                    return Err(error.to_string());
                }
            },
        };

        self.clear_voice_token(&token);
        Ok(VoiceListenResult {
            cancelled: false,
            text: Some(text),
        })
    }

    fn clear_voice_token(&self, token: &Arc<CancelToken>) {
        let mut guard = self
            .voice_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if guard
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, token))
        {
            *guard = None;
        }
    }

    pub fn finish_dictation(&self) {
        let guard = self
            .voice_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(token) = guard.as_ref() {
            token.finish();
        }
    }

    /// Микрофон выключен или экран закрыт: запись и ожидание STT прекращаются.
    pub fn stop_voice_recording(&self) {
        let token = self
            .voice_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(token) = token {
            token.cancel();
        }
    }

    pub async fn cancel_voice(&self) {
        self.stop_voice_recording();
        let _turn = self.message_turn.lock().await;
        self.clear_pending_terminal();
        let mut pending = self
            .pending_scenario
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if pending.as_ref().is_some_and(|run| run.voice) {
            *pending = None;
            self.clear_clarification();
        }
    }

    /// Выполняет ожидающее голосовое действие после нажатия кнопки.
    pub async fn confirm_voice_terminal(&self) -> Result<TurnResult, String> {
        let _turn = self.message_turn.lock().await;
        let result = self.execute_confirmed_action()?;
        if let Some(run) = self.take_pending_scenario() {
            return Ok(self.run_scenario(run, Some(Ok(result))).await);
        }
        Ok(result)
    }

    fn execute_confirmed_action(&self) -> Result<TurnResult, String> {
        let pending = self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .ok_or_else(|| "Нет команды для подтверждения".to_owned())?;
        let command = match pending {
            PendingVoiceAction::Terminal(command) => command,
            PendingVoiceAction::CreateAndOpenFolder { name, file_manager } => {
                return Ok(create_and_open_folder_turn(&name, &file_manager));
            }
        };
        let action = AgentAction {
            action: "terminal".to_owned(),
            command: Some(command.clone()),
            target: None,
            url: None,
            path: None,
            query: None,
            text: None,
        };
        match execute_terminal(&action) {
            Ok(summary) => Ok(TurnResult {
                reply: "Команда выполнена.".to_owned(),
                tokens_per_second: None,
                actions: vec![summary],
            }),
            Err(error) => Ok(TurnResult {
                reply: "Команда не выполнена.".to_owned(),
                tokens_per_second: None,
                actions: vec![ActionSummary::failed("terminal", command, error)],
            }),
        }
    }

    pub async fn cancel_voice_terminal(&self) -> Option<TurnResult> {
        let _turn = self.message_turn.lock().await;
        self.clear_pending_terminal();
        self.take_pending_scenario().map(|run| {
            self.clear_clarification();
            TurnResult {
                reply: format!("Сценарий «{}» отменён.", run.name),
                tokens_per_second: None,
                actions: Vec::new(),
            }
        })
    }

    fn clear_pending_terminal(&self) {
        *self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    fn clear_clarification(&self) {
        *self
            .pending_clarification
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub fn list_scenarios(&self) -> Result<Scenario, String> {
        let path = self.scenario_path.as_ref().map_err(Clone::clone)?;
        scenarios::load(path)
    }

    #[cfg(test)]
    pub fn save_scenario(&self, scenario: Scenario) -> Result<Scenario, String> {
        let path = self.scenario_path.as_ref().map_err(Clone::clone)?;
        self.legacy_mode.store(true, Ordering::Relaxed);
        scenarios::save(path, scenario)
    }

    fn take_pending_scenario(&self) -> Option<ScenarioRun> {
        self.pending_scenario
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    pub async fn send_message(
        &self,
        text: &str,
        voice: bool,
        mut on_text: impl FnMut(&str) + Send,
    ) -> Result<TurnResult, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Пустое сообщение".to_owned());
        }
        let legacy = self.legacy_mode.load(Ordering::Relaxed);
        if !legacy {
            let reply = if let Some(r) = self.engine.resume(text).await {
                Some(r?)
            } else {
                let book = self.command_book()?;
                let hits = book.matches(text)?;
                let matched = if !hits.is_empty() {
                    Some((book, hits))
                } else {
                    builder::system(text)
                };
                if let Some((book, hits)) = matched {
                    self.clear_pending_terminal();
                    self.clear_clarification();
                    Some(
                        self.engine
                            .start(book, hits, self.command_settings())
                            .await?,
                    )
                } else {
                    None
                }
            };
            if let Some(reply) = reply {
                return Ok(TurnResult {
                    reply,
                    actions: vec![],
                    tokens_per_second: None,
                });
            }
        }
        let _turn = self.message_turn.lock().await;
        self.clear_pending_terminal();
        let pending = self.take_pending_scenario();
        let trigger = scenarios::normalize_trigger(text);

        if pending.is_some() && trigger == "отмена" {
            self.clear_clarification();
            return Ok(TurnResult {
                reply: "Сценарий отменён.".to_owned(),
                tokens_per_second: None,
                actions: Vec::new(),
            });
        }

        let saved = if !legacy {
            Scenario::default()
        } else {
            self.list_scenarios().unwrap_or_else(|error| {
                tracing::warn!(%error, "не удалось загрузить сценарии");
                Scenario::default()
            })
        };
        if let Some(block) = saved.matching_trigger(&trigger) {
            self.clear_clarification();
            let name = saved.names.get(&block.id).unwrap_or(&block.text).clone();
            let steps = saved
                .workflows()
                .map_err(|error| format!("Сценарий «{name}» не запущен. {error}"))?
                .remove(&block.id)
                .expect("validated trigger");
            let run = ScenarioRun {
                name,
                steps,
                next: 0,
                voice,
            };
            return Ok(self.run_scenario(run, None).await);
        }

        if let Some(mut run) = pending {
            let awaiting_clarification = self
                .pending_clarification
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_some();
            if awaiting_clarification {
                run.voice |= voice;
                let result = self.send_command(text, run.voice, true, &mut |_| {}).await;
                return Ok(self.run_scenario(run, Some(result)).await);
            }
        }
        self.send_command(text, voice, false, &mut on_text).await
    }

    async fn run_scenario(
        &self,
        mut run: ScenarioRun,
        mut resumed: Option<Result<TurnResult, String>>,
    ) -> TurnResult {
        let mut combined = TurnResult {
            reply: String::new(),
            tokens_per_second: None,
            actions: Vec::new(),
        };
        loop {
            let step = &run.steps[run.next];
            let result = match resumed.take() {
                Some(result) => result,
                // Only incoming user messages go through trigger matching.
                None => self.send_command(step, run.voice, false, &mut |_| {}).await,
            };
            let mut result = result.unwrap_or_else(|error| TurnResult {
                reply: error.clone(),
                tokens_per_second: None,
                actions: vec![ActionSummary::failed("scenario", step, error)],
            });
            if result.actions.is_empty() {
                let detail = "Команда не вызвала ни одного действия.";
                result
                    .actions
                    .push(ActionSummary::failed("scenario", step, detail));
                result.reply = format!("{detail} {}", result.reply.trim());
            }

            let failure = result.actions.iter().find(|action| !action.ok);
            if let Some(action) = failure {
                combined.reply = format!("Не удалось выполнить «{step}». {}", result.reply.trim());
                if let Some(detail) = action.detail.as_deref()
                    && !result.reply.contains(detail)
                {
                    combined.reply.push_str(&format!(" {detail}"));
                }
            }
            let waiting = asks_for_clarification(&result)
                || result
                    .actions
                    .iter()
                    .any(|action| action.pending_confirmation);
            let failed = failure.is_some();
            if failed {
                for action in &mut result.actions {
                    action.pending_confirmation = false;
                }
            }
            combined.actions.append(&mut result.actions);
            if result.tokens_per_second.is_some() {
                combined.tokens_per_second = result.tokens_per_second;
            }
            if failed {
                self.clear_clarification();
                self.clear_pending_terminal();
                break;
            }
            if waiting {
                *self
                    .pending_scenario
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(run);
                combined.reply = result.reply;
                break;
            }

            run.next += 1;
            if run.next == run.steps.len() {
                combined.reply = "Сценарий выполнен.".to_owned();
                break;
            }
        }
        combined
    }

    async fn send_command(
        &self,
        text: &str,
        voice: bool,
        resuming_scenario: bool,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<TurnResult, String> {
        let previous = self
            .pending_clarification
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();

        let mut clarification_request = text;
        let result = if let Some(pending) = previous.as_ref()
            && (resuming_scenario || !is_explicit_seek_request(text))
        {
            if let Some(options) = pending.close_options.as_ref() {
                // Уточнение по закрытию приложения разрешаем сразу, без модели:
                // пользователь мог ответить названием, «первое» или «да».
                if let Some(query) = resolve_clarification_choice(text, options) {
                    let apps = list_installed_apps();
                    Ok(self.close_request_result(&query, text, &apps, pending.history.clone()))
                } else if resuming_scenario {
                    *self
                        .pending_clarification
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(pending.clone());
                    Ok(clarification_turn(
                        "Уточните, какое из предложенных приложений закрыть.".to_owned(),
                    ))
                } else {
                    self.send_message_single(text, &[], voice, on_text).await
                }
            } else {
                // Ответ на уточнение: в модель уходит короткий фрагмент диалога.
                let original = &pending.history[0].content;
                let (original_verb, _) = request_parts(original);
                let (verb, _) = request_parts(text);
                let seeking = is_explicit_seek_request(original);
                let same_action = if seeking {
                    is_explicit_seek_request(text)
                } else if open_verb(&original_verb) {
                    open_verb(&verb)
                } else {
                    verb == original_verb
                };
                if resuming_scenario
                    && !same_action
                    && (clause_starts_with_action(text)
                        || is_explicit_seek_request(text)
                        || open_verb(&verb))
                {
                    Ok(clarification_turn(
                        pending.history.last().unwrap().content.clone(),
                    ))
                } else if resuming_scenario && seeking && !is_explicit_seek_request(text) {
                    let request = format!("{original_verb} {text}");
                    self.send_message_single(&request, &[], voice, on_text)
                        .await
                } else {
                    self.send_message_single(text, &pending.history, voice, on_text)
                        .await
                }
            }
        } else if let Some(parts) = split_compound_request(text) {
            let mut combined = TurnResult {
                reply: String::new(),
                tokens_per_second: None,
                actions: Vec::new(),
            };
            let mut outcome: Result<(), String> = Ok(());
            for part in parts {
                on_text("");
                match self.send_message_single(part, &[], voice, on_text).await {
                    Ok(mut part_result) => {
                        if !part_result.reply.trim().is_empty() {
                            if !combined.reply.is_empty() {
                                combined.reply.push(' ');
                            }
                            combined.reply.push_str(part_result.reply.trim());
                        }
                        if part_result.tokens_per_second.is_some() {
                            combined.tokens_per_second = part_result.tokens_per_second;
                        }
                        let asked = asks_for_clarification(&part_result);
                        let needs_confirmation = part_result
                            .actions
                            .iter()
                            .any(|action| action.pending_confirmation);
                        combined.actions.append(&mut part_result.actions);
                        if asked {
                            clarification_request = part;
                        }
                        if asked || needs_confirmation {
                            break;
                        }
                    }
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }
            outcome.map(|()| combined)
        } else {
            self.send_message_single(text, &[], voice, on_text).await
        };

        let result = match result {
            Ok(result) => result,
            Err(error) => {
                // Не теряем уточняющий контекст при временной ошибке модели.
                if let Some(pending) = previous {
                    *self
                        .pending_clarification
                        .lock()
                        .unwrap_or_else(|inner| inner.into_inner()) = Some(pending);
                }
                return Err(error);
            }
        };

        if asks_for_clarification(&result) {
            // Детерминированные уточнения (закрытие приложения) уже сами
            // сохранили варианты и историю — не перезаписываем их.
            let needs_store = self
                .pending_clarification
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_none();
            if needs_store {
                let mut history = previous.map(|pending| pending.history).unwrap_or_default();
                history.push(ChatMessage::user(clarification_request));
                history.push(ChatMessage::assistant(result.reply.trim().to_owned()));
                if history.len() > MAX_CLARIFICATION_MESSAGES {
                    let start = if resuming_scenario { 2 } else { 0 };
                    let end = start + history.len() - MAX_CLARIFICATION_MESSAGES;
                    history.drain(start..end);
                }
                *self
                    .pending_clarification
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) = Some(PendingClarification {
                    history,
                    close_options: None,
                });
            }
        }

        Ok(result)
    }

    async fn send_message_single(
        &self,
        text: &str,
        history: &[ChatMessage],
        voice: bool,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<TurnResult, String> {
        let text = text.trim();

        let (verb, target) = request_parts(text);
        // Явная перемотка — самостоятельный запрос, даже если модель ждала уточнения.
        if is_explicit_seek_request(text) {
            return Ok(match detect_seek_request(text) {
                Some(value) => self.seek_result(value),
                None => clarification_turn(
                    "Уточните длительность и направление. Например: «Перемотай на 90 секунд назад»."
                        .to_owned(),
                ),
            });
        }

        let apps = list_installed_apps();
        // Читаем при каждом запросе: настройка действует сразу после сохранения.
        let settings = Settings::load().unwrap_or_default();
        #[cfg(test)]
        let settings = self
            .command_test_config
            .as_ref()
            .map_or(settings, |(_, settings)| settings.clone());
        let file_manager = settings.file_manager.trim();
        let browser = settings.browser.as_str();
        let terminal = settings.terminal.as_str();

        if matches!(
            verb.as_str(),
            "открой" | "открыть" | "откройте" | "open" | "запусти" | "запустить" | "launch"
        ) {
            if desktop::is_terminal(target) {
                return Ok(desktop_turn(
                    "run_command",
                    "Терминал",
                    "Терминал открыт.",
                    desktop::launch_configured_terminal(terminal),
                ));
            }
            if desktop::is_browser(target) {
                return Ok(desktop_turn(
                    "run_command",
                    "Браузер",
                    "Браузер открыт.",
                    desktop::open_browser(browser, &apps),
                ));
            }
        }
        if let Some(count) = desktop::tab_request(text, number_word) {
            let summary = match count {
                Ok(count) => {
                    let title = format!("Новые вкладки ({count})");
                    let reply = format!("Открыто вкладок: {count}.");
                    desktop_turn(
                        "browser_tabs",
                        &title,
                        &reply,
                        desktop::open_tabs(count, browser, &apps),
                    )
                }
                Err(error) => clarification_turn(error),
            };
            return Ok(summary);
        }
        if let Some(name) = create_and_open_folder_request(text) {
            if voice {
                *self
                    .pending_terminal
                    .lock()
                    .unwrap_or_else(|error| error.into_inner()) =
                    Some(PendingVoiceAction::CreateAndOpenFolder {
                        name: name.to_owned(),
                        file_manager: file_manager.to_owned(),
                    });
                let mut summary = ActionSummary::pending_terminal(
                    format!("Создать и открыть папку «{name}»"),
                    "Ожидает подтверждения",
                );
                summary.type_ = "open_path".to_owned();
                return Ok(TurnResult {
                    reply: "Подтвердите создание папки на экране.".to_owned(),
                    tokens_per_second: None,
                    actions: vec![summary],
                });
            }
            return Ok(create_and_open_folder_turn(name, file_manager));
        }

        // Закрытие приложения — однозначный сценарий: ищем по названию,
        // при неоднозначности переспрашиваем, затем завершаем найденные процессы.
        if history.is_empty()
            && let Some(query) = detect_close_app_request(text)
        {
            if has_unspecified_target(&query)
                || query
                    .split_whitespace()
                    .any(|word| word.eq_ignore_ascii_case("or") || word.to_lowercase() == "или")
            {
                return Ok(clarification_turn(
                    "Уточните, какое приложение закрыть.".to_owned(),
                ));
            }
            if let Some(target) = default_close_target(&query, &settings, &apps) {
                let Some(target) = target else {
                    return Ok(clarification_turn(
                        "Не удалось определить приложение по умолчанию. Уточните его название."
                            .to_owned(),
                    ));
                };
                return Ok(self.close_request_result(&target, text, &apps, Vec::new()));
            }
            return Ok(self.close_request_result(&query, text, &apps, Vec::new()));
        }

        // Перемотку разбирает код: маленькая модель путает знак и «next».
        if history.is_empty()
            && allows_media(text)
            && let Some(value) = detect_seek_request(text)
        {
            return Ok(self.seek_result(value));
        }

        let base_url = self.ready_base_url()?;
        let client =
            LlmClient::new(&base_url, LOCAL_MODEL_ID).map_err(|error| error.to_string())?;
        let brain = Brain::new(client.with_thinking(settings.local.thinking));
        let app_context = format!(
            "\nПриложения по умолчанию: файлы/проводник — {}; браузер — {}; терминал — {}. Для открытия и закрытия используй эти названия.",
            if file_manager.is_empty() {
                desktop::system_file_manager_name(&apps)
                    .unwrap_or_else(|| "системный файловый менеджер".to_owned())
            } else {
                application_label(file_manager, &apps)
            },
            if browser.is_empty() {
                desktop::system_browser_name(&apps)
                    .unwrap_or_else(|| "системный браузер".to_owned())
            } else {
                application_label(browser, &apps)
            },
            if terminal.is_empty() {
                desktop::automatic_terminal_name(|name| {
                    let path = std::env::var_os("PATH")?;
                    desktop::find_executable_in(name, &path)
                })
                .unwrap_or_else(|| "не обнаружен".to_owned())
            } else {
                application_label(terminal, &apps)
            }
        );
        let context = if history.is_empty() {
            app_context
        } else {
            format!("Пользователь отвечает на твой вопрос. Выполни исходный запрос.{app_context}")
        };

        let mut execute_action = |action: &AgentAction| -> Result<ActionSummary, String> {
            match action.normalized_kind().as_str() {
                "open" => execute_open(action, &apps, file_manager, browser, terminal),
                "time" => current_time(),
                "volume" => set_volume(action),
                "media" => {
                    let value = action.query().ok_or("Не указано действие с плеером.")?;
                    media_control(&self.playerctl, value)
                }
                "terminal" => {
                    if voice {
                        let command = action
                            .command()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .ok_or_else(|| "Не указана команда терминала.".to_owned())?;
                        *self
                            .pending_terminal
                            .lock()
                            .unwrap_or_else(|error| error.into_inner()) =
                            Some(PendingVoiceAction::Terminal(command.to_owned()));
                        Ok(ActionSummary::pending_terminal(
                            command.to_owned(),
                            "Ожидает подтверждения",
                        ))
                    } else {
                        execute_terminal(action)
                    }
                }
                "close_app" => execute_close_app(action, &apps),
                "search_google" => execute_search(action, "search_google", "Google", browser),
                "search_youtube" => execute_search(action, "search_youtube", "YouTube", browser),
                other => Err(format!("Неизвестное действие: {other}")),
            }
        };

        let result = brain
            .handle(text, history, Some(&context), &mut execute_action, on_text)
            .await
            .map_err(|error| error.to_string())?;

        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let LlmStatus::Ready {
            base_url: current_url,
            tokens_per_second,
        } = &mut *status
            && *current_url == base_url
        {
            *tokens_per_second = result.tokens_per_second;
        }
        Ok(result)
    }

    fn seek_result(&self, value: String) -> TurnResult {
        let (reply, action) = match media_control(&self.playerctl, &value) {
            Ok(summary) => (format!("{}.", summary.title), summary),
            Err(error) => (
                format!("Не получилось: {error}"),
                ActionSummary::failed("media", value, error),
            ),
        };
        TurnResult {
            reply,
            tokens_per_second: None,
            actions: vec![action],
        }
    }

    /// Выполняет запрос на закрытие приложения. При неоднозначности сохраняет
    /// короткий диалог и варианты, чтобы следующий ответ пользователя сразу
    /// продолжил именно это действие.
    fn close_request_result(
        &self,
        query: &str,
        user_text: &str,
        apps: &[InstalledApp],
        mut history: Vec<ChatMessage>,
    ) -> TurnResult {
        let resolution = resolve_close_query(query, apps);
        if let CloseResolution::Ask { question, options } = resolution {
            let result = clarification_turn(question);
            history.push(ChatMessage::user(user_text));
            history.push(ChatMessage::assistant(result.reply.clone()));
            if history.len() > MAX_CLARIFICATION_MESSAGES {
                history = history[history.len() - MAX_CLARIFICATION_MESSAGES..].to_vec();
            }
            *self
                .pending_clarification
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some(PendingClarification {
                history,
                close_options: Some(options),
            });
            return result;
        }

        let result = match resolution {
            CloseResolution::App(app) => close_app_result(&app, query),
            CloseResolution::ProcessQuery(query) => close_process_query_result(&query),
            CloseResolution::Ask { .. } => unreachable!(),
        };
        *self
            .pending_clarification
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        result
    }

    fn checked_status(&self) -> LlmStatus {
        let mut server = self
            .server
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut status = self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        status.check_ready(|| {
            let process = server
                .as_mut()
                .ok_or_else(|| "llama-server не запущен. Нажмите «Повторить запуск».".to_owned())?;
            process.check_alive().map_err(|error| error.to_string())
        });
        if matches!(&*status, LlmStatus::Error(_)) {
            server.take();
        }
        status.clone()
    }

    pub fn command_settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }
    pub fn command_book(&self) -> Result<builder::Book, String> {
        builder::load(self.scenario_path.as_ref().map_err(Clone::clone)?)
    }
    pub fn ready_base_url(&self) -> Result<String, String> {
        #[cfg(test)]
        if let Some((base_url, _)) = &self.command_test_config {
            return Ok(base_url.clone());
        }
        match self.checked_status() {
            LlmStatus::Disabled => Err("Команда не найдена. Локальный ИИ выключен.".into()),
            LlmStatus::Ready { base_url, .. } => Ok(base_url),
            LlmStatus::Installing { .. } => Err("Модель ещё устанавливается".to_owned()),
            LlmStatus::Starting => Err("Модель ещё запускается".to_owned()),
            LlmStatus::NotConfigured { .. } => {
                Err("Модель не настроена. Установите её или выберите файл в настройках.".to_owned())
            }
            LlmStatus::ModelMissing { path } => Err(format!(
                "Файл модели не найден: {path}. Установите модель или выберите файл в настройках."
            )),
            LlmStatus::Error(message) => Err(message),
        }
    }

    pub async fn save_settings(
        self: &Arc<Self>,
        settings: Settings,
    ) -> Result<SettingsView, String> {
        let mut settings = settings;
        settings.normalize();
        if !settings.browser.is_empty() {
            desktop::browser_path(&settings.browser)?;
        }
        if !settings.terminal.is_empty() {
            desktop::terminal_path(&settings.terminal)?;
        }
        let (stt_changed, local_changed) = {
            let current = self
                .settings
                .read()
                .unwrap_or_else(|error| error.into_inner());
            (
                current.stt_model_path != settings.stt_model_path,
                current.local != settings.local,
            )
        };
        if local_changed {
            settings.validate().map_err(|error| error.to_string())?;
        }
        settings.save().map_err(|error| error.to_string())?;

        *self
            .settings
            .write()
            .unwrap_or_else(|error| error.into_inner()) = settings.clone();
        *self
            .settings_error
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
        if stt_changed {
            self.stop_voice_server().await;
        }
        if local_changed {
            self.restart_llm();
        }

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
        self.checked_status().view()
    }

    fn set_status(&self, status: LlmStatus) {
        *self
            .status
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = status;
    }
}

fn desktop_turn(kind: &str, title: &str, reply: &str, result: Result<(), String>) -> TurnResult {
    let (reply, action) = match result {
        Ok(()) => {
            let mut action = ActionSummary::run_command(title, None);
            action.type_ = kind.to_owned();
            (reply.to_owned(), action)
        }
        Err(error) => (error.clone(), ActionSummary::failed(kind, title, error)),
    };
    TurnResult {
        reply,
        tokens_per_second: None,
        actions: vec![action],
    }
}

fn asks_for_clarification(result: &TurnResult) -> bool {
    result
        .actions
        .iter()
        .any(|action| action.type_ == "ask" || action.needs_choice)
}

fn clarification_turn(question: String) -> TurnResult {
    TurnResult {
        reply: question.clone(),
        tokens_per_second: None,
        actions: vec![ActionSummary::ask(question)],
    }
}

#[derive(Debug)]
enum CloseResolution {
    App(InstalledApp),
    ProcessQuery(String),
    Ask {
        question: String,
        options: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct RunningProcess {
    pid: i32,
}

fn resolve_close_query(query: &str, apps: &[InstalledApp]) -> CloseResolution {
    let query = query.trim();
    let matches = find_matching_apps_with_confidence(query, apps);
    if matches.is_empty() {
        return CloseResolution::ProcessQuery(query.to_owned());
    }

    let exact = matches
        .iter()
        .filter(|item| item.exact_name)
        .collect::<Vec<_>>();
    if exact.len() == 1 {
        return CloseResolution::App(exact[0].app.clone());
    }
    if exact.len() > 1
        && exact
            .iter()
            .all(|item| item.app.command == exact[0].app.command)
    {
        return CloseResolution::App(exact[0].app.clone());
    }
    if matches.len() == 1 && matches[0].name_match {
        return CloseResolution::App(matches[0].app.clone());
    }

    let options = matches
        .iter()
        .take(4)
        .map(|item| item.app.name.clone())
        .collect::<Vec<_>>();
    if options.len() == 1 {
        CloseResolution::Ask {
            question: format!("Точного совпадения нет. Закрыть «{}»?", options[0]),
            options,
        }
    } else {
        CloseResolution::Ask {
            question: format!(
                "Уточните, какое приложение закрыть: {}?",
                options
                    .iter()
                    .map(|name| format!("«{name}»"))
                    .collect::<Vec<_>>()
                    .join(" или ")
            ),
            options,
        }
    }
}

fn resolve_clarification_choice(answer: &str, options: &[String]) -> Option<String> {
    let lower = answer.trim().trim_end_matches(['.', '!']).to_lowercase();
    if options.len() == 1 && matches!(lower.as_str(), "да" | "ага" | "yes" | "ок" | "окей")
    {
        return options.first().cloned();
    }
    let index = match lower.as_str() {
        "первое" | "первый" | "1" => Some(0),
        "второе" | "второй" | "2" => Some(1),
        "третье" | "третий" | "3" => Some(2),
        "четвертое" | "четвёртое" | "четвертый" | "четвёртый" | "4" => {
            Some(3)
        }
        _ => None,
    };
    if let Some(index) = index {
        return options.get(index).cloned();
    }
    options
        .iter()
        .find(|option| option.to_lowercase() == lower)
        .cloned()
}

fn close_app_result(app: &InstalledApp, query: &str) -> TurnResult {
    match close_app_processes(app, query) {
        Ok(summary) => TurnResult {
            reply: format!("Закрыто: {}.", summary.title),
            tokens_per_second: None,
            actions: vec![summary],
        },
        Err(error) => TurnResult {
            reply: format!("Не удалось закрыть «{}»: {error}", app.name),
            tokens_per_second: None,
            actions: vec![ActionSummary::failed("close_app", app.name.clone(), error)],
        },
    }
}

fn close_process_query_result(query: &str) -> TurnResult {
    match close_processes_by_query(query) {
        Ok(summary) => TurnResult {
            reply: format!("Закрыто: {}.", summary.title),
            tokens_per_second: None,
            actions: vec![summary],
        },
        Err(error) => TurnResult {
            reply: format!("Приложение «{query}» не найдено или не запущено."),
            tokens_per_second: None,
            actions: vec![ActionSummary::failed("close_app", query.to_owned(), error)],
        },
    }
}

fn execute_close_app(action: &AgentAction, apps: &[InstalledApp]) -> Result<ActionSummary, String> {
    let query = action
        .query()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Не указано название приложения для закрытия.".to_owned())?;
    match resolve_close_query(query, apps) {
        CloseResolution::App(app) => close_app_processes(&app, query),
        CloseResolution::ProcessQuery(query) => close_processes_by_query(&query),
        CloseResolution::Ask { question, .. } => Err(question),
    }
}

pub(crate) fn application_running(app: &InstalledApp, close: bool) -> Result<bool, String> {
    let processes = find_processes_by_candidates(&process_candidates_for_app(app, &app.command));
    if close {
        if processes.is_empty() {
            return Err("Приложение не запущено.".into());
        }
        for p in &processes {
            // SAFETY: use only process IDs returned by local application discovery.
            if unsafe { libc::kill(p.pid, libc::SIGTERM) } != 0 {
                return Err("Не удалось запросить закрытие.".into());
            }
        }
    }
    Ok(!processes.is_empty())
}

fn close_app_processes(app: &InstalledApp, query: &str) -> Result<ActionSummary, String> {
    let candidates = process_candidates_for_app(app, query);
    let processes = find_processes_by_candidates(&candidates);
    if processes.is_empty() {
        return Err(format!("приложение «{}» не запущено", app.name));
    }
    let pids = processes.iter().map(|item| item.pid).collect::<Vec<_>>();
    terminate_processes(&pids)?;
    Ok(ActionSummary::close_app(
        app.name.clone(),
        format!("Завершены процессы: {}", format_pids(&pids)),
    ))
}

fn close_processes_by_query(query: &str) -> Result<ActionSummary, String> {
    let mut candidates = Vec::new();
    add_process_candidate(&mut candidates, query);
    let processes = find_processes_by_candidates(&candidates);
    if processes.is_empty() {
        return Err(format!("процесс «{query}» не найден"));
    }
    let pids = processes.iter().map(|item| item.pid).collect::<Vec<_>>();
    terminate_processes(&pids)?;
    Ok(ActionSummary::close_app(
        query.to_owned(),
        format!("Завершены процессы: {}", format_pids(&pids)),
    ))
}

fn process_candidates_for_app(app: &InstalledApp, query: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    add_process_candidate(&mut candidates, &app.command);
    add_process_candidate(&mut candidates, &app.name);
    if let Some(stem) = app
        .desktop_file
        .file_stem()
        .and_then(|value| value.to_str())
    {
        add_process_candidate(&mut candidates, stem);
    }
    for arg in &app.exec {
        if arg.starts_with('-') || arg.starts_with("http://") || arg.starts_with("https://") {
            continue;
        }
        add_process_candidate(&mut candidates, arg);
    }
    add_process_candidate(&mut candidates, query);
    candidates
}

fn add_process_candidate(candidates: &mut Vec<String>, value: &str) {
    const GENERIC: &[&str] = &[
        "flatpak",
        "snap",
        "sh",
        "bash",
        "env",
        "run",
        "timeout",
        "xdgopen",
        "gio",
        "python",
        "python3",
        "zoky",
        "llamaserver",
        "systemd",
        "dbusdaemon",
    ];
    let value = value
        .trim()
        .trim_matches(['"', '\'', '«', '»', '(', ')', ',', '!', '?']);
    if value.is_empty() {
        return;
    }
    let lower = value.to_lowercase();
    let basename = lower.rsplit('/').next().unwrap_or(&lower);
    let basename = basename.trim_end_matches(".desktop");
    let normalized = process_normalize(basename);
    if normalized.len() >= 3 && !GENERIC.contains(&normalized.as_str()) {
        push_unique(candidates, normalized);
    }
    if let Some(last) = basename.rsplit('.').next() {
        let normalized = process_normalize(last);
        if normalized.len() >= 3 && !GENERIC.contains(&normalized.as_str()) {
            push_unique(candidates, normalized);
        }
    }
    // Для команд вида «/opt/App/App --flag» добавляем имя файла из пути.
    if let Some(filename) = Path::new(value).file_name().and_then(|name| name.to_str()) {
        let normalized = process_normalize(filename);
        if normalized.len() >= 3 && !GENERIC.contains(&normalized.as_str()) {
            push_unique(candidates, normalized);
        }
    }
}

fn push_unique(values: &mut Vec<String>, value: String) {
    if !values.iter().any(|item| item == &value) {
        values.push(value);
    }
}

fn process_normalize(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

fn find_processes_by_candidates(candidates: &[String]) -> Vec<RunningProcess> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let self_pid = std::process::id() as i32;
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if pid <= 1 || pid == self_pid {
            continue;
        }

        // A zombie retains its name in /proc but no longer runs an application.
        let Ok(cmdline) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if cmdline.is_empty() {
            continue;
        }
        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let comm = process_normalize(comm.trim());
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| path.file_name().map(|name| name.to_owned()))
            .map(|name| process_normalize(&name.to_string_lossy()))
            .unwrap_or_default();
        let args = cmdline
            .split(|byte| *byte == 0)
            .filter(|part| !part.is_empty())
            .map(|part| process_normalize(&String::from_utf8_lossy(part)))
            .collect::<Vec<_>>();

        let matched = candidates.iter().any(|candidate| {
            comm == *candidate || exe == *candidate || args.iter().any(|arg| arg == candidate)
        });
        if matched {
            found.push(RunningProcess { pid });
        }
    }
    found
}

fn terminate_processes(pids: &[i32]) -> Result<(), String> {
    for &pid in pids {
        // SAFETY: kill — обычный системный вызов; PID проверен по /proc.
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
    }

    let deadline = Instant::now() + Duration::from_millis(350);
    while Instant::now() < deadline {
        if pids
            .iter()
            .all(|pid| !Path::new(&format!("/proc/{pid}")).exists())
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    for &pid in pids {
        if Path::new(&format!("/proc/{pid}")).exists() {
            // SAFETY: завершаем только те PID, которые нашли по имени приложения.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
    Ok(())
}

fn format_pids(pids: &[i32]) -> String {
    pids.iter()
        .map(|pid| pid.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn detect_close_app_request(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if lower.contains("процесс")
        || lower.contains("process")
        || lower.contains("служб")
        || lower.contains("systemctl")
        || lower.contains("pgrep")
        || lower.contains("pkill")
        || lower.contains("kill")
    {
        return None;
    }

    const CLOSE_VERBS: &[&str] = &[
        "закрой",
        "закрыть",
        "закрывай",
        "выключи",
        "выключить",
        "останови приложение",
        "остановить приложение",
        "заверши приложение",
        "завершить приложение",
        "close",
        "quit",
        "terminate",
    ];
    let (verb, rest) = request_parts(text);
    let request = format!("{verb} {rest}");
    if !CLOSE_VERBS.iter().any(|word| {
        request
            .strip_prefix(word)
            .is_some_and(|tail| tail.starts_with(char::is_whitespace))
    }) {
        return None;
    }
    let target = extract_close_target(&request)?;
    let target_lower = target.to_lowercase();
    // «Выключи музыку/звук» — это управление плеером или громкостью, а не
    // закрытие приложения. Явные «закрой» и «выключи приложение» оставляем.
    let audio_target = [
        "музык",
        "видео",
        "плеер",
        "звук",
        "громкост",
        "звучани",
        "воспроизвед",
        "трек",
        "песн",
        "фильм",
        "плейлист",
    ]
    .iter()
    .any(|word| target_lower.contains(word));
    let explicit_app = lower.contains("приложение") || lower.contains("программ");
    let explicit_close = ["закрой", "закрыть", "заверши", "завершить"]
        .iter()
        .any(|verb| lower.contains(verb));
    if audio_target && !explicit_app && !explicit_close {
        return None;
    }
    Some(target)
}

fn extract_close_target(text: &str) -> Option<String> {
    let mut value = text
        .trim()
        .trim_matches(['"', '\'', '«', '»', '.', '!', '?', ','])
        .trim()
        .to_owned();

    const VERBS: &[&str] = &[
        "пожалуйста",
        "закрой",
        "закрыть",
        "закрывай",
        "выключи",
        "выключить",
        "останови",
        "остановить",
        "заверши",
        "завершить",
        "close",
        "quit",
        "terminate",
    ];
    const NOUNS: &[&str] = &["приложение", "программу", "app", "application"];

    loop {
        let mut changed = false;
        for word in VERBS.iter().chain(NOUNS.iter()) {
            if let Some(rest) = strip_leading_word(&value, word) {
                value = rest.trim_start_matches([' ', ',', ':', '-']).to_owned();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }

    let value = value
        .trim()
        .trim_matches(['"', '\'', '«', '»', '.', '!', '?', ','])
        .trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn strip_leading_word<'a>(value: &'a str, word: &str) -> Option<&'a str> {
    let end = word.len();
    if !value.is_char_boundary(end) {
        return None;
    }
    let head = &value[..end];
    let rest = &value[end..];
    if head.to_lowercase() == word.to_lowercase()
        && !rest.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')
    {
        Some(rest)
    } else {
        None
    }
}

/// Выполняет shell-команду через terminal и возвращает вывод модели.
fn execute_terminal(action: &AgentAction) -> Result<ActionSummary, String> {
    let command = action
        .command()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Не указана команда терминала.".to_owned())?;
    let lower_command = command.to_lowercase();
    let stops_process = lower_command.contains("pkill")
        || lower_command.contains("kill ")
        || lower_command.contains("kill -");
    let diagnoses_process = lower_command.contains("pgrep") || lower_command.contains("ps ");
    if stops_process && diagnoses_process {
        return Err(
            "Не объединяй диагностику и остановку процесса в одну команду. \
             Сначала выполни только диагностику (`pgrep -af ...` или `ps ...`), \
             посмотри PID, затем отдельным вызовом останови процесс."
                .to_owned(),
        );
    }

    let output = Command::new("timeout")
        .args(["15", "sh", "-c", command])
        // Команды выполняются из домашней папки, а не из папки проекта.
        .current_dir(std::env::var("HOME").unwrap_or_else(|_| "/".to_owned()))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("не удалось выполнить команду: {error}"))?;

    let mut detail = String::new();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stdout.trim().is_empty() {
        detail.push_str("stdout:\n");
        detail.push_str(stdout.trim());
        detail.push('\n');
    }
    if !stderr.trim().is_empty() {
        detail.push_str("stderr:\n");
        detail.push_str(stderr.trim());
        detail.push('\n');
    }
    if detail.is_empty() {
        detail.push_str("Команда выполнена без вывода.");
    }
    if detail.chars().count() > 1800 {
        detail = detail.chars().take(1800).collect::<String>() + "…";
    }

    let code = output.status.code().unwrap_or(-1);
    if output.status.success() {
        Ok(ActionSummary::terminal(command.to_owned(), detail))
    } else if code == 124 {
        Err(format!(
            "Команда «{command}» превысила лимит 15 секунд и была остановлена."
        ))
    } else {
        Err(format!(
            "Команда «{command}» завершилась с кодом {code}. {detail}"
        ))
    }
}

/// Сайты, которые часто называют по-русски.
pub(crate) const SITES: &[(&str, &str)] = &[
    ("пинтерест", "pinterest.com"),
    ("pinterest", "pinterest.com"),
    ("ютуб", "youtube.com"),
    ("youtube", "youtube.com"),
    ("вк", "vk.com"),
    ("телеграм", "web.telegram.org"),
    ("telegram", "web.telegram.org"),
    ("дискорд", "discord.com/app"),
    ("discord", "discord.com/app"),
    ("вконтакте", "vk.com"),
    ("гугл", "google.com"),
    ("яндекс", "ya.ru"),
    ("гитхаб", "github.com"),
    ("твич", "twitch.tv"),
    ("реддит", "reddit.com"),
    ("википедия", "ru.wikipedia.org"),
];

/// Один инструмент для всего, что можно открыть. Порядок: путь,
/// приложение с точным именем, известный сайт, адрес, похожее приложение, поиск.
fn default_close_target(
    query: &str,
    settings: &Settings,
    apps: &[InstalledApp],
) -> Option<Option<String>> {
    let target = if desktop::is_browser(query) {
        if settings.browser.trim().is_empty() {
            desktop::system_browser_name(apps)
        } else {
            Some(settings.browser.trim().to_owned())
        }
    } else if desktop::is_terminal(query) {
        if settings.terminal.trim().is_empty() {
            desktop::automatic_terminal_command()
        } else {
            Some(settings.terminal.trim().to_owned())
        }
    } else if matches!(query.trim().to_lowercase().as_str(), "проводник" | "файлы") {
        if settings.file_manager.trim().is_empty() {
            desktop::system_file_manager_name(apps)
        } else {
            Some(settings.file_manager.trim().to_owned())
        }
    } else {
        return None;
    };
    Some(target.map(|target| application_label(&target, apps)))
}

fn application_label(name: &str, apps: &[InstalledApp]) -> String {
    find_exact_app(name, apps)
        .map(|app| app.name)
        .unwrap_or_else(|| name.to_owned())
}

fn execute_open(
    action: &AgentAction,
    apps: &[InstalledApp],
    file_manager: &str,
    browser: &str,
    terminal: &str,
) -> Result<ActionSummary, String> {
    let target = action
        .target()
        .map(|value| value.trim().trim_matches(['"', '«', '»', '.', '!', '?']))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Не указано, что открыть.".to_owned())?;

    if desktop::is_terminal(target) {
        desktop::launch_configured_terminal(terminal)?;
        return Ok(ActionSummary::run_command("Терминал", None));
    }
    if desktop::is_browser(target) {
        desktop::open_browser(browser, apps)?;
        return Ok(ActionSummary::run_command("Браузер", None));
    }

    if target.starts_with('/') || target.starts_with('~') {
        let path = expand_home_path(target);
        if !Path::new(&path).exists() {
            return Err(format!("Путь «{path}» не существует."));
        }
        desktop::open_with_system(&path)?;
        return Ok(ActionSummary::open_path(path));
    }

    // «Папка X» — всегда папка. Без этого слова сначала ищем программу.
    let (name, asked_folder) = folder_name(target);
    if !file_manager.is_empty() && matches!(name.as_str(), "проводник" | "файлы") {
        if let Some(app) = find_exact_app(file_manager, apps) {
            return launch(&app);
        }
        let home = std::env::var("HOME").map_err(|_| "Не найдена домашняя папка.".to_owned())?;
        return open_folder(home, file_manager);
    }
    if !asked_folder {
        if let Some(app) = find_exact_app(target, apps) {
            return launch(&app);
        }
    }
    if let Some(path) = find_folder(&name, asked_folder) {
        return open_folder(path, file_manager);
    }
    if asked_folder {
        return Err(format!("Папка «{name}» не найдена."));
    }

    // Установленное приложение важнее сайта: «телеграм» открывает программу.
    let similar: Vec<_> = find_matching_apps_with_confidence(target, apps)
        .into_iter()
        .filter(|item| item.name_match)
        .collect();
    let lower = target.to_lowercase();
    let exact_site = SITES.iter().find(|(name, _)| *name == lower);
    // У этих сайтов бывает и программа: если она установлена, открываем её.
    if exact_site.is_none()
        || matches!(
            lower.as_str(),
            "телеграм" | "telegram" | "дискорд" | "discord"
        )
    {
        match similar.as_slice() {
            [only] => return launch(&only.app),
            [first, second, ..] => {
                return Ok(ActionSummary::ask(format!(
                    "Что открыть: «{}» или «{}»?",
                    first.app.name, second.app.name
                )));
            }
            [] => {}
        }
    }

    // Затем сайт: точное название, название с опечаткой или сам адрес.
    let site = exact_site
        .or_else(|| SITES.iter().find(|(name, _)| is_typo(&lower, name)))
        .map(|(_, url)| *url)
        .or_else(|| (target.contains('.') && !target.contains(' ')).then_some(target));
    if let Some(site) = site {
        let url = normalize_url(site)?;
        desktop::open_url(&url, browser)?;
        return Ok(ActionSummary::open_url(url));
    }

    let url = format!("https://www.google.com/search?q={}", urlencode(target));
    desktop::open_url(&url, browser)?;
    Ok(ActionSummary::search(
        "search_google",
        format!("Google: {target}"),
        url,
    ))
}

/// Открывает папку в выбранном файловом менеджере или в системном.
pub(crate) fn open_folder(path: String, file_manager: &str) -> Result<ActionSummary, String> {
    if file_manager.is_empty() {
        desktop::open_with_system(&path)?;
    } else {
        Command::new(file_manager)
            .arg(&path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("не удалось запустить «{file_manager}»: {error}"))?;
    }
    Ok(ActionSummary::open_path(path))
}

/// Убирает служебные слова и говорит, просили ли именно папку.
fn folder_name(target: &str) -> (String, bool) {
    let mut asked = false;
    let lower = target.to_lowercase();
    let words: Vec<&str> = lower
        .split_whitespace()
        .filter(|word| {
            let folder = word.starts_with("папк") || word.starts_with("директори");
            asked |= folder;
            !folder && !matches!(*word, "в" | "с" | "мою" | "мне" | "названием")
        })
        .collect();
    (words.join(" "), asked)
}

/// Стандартные папки по-русски, а для «папка X» — поиск по домашней папке.
fn find_folder(name: &str, search: bool) -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let standard = match name {
        "файлы" | "проводник" | "домашняя" | "домашнюю" | "домой" =>
        {
            return Some(home);
        }
        "файлы домашнем разделе" | "домашний раздел" => {
            return Some(home);
        }
        "загрузки" => "DOWNLOAD",
        "документы" => "DOCUMENTS",
        "музыка" | "музыку" => "MUSIC",
        "видео" => "VIDEOS",
        "картинки" | "изображения" => "PICTURES",
        "рабочий стол" => "DESKTOP",
        "" => return Some(home),
        _ => {
            return search
                .then(|| search_folder(Path::new(&home), name, 3))
                .flatten();
        }
    };
    let output = Command::new("xdg-user-dir").arg(standard).output().ok()?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Path::new(&path).is_dir().then_some(path)
}

/// Ищет папку по имени без учёта регистра, сначала на верхних уровнях.
fn search_folder(root: &Path, name: &str, depth: usize) -> Option<String> {
    let dirs: Vec<_> = std::fs::read_dir(root)
        .ok()?
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
        .collect();
    if let Some(found) = dirs
        .iter()
        .find(|entry| entry.file_name().to_string_lossy().to_lowercase() == name)
    {
        return Some(found.path().to_string_lossy().into_owned());
    }
    if depth <= 1 {
        return None;
    }
    dirs.iter()
        .find_map(|entry| search_folder(&entry.path(), name, depth - 1))
}

/// Опечатка: одна замена, вставка или пропуск буквы в слове от 5 букв,
/// две — в слове от 8 букв.
fn is_typo(input: &str, name: &str) -> bool {
    let a: Vec<char> = input.chars().collect();
    let b: Vec<char> = name.chars().collect();
    let allowed = match a.len().min(b.len()) {
        0..=4 => return false,
        5..=7 => 1,
        _ => 2,
    };
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let cost = (diagonal + usize::from(x != y))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            diagonal = row[j + 1];
            row[j + 1] = cost;
        }
    }
    row[b.len()] <= allowed
}

fn current_time() -> Result<ActionSummary, String> {
    let output = Command::new("date")
        .arg("+%H:%M, %d.%m.%Y")
        .output()
        .map_err(|error| format!("не удалось узнать время: {error}"))?;
    let now = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(ActionSummary::terminal(format!("Сейчас {now}"), now))
}

/// Значение: «30» — поставить, «+10»/«-10» — изменить.
pub(crate) fn pactl_volume_args(value: &str) -> Result<[String; 2], String> {
    let value = value.trim().trim_end_matches('%');
    let number: i32 = value
        .parse()
        .map_err(|_| format!("Непонятная громкость: «{value}»"))?;
    let level = if value.starts_with(['+', '-']) {
        format!("{:+}%", number.clamp(-100, 100))
    } else {
        format!("{}%", number.clamp(0, 100))
    };
    Ok(["set-sink-volume".to_owned(), level])
}

fn set_volume(action: &AgentAction) -> Result<ActionSummary, String> {
    let value = action.query().ok_or("Не указана громкость.")?;
    let [command, level] = pactl_volume_args(value)?;
    let status = Command::new("pactl")
        .args([command.as_str(), "@DEFAULT_SINK@", level.as_str()])
        .status()
        .map_err(|error| format!("не удалось запустить pactl: {error}"))?;
    if !status.success() {
        return Err("pactl не смог изменить громкость.".to_owned());
    }
    let title = match level.as_str() {
        level => match level.split_at(1) {
            ("+", amount) => format!("Громче на {amount}"),
            ("-", amount) => format!("Тише на {amount}"),
            _ => format!("Громкость {level}"),
        },
    };
    Ok(ActionSummary::terminal(title.clone(), title))
}

/// Значение: «pause» — пауза, «play»/«resume» — продолжить, «next»/«previous» —
/// соседний трек, «+10»/«-10» — перемотка.
fn playerctl_media_args(value: &str) -> Result<(Vec<String>, String), String> {
    let value = value.trim().to_lowercase();
    if value.contains("предыдущ") || value.contains("прошл") || value.contains("previous")
    {
        return Ok((vec!["previous".to_owned()], "Предыдущий трек".to_owned()));
    }
    if value.contains("следующ") {
        return Ok((vec!["next".to_owned()], "Следующий трек".to_owned()));
    }
    match value.as_str() {
        "pause" | "пауза" => {
            return Ok((vec!["pause".to_owned()], "Пауза".to_owned()));
        }
        "play" | "resume" | "продолжить" => {
            return Ok((
                vec!["play".to_owned()],
                "Продолжаю воспроизведение".to_owned(),
            ));
        }
        "next" => {
            return Ok((vec!["next".to_owned()], "Следующий трек".to_owned()));
        }
        "previous" => {
            return Ok((vec!["previous".to_owned()], "Предыдущий трек".to_owned()));
        }
        _ => {}
    }
    let number: f64 = value
        .trim_end_matches("секунд")
        .trim_end_matches("сек")
        .trim_end_matches('с')
        .trim()
        .replace(',', ".")
        .parse()
        .ok()
        .filter(|number: &f64| number.is_finite())
        .ok_or_else(|| format!("Непонятная перемотка: «{value}»"))?;
    let (sign, direction) = if number < 0.0 {
        ("-", "назад")
    } else {
        ("+", "вперёд")
    };
    let amount = format_seek_seconds(number.abs());
    Ok((
        vec!["position".to_owned(), format!("{amount}{sign}")],
        format!("Перемотка {direction} на {amount} с"),
    ))
}

fn format_seek_seconds(seconds: f64) -> String {
    format!("{seconds:.6}")
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

fn is_explicit_seek_request(text: &str) -> bool {
    let (verb, _) = request_parts(text);
    matches!(
        verb.trim_end_matches(':'),
        "перемотай"
            | "перемотайте"
            | "перемотать"
            | "промотай"
            | "промотайте"
            | "промотать"
            | "отмотай"
            | "отмотайте"
            | "отмотать"
            | "мотай"
            | "мотайте"
            | "мотни"
            | "мотните"
    )
}

/// «промотай на 20 секунд» → «+20», «отмотай на минуту» → «-60».
/// Без слова о направлении мотаем вперёд.
pub(crate) fn detect_seek_request(text: &str) -> Option<String> {
    let lower = text.to_lowercase().replace('ё', "е");
    // Точка и запятая внутри числа — десятичные разделители.
    let mut before = None;
    let mut chars = lower.chars().peekable();
    let mut normalized = String::new();
    while let Some(ch) = chars.next() {
        let decimal_mark = before.is_some_and(|c: char| c.is_ascii_digit())
            && match ch {
                '.' => chars.peek().is_some_and(char::is_ascii_digit),
                ',' => chars
                    .clone()
                    .find(|c| !c.is_whitespace())
                    .is_some_and(|c| c.is_ascii_digit()),
                _ => false,
            };
        if decimal_mark && ch == ',' {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
        }
        normalized.push(if decimal_mark {
            '.'
        } else if ch.is_alphanumeric() {
            ch
        } else {
            ' '
        });
        before = Some(ch);
    }
    let words: Vec<&str> = normalized.split_whitespace().collect();
    let has = |stem: &str| words.iter().any(|word| word.starts_with(stem));

    // «трек назад», «предыдущее видео» — это переключение, а не перемотка.
    let object = ["трек", "песн", "видео", "ролик"].iter().any(|s| has(s));
    let other_task = ["найди", "открой", "поищи", "покажи"]
        .iter()
        .any(|s| has(s));
    let seconds_given = has("секунд") || has("сек") || has("минут");
    let parse_number = |word: &str| {
        if matches!(word, "полторы" | "полтора" | "полутора") {
            return Some(1.5);
        }
        word.parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .or_else(|| number_word(word).map(|value| value as f64))
    };
    let big_number = words
        .iter()
        .filter_map(|word| parse_number(word))
        .any(|number| number > 1.0);
    if object && !other_task && !seconds_given && !big_number && words.len() <= 6 {
        if has("предыдущ") || has("прошл") || has("назад") {
            return Some("previous".to_owned());
        }
        if has("следующ") || has("вперед") {
            return Some("next".to_owned());
        }
    }

    let seek_verb = is_explicit_seek_request(text);
    let forward = has("вперед");
    let back_verb = has("верни");
    let backward = has("назад") || has("отмот") || back_verb;
    if forward && backward {
        return None;
    }
    let direction = forward || has("назад");
    let unit = has("секунд") || has("сек") || has("минут");
    // Без глагола перемотки берём только короткое «назад на 10 секунд».
    if !seek_verb && !((direction || back_verb) && unit && words.len() <= 8) {
        return None;
    }

    let mut total = 0.0;
    let mut number = None;
    let mut found = false;
    for word in &words {
        if let Some(value) = parse_number(word) {
            number = Some(number.unwrap_or(0.0) + value);
        } else if word.starts_with("минут") {
            let minutes = number
                .take()
                .or_else(|| matches!(*word, "минута" | "минуту").then_some(1.0))?;
            total += minutes * 60.0;
            found = true;
        } else if word.starts_with("сек") {
            let seconds = number.take().unwrap_or(0.0);
            total += seconds;
            found |= seconds > 0.0;
        }
    }
    let seconds = number.unwrap_or(0.0);
    total += seconds;
    found |= seconds > 0.0;
    if !found {
        if !(seek_verb && direction) {
            return None;
        }
        total = 10.0;
    }
    let sign = if backward { '-' } else { '+' };
    total
        .is_finite()
        .then(|| format!("{sign}{}", format_seek_seconds(total)))
}

/// Числа словами: распознавание речи не всегда пишет цифры.
fn number_word(word: &str) -> Option<u64> {
    Some(match word {
        "одну" | "один" => 1,
        "две" | "два" => 2,
        "три" => 3,
        "четыре" => 4,
        "пять" => 5,
        "шесть" => 6,
        "семь" => 7,
        "восемь" => 8,
        "девять" => 9,
        "десять" => 10,
        "пятнадцать" => 15,
        "двадцать" => 20,
        "тридцать" => 30,
        "сорок" => 40,
        "пятьдесят" => 50,
        "шестьдесят" => 60,
        "девяносто" => 90,
        _ => return None,
    })
}

fn current_track(playerctl: &Path) -> Option<String> {
    let output = Command::new(playerctl)
        .args(["metadata", "title"])
        .output()
        .ok()?;
    let title = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !title.is_empty()).then_some(title)
}

fn media_control(playerctl: &Path, value: &str) -> Result<ActionSummary, String> {
    let (mut args, title) = playerctl_media_args(value)?;
    // Некоторые плееры не понимают сдвиг «20-»: считаем новую позицию сами.
    if let [command, offset] = args.as_mut_slice()
        && command == "position"
        && let Some(seconds) = offset.strip_suffix('-').and_then(|s| s.parse::<f64>().ok())
        && let Ok(output) = Command::new(playerctl).arg("position").output()
        && output.status.success()
        && let Ok(now) = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse::<f64>()
        && now.is_finite()
    {
        *offset = format_seek_seconds((now - seconds).max(0.0));
    }
    let title_before = (args[0] == "previous").then(|| current_track(playerctl));
    let output = Command::new(playerctl)
        .args(&args)
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "playerctl не установлен.".to_owned()
            } else {
                format!("не удалось запустить playerctl: {error}")
            }
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if stderr.contains("no players found") {
            return Err(
                "активный плеер не найден. Запустите воспроизведение в приложении.".to_owned(),
            );
        }
        return Err("playerctl не смог управлять плеером.".to_owned());
    }
    // Многие плееры на первый «previous» лишь начинают трек заново.
    if let Some(before) = title_before {
        std::thread::sleep(std::time::Duration::from_millis(400));
        if before.is_some() && current_track(playerctl) == before {
            let _ = Command::new(playerctl).arg("previous").status();
        }
    }
    Ok(ActionSummary::terminal(title.clone(), title))
}

fn launch(app: &InstalledApp) -> Result<ActionSummary, String> {
    launch_installed_app(app)?;
    Ok(ActionSummary::run_command(
        app.name.clone(),
        Some(app.command.clone()),
    ))
}

fn expand_home_path(raw: &str) -> String {
    if raw == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| raw.to_owned());
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return PathBuf::from(home)
            .join(rest)
            .to_string_lossy()
            .into_owned();
    }
    raw.to_owned()
}

/// Разбивает однозначный составной запрос на отдельные действия, чтобы слабая
/// модель не теряла вторую задачу («открой X и поставь громкость 70»).
fn compound_clauses(text: &str) -> Vec<&str> {
    let separators = [" после этого ", " затем ", " потом ", " также ", " и "];
    let mut parts = vec![text.trim()];
    for separator in separators {
        parts = parts
            .into_iter()
            .flat_map(|part| part.split(separator).map(str::trim))
            .collect();
    }
    parts
}

fn has_back_reference(clause: &str) -> bool {
    clause
        .split(|c: char| !c.is_alphabetic())
        .any(|word| matches!(word.to_lowercase().as_str(), "её" | "ее" | "его" | "их"))
}

fn create_and_open_folder_request(text: &str) -> Option<&str> {
    let parts = compound_clauses(text);
    let [first, second] = parts.as_slice() else {
        return None;
    };
    let (verb, rest) = request_parts(first);
    let (folder, name) = request_parts(rest.trim_end_matches(','));
    let (next_verb, pronoun) = request_parts(second);
    if !matches!(verb.as_str(), "создай" | "создать")
        || !matches!(folder.as_str(), "папку" | "директорию")
        || !matches!(next_verb.as_str(), "открой" | "открыть")
        || !matches!(
            pronoun
                .trim_matches(|c: char| !c.is_alphabetic())
                .to_lowercase()
                .as_str(),
            "её" | "ее"
        )
    {
        return None;
    }
    let name = name.trim_matches(['"', '\'', '«', '»']).trim();
    (!name.is_empty()).then_some(name)
}

fn create_and_open_folder_turn(name: &str, file_manager: &str) -> TurnResult {
    let result = std::env::var_os("HOME")
        .ok_or_else(|| "Не найдена домашняя папка.".to_owned())
        .and_then(|home| {
            create_and_open_folder(Path::new(&home), name, |path| {
                open_folder(path, file_manager)
            })
        });
    match result {
        Ok(summary) => TurnResult {
            reply: format!("Папка «{name}» создана и открыта."),
            tokens_per_second: None,
            actions: vec![summary],
        },
        Err(error) => desktop_turn("open_path", name, "", Err(error)),
    }
}

fn create_and_open_folder(
    home: &Path,
    name: &str,
    open: impl FnOnce(String) -> Result<ActionSummary, String>,
) -> Result<ActionSummary, String> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_))) || name.contains('/') {
        return Err("Укажите имя папки в домашнем каталоге.".to_owned());
    }
    let path = home.join(name);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
        Err(error) => return Err(format!("Не удалось создать папку «{name}»: {error}")),
    }
    open(path.to_string_lossy().into_owned())
}

fn split_compound_request(text: &str) -> Option<Vec<&str>> {
    let parts = compound_clauses(text);
    if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    // «…и открой её» нельзя отрывать от первой части: потеряется, что открыть.
    let refers_back = parts.iter().skip(1).any(|part| has_back_reference(part));
    if refers_back || !parts.iter().all(|part| clause_starts_with_action(part)) {
        return None;
    }
    Some(parts)
}

fn open_verb(verb: &str) -> bool {
    matches!(verb, "открой" | "открыть" | "откройте" | "open")
}

fn clause_starts_with_action(clause: &str) -> bool {
    let lower = clause.trim().to_lowercase();
    let lower = lower
        .trim_start_matches("пожалуйста")
        .trim_start_matches([' ', ',']);
    const VERBS: &[&str] = &[
        "открой",
        "открыть",
        "запусти",
        "запустить",
        "закрой",
        "закрыть",
        "выключи",
        "выключить",
        "поставь",
        "поставить",
        "сделай",
        "сделать",
        "установи",
        "включи",
        "выключи",
        "найди",
        "найти",
        "проверь",
        "зайди",
        "перейди",
        "напиши",
        "отправь",
        "создай",
        "промотай",
        "перемотай",
        "отмотай",
    ];
    VERBS.iter().any(|verb| lower.starts_with(verb))
}

fn normalize_url(raw: &str) -> Result<String, String> {
    let value = raw.trim().trim_matches(['<', '>', '"', '\'']);
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return Err(format!("Некорректный URL: «{raw}»"));
    }
    if value.starts_with("http://") || value.starts_with("https://") {
        return Ok(value.to_owned());
    }
    if value.contains('.') {
        return Ok(format!("https://{value}"));
    }
    Err(format!(
        "Некорректный URL: «{raw}». Укажи полный адрес, например https://example.com"
    ))
}

fn execute_search(
    action: &AgentAction,
    kind: &str,
    label: &str,
    browser: &str,
) -> Result<ActionSummary, String> {
    let query = action
        .query()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Не указан поисковый запрос для {label}"))?;
    let encoded = urlencode(query);
    let url = match kind {
        "search_youtube" => format!("https://www.youtube.com/results?search_query={encoded}"),
        _ => format!("https://www.google.com/search?q={encoded}"),
    };
    desktop::open_url(&url, browser)?;
    Ok(ActionSummary::search(
        kind,
        format!("{label}: {query}"),
        url,
    ))
}

fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Источники записи PulseAudio/PipeWire; мониторы вывода не являются
/// микрофонами и в список не попадают.
pub fn list_microphones() -> Vec<String> {
    let output = match Command::new("pactl")
        .args(["list", "sources", "short"])
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            tracing::warn!(error = %error, "не удалось получить список микрофонов");
            return Vec::new();
        }
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|name| !name.ends_with(".monitor"))
        .map(str::to_owned)
        .collect()
}

fn initial_status(settings: &Settings) -> LlmStatus {
    if settings.local.disabled {
        return LlmStatus::Disabled;
    }
    let model_path = settings.local.model_path.trim();
    if model_path.is_empty() {
        LlmStatus::NotConfigured { detail: None }
    } else if !Path::new(model_path).is_file() {
        LlmStatus::ModelMissing {
            path: model_path.to_owned(),
        }
    } else {
        LlmStatus::Starting
    }
}

#[derive(Debug, Clone)]
enum LlmStatus {
    Disabled,
    NotConfigured {
        detail: Option<String>,
    },
    ModelMissing {
        path: String,
    },
    Installing {
        downloaded: u64,
        total: Option<u64>,
    },
    Starting,
    Ready {
        base_url: String,
        tokens_per_second: Option<f64>,
    },
    Error(String),
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let value = bytes as f64;
    if value >= GB {
        format!("{:.1} ГБ", value / GB)
    } else if value >= MB {
        format!("{:.0} МБ", value / MB)
    } else if value >= KB {
        format!("{:.0} КБ", value / KB)
    } else {
        format!("{bytes} Б")
    }
}

impl LlmStatus {
    fn check_ready(&mut self, check: impl FnOnce() -> Result<(), String>) {
        if matches!(self, Self::Ready { .. })
            && let Err(message) = check()
        {
            tracing::error!(error = %message, "llama-server exited unexpectedly");
            *self = Self::Error(message);
        }
    }

    fn view(&self) -> LlmStatusView {
        match self {
            Self::Disabled => LlmStatusView {
                kind: "disabled".into(),
                message: "Локальный ИИ выключен".into(),
                detail: None,
                tokens_per_second: None,
            },
            Self::NotConfigured { detail } => LlmStatusView {
                kind: "not_configured".to_owned(),
                message: "Модель не установлена".to_owned(),
                detail: detail.clone(),
                tokens_per_second: None,
            },
            Self::ModelMissing { path } => LlmStatusView {
                kind: "model_missing".to_owned(),
                message: "Файл модели не найден".to_owned(),
                detail: Some(path.clone()),
                tokens_per_second: None,
            },
            Self::Installing { downloaded, total } => {
                let detail = match total {
                    Some(total) if *total > 0 => format!(
                        "{} из {} ({}%)",
                        format_bytes(*downloaded),
                        format_bytes(*total),
                        (*downloaded as f64 / *total as f64 * 100.0)
                            .min(100.0)
                            .round() as u64
                    ),
                    _ if *downloaded == 0 => "Подготовка загрузки…".to_owned(),
                    _ => format!("Скачано {}", format_bytes(*downloaded)),
                };
                LlmStatusView {
                    kind: "installing".to_owned(),
                    message: "Установка модели".to_owned(),
                    detail: Some(detail),
                    tokens_per_second: None,
                }
            }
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

#[derive(Debug, Serialize)]
pub struct SttModelStatusView {
    pub path: String,
    pub installed: bool,
    pub installing: bool,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct VoiceListenResult {
    pub cancelled: bool,
    pub text: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_do_not_enter_the_direct_close_route() {
        assert_eq!(detect_close_app_request("Как закрыть Firefox?"), None);
        assert_eq!(
            detect_close_app_request("Пожалуйста, закрой Firefox.").as_deref(),
            Some("Firefox")
        );
        let options = vec!["Firefox".to_owned()];
        assert_eq!(resolve_clarification_choice("2+2=?", &options), None);
        assert_eq!(
            resolve_clarification_choice("да", &options).as_deref(),
            Some("Firefox")
        );
    }

    #[test]
    fn generic_close_requests_resolve_to_configured_default_apps() {
        let apps = [
            InstalledApp {
                name: "Firefox".to_owned(),
                aliases: Vec::new(),
                command: "firefox".to_owned(),
                description: None,
                keywords: Vec::new(),
                exec: vec!["firefox".to_owned()],
                desktop_file: PathBuf::from("firefox.desktop"),
            },
            InstalledApp {
                name: "Dolphin".to_owned(),
                aliases: Vec::new(),
                command: "dolphin".to_owned(),
                description: None,
                keywords: Vec::new(),
                exec: vec!["dolphin".to_owned()],
                desktop_file: PathBuf::from("org.kde.dolphin.desktop"),
            },
            InstalledApp {
                name: "Konsole".to_owned(),
                aliases: Vec::new(),
                command: "konsole".to_owned(),
                description: None,
                keywords: Vec::new(),
                exec: vec!["konsole".to_owned()],
                desktop_file: PathBuf::from("org.kde.konsole.desktop"),
            },
        ];
        let settings = Settings {
            browser: "firefox".to_owned(),
            file_manager: "dolphin".to_owned(),
            terminal: "konsole".to_owned(),
            ..Settings::default()
        };

        for (request, expected) in [
            ("браузер", "Firefox"),
            ("проводник", "Dolphin"),
            ("файлы", "Dolphin"),
            ("терминал", "Konsole"),
        ] {
            assert_eq!(
                default_close_target(request, &settings, &apps)
                    .flatten()
                    .as_deref(),
                Some(expected),
                "request: {request}"
            );
        }
        for (request, alias) in [
            ("закрой браузер", "браузер"),
            ("закрой проводник", "проводник"),
            ("закрой файлы", "файлы"),
            ("закрой терминал", "терминал"),
        ] {
            let query = detect_close_app_request(request).expect("direct close request");
            assert_eq!(
                default_close_target(&query, &settings, &apps)
                    .flatten()
                    .as_deref(),
                default_close_target(alias, &settings, &apps)
                    .flatten()
                    .as_deref(),
                "request: {request}"
            );
        }
        assert!(default_close_target("Firefox", &settings, &apps).is_none());
    }

    #[test]
    fn generic_close_requests_ask_when_default_app_cannot_be_resolved() {
        let settings = Settings::default();
        assert_eq!(default_close_target("браузер", &settings, &[]), Some(None));
        assert_eq!(
            default_close_target("проводник", &settings, &[]),
            Some(None)
        );
    }

    #[test]
    fn compound_folder_request_opens_the_created_path() {
        let text = "Создай папку Test и открой её.";
        assert!(split_compound_request(text).is_none());
        let name = create_and_open_folder_request(text).unwrap();
        assert_eq!(name, "Test");
        let home = crate::tests::scratch_dir();
        let expected = home.join("Test");
        let summary = create_and_open_folder(&home, name, |path| {
            assert_eq!(Path::new(&path), expected);
            assert!(Path::new(&path).is_dir());
            Ok(ActionSummary::open_path(path))
        })
        .unwrap();
        assert_eq!(summary.title, expected.to_string_lossy());
        assert!(create_and_open_folder(&home, "../other", |_| panic!("unexpected open")).is_err());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn decimal_seek_values_are_converted_before_calling_playerctl() {
        for text in ["Перемотай на 1,5 минуты", "Перемотай на 1.5 минуты."]
        {
            let value = detect_seek_request(text).unwrap();
            assert_eq!(value, "+90");
            assert_eq!(playerctl_media_args(&value).unwrap().0, ["position", "90+"]);
        }
        let value = detect_seek_request("Отмотай назад на 0,5 минуты и 1.5 секунды.").unwrap();
        assert_eq!(
            playerctl_media_args(&value).unwrap().0,
            ["position", "31.5-"]
        );
        assert_eq!(
            playerctl_media_args("+1,25").unwrap().0,
            ["position", "1.25+"]
        );
    }

    #[tokio::test]
    async fn seek_messages_call_playerctl_even_after_a_clarifying_question() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::tests::scratch_dir();
        let executable = dir.join("playerctl");
        let log = dir.join("playerctl.calls");
        fs::write(
            &executable,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.calls"
if [ "$#" -eq 1 ] && [ "$1" = position ]; then
    printf '%s\n' 125.75
fi
"#,
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

        // Модель не запущена. Если запрос попадёт в неё, send_message вернёт ошибку.
        let mut state =
            AppState::with_settings(Settings::default(), None, Ok(dir.join("scenarios.json")));
        state.playerctl = executable;
        let cases = [
            ("Перемотай на 1,5 минуты", false, "position 90+\n"),
            ("Перемотай на 1.5 минуты.", false, "position 90+\n"),
            ("Перемотай на полторы минуты", true, "position 90+\n"),
            ("Перемотай на 90 секунд", true, "position 90+\n"),
            (
                "Перемотай на девяносто секунд вперёд",
                true,
                "position 90+\n",
            ),
            (
                "Пожалуйста, перемотай на 1, 5 минуты",
                true,
                "position 90+\n",
            ),
            (
                "Перемотай назад на полторы минуты",
                true,
                "position\nposition 35.75\n",
            ),
            ("Отмотай на 200 секунд", false, "position\nposition 0\n"),
        ];
        for (text, voice, expected) in cases {
            *state.pending_clarification.lock().unwrap() = Some(PendingClarification {
                history: vec![
                    ChatMessage::user("Открой"),
                    ChatMessage::assistant("Что открыть?"),
                ],
                close_options: None,
            });
            fs::write(&log, "").unwrap();
            let result = state.send_message(text, voice, |_| {}).await.unwrap();
            assert!(result.actions[0].ok, "{text}: {}", result.reply);
            assert_eq!(fs::read_to_string(&log).unwrap(), expected, "{text}");
        }

        fs::write(&log, "").unwrap();
        let result = state
            .send_message("Перемотай на 90 секунд назад и вперёд", false, |_| {})
            .await
            .unwrap();
        assert!(asks_for_clarification(&result));
        assert!(
            state
                .send_message("Как перемотать на 90 секунд?", false, |_| {})
                .await
                .is_err()
        );
        assert_eq!(fs::read_to_string(&log).unwrap(), "");

        assert!(media_control(&state.playerctl, "pause").unwrap().ok);
        assert_eq!(fs::read_to_string(&log).unwrap(), "pause\n");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn seek_reports_playerctl_failure_without_using_the_model() {
        let dir = crate::tests::scratch_dir();
        let mut state =
            AppState::with_settings(Settings::default(), None, Ok(dir.join("scenarios.json")));
        state.playerctl = dir.join("missing-playerctl");
        let result = state
            .send_message("Перемотай на 90 секунд", false, |_| {})
            .await
            .unwrap();
        assert!(!result.actions[0].ok);
        assert!(result.reply.contains("playerctl не установлен"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn typed_button_text_and_voice_bypass_chat_lock_with_model_disabled() {
        let dir = crate::tests::scratch_dir();
        let path = dir.join("scenarios.json");
        let mut settings = Settings::default();
        settings.local.disabled = true;
        let state = AppState::with_settings(settings, None, Ok(path.clone()));
        let book: builder::Book = serde_json::from_value(serde_json::json!({
            "version":1,"projects":{},"commands":[{
                "id":"a","name":"Повторить","root":1,"phrases":["скажи {WORD}"],
                "inputs":[{"name":"WORD","kind":"text","label":"Слово"}],
                "outputs":{"reply":"2.text"},
                "blocks":[
                    {"id":1,"action":"trigger","text":"","x":0,"y":0},
                    {"id":2,"action":"format","text":"","x":0,"y":90,"fields":{
                        "text":{"source":"literal","value":"Вы сказали {}"},
                        "value":{"source":"input","value":"WORD"}
                    }}
                ],"connections":[{"from":1,"to":2}]
            }]
        }))
        .unwrap();
        builder::save(&path, &book).unwrap();
        let _busy = state.message_turn.lock().await;
        let hits = book.matches("скажи Мой Проект").unwrap();
        let manual = state
            .engine
            .start(book, hits, state.command_settings())
            .await
            .unwrap();
        assert!(manual.contains("Вы сказали Мой Проект"));
        for voice in [false, true] {
            let turn = state.send_message("скажи Мой Проект", voice, |_| {});
            let result = tokio::time::timeout(Duration::from_secs(2), turn)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(manual, result.reply);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    fn install_test_scenario(state: &AppState, actions: &[&str]) {
        use crate::scenarios::{Block, Connection};

        let blocks = std::iter::once("Сценарий проверки")
            .chain(actions.iter().copied())
            .enumerate()
            .map(|(index, text)| Block {
                id: index as u32,
                text: text.to_owned(),
                x: index as f64 * 24.0,
                y: 24.0,
            })
            .collect();
        state
            .save_scenario(Scenario {
                trigger_block_ids: vec![0],
                names: Default::default(),
                blocks,
                connections: (0..actions.len() as u32)
                    .map(|from| Connection { from, to: from + 1 })
                    .collect(),
            })
            .unwrap();
    }

    fn scenario_state(dir: &Path) -> AppState {
        use std::os::unix::fs::PermissionsExt;

        let mut state =
            AppState::with_settings(Settings::default(), None, Ok(dir.join("scenarios.json")));
        state.playerctl = dir.join("playerctl");
        fs::write(
            &state.playerctl,
            r#"#!/bin/sh
printf '%s\n' "$*" >> "$0.calls"
[ "$*" != 'position 13+' ]
"#,
        )
        .unwrap();
        fs::set_permissions(&state.playerctl, fs::Permissions::from_mode(0o700)).unwrap();
        state
    }

    #[tokio::test]
    async fn runs_saved_steps_for_text_and_voice_and_stops_on_error() {
        for voice in [false, true] {
            let dir = crate::tests::scratch_dir();
            let state = scenario_state(&dir);
            install_test_scenario(
                &state,
                &[
                    "Перемотай на 5 секунд",
                    "Перемотай на 7 секунд",
                    "Перемотай на 13 секунд",
                    "Перемотай на 2 секунды",
                ],
            );
            let mut scenario = state.list_scenarios().unwrap();
            scenario.connections[1].from = 0;
            state.save_scenario(scenario).unwrap();
            let result = state
                .send_message("СЦЕНАРИЙ  проверки.", voice, |_| {})
                .await
                .unwrap();
            assert!(result.reply.contains("Не удалось выполнить"));
            assert_eq!(
                result
                    .actions
                    .iter()
                    .map(|action| action.ok)
                    .collect::<Vec<_>>(),
                [true, true, false]
            );
            assert_eq!(
                fs::read_to_string(dir.join("playerctl.calls")).unwrap(),
                "position 5+\nposition 7+\nposition 13+\n"
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn runs_a_shared_action_once_after_both_branches_with_trigger_created_last() {
        use crate::scenarios::Connection;

        let dir = crate::tests::scratch_dir();
        let state = scenario_state(&dir);
        install_test_scenario(
            &state,
            &[
                "Перемотай на 5 секунд",
                "Перемотай на 7 секунд",
                "Перемотай на 2 секунды",
            ],
        );
        let mut scenario = state.list_scenarios().unwrap();
        scenario.blocks.rotate_left(1);
        scenario.connections = [(0, 2), (0, 1), (2, 3), (1, 3)]
            .map(|(from, to)| Connection { from, to })
            .to_vec();
        let mut other_blocks = scenario.blocks[..2].to_vec();
        other_blocks[0].id = 4;
        // This phrase is also the shared action in the first workflow.
        other_blocks[0].text = "Перемотай на 2 секунды".to_owned();
        other_blocks[1].id = 5;
        other_blocks[1].text = "Перемотай на 11 секунд".to_owned();
        scenario.blocks.extend(other_blocks);
        scenario.trigger_block_ids.push(4);
        scenario.connections.push(Connection { from: 4, to: 5 });
        state.save_scenario(scenario).unwrap();

        let result = state
            .send_message("Сценарий проверки", true, |_| {})
            .await
            .unwrap();
        assert_eq!(result.reply, "Сценарий выполнен.");
        assert_eq!(result.actions.len(), 3);
        assert_eq!(
            fs::read_to_string(dir.join("playerctl.calls")).unwrap(),
            "position 7+\nposition 5+\nposition 2+\n",
        );
        fs::write(dir.join("playerctl.calls"), "").unwrap();
        let other = state
            .send_message("Перемотай  на 2 секунды!", false, |_| {})
            .await
            .unwrap();
        assert_eq!(other.reply, "Сценарий выполнен.");
        assert_eq!(other.actions.len(), 1);
        assert_eq!(
            fs::read_to_string(dir.join("playerctl.calls")).unwrap(),
            "position 11+\n",
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn workflow_waits_for_clarification_and_does_not_run_later_steps_early() {
        let dir = crate::tests::scratch_dir();
        let state = scenario_state(&dir);
        install_test_scenario(&state, &["Перемотай", "Перемотай на 7 секунд"]);
        let log = dir.join("playerctl.calls");
        let result = state
            .send_message("Сценарий проверки", false, |_| {})
            .await
            .unwrap();
        assert!(asks_for_clarification(&result));
        assert!(!log.exists());
        let result = state
            .send_message("На 5 секунд", false, |_| {})
            .await
            .unwrap();
        assert!(result.reply.contains("Сценарий выполнен."));
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            "position 5+\nposition 7+\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retains_existing_voice_confirmation_checks_in_scenarios() {
        let dir = crate::tests::scratch_dir();
        let state = scenario_state(&dir);
        install_test_scenario(
            &state,
            &[
                "Создай папку ../недопустимое-имя и открой её",
                "Перемотай на 7 секунд",
            ],
        );
        let log = dir.join("playerctl.calls");
        for cancel in [true, false] {
            let result = state
                .send_message("Сценарий проверки", true, |_| {})
                .await
                .unwrap();
            assert!(result.actions[0].pending_confirmation);
            assert!(!log.exists());
            let result = if cancel {
                state.cancel_voice_terminal().await.unwrap()
            } else {
                state.confirm_voice_terminal().await.unwrap()
            };
            assert!(result.reply.contains(if cancel {
                "отменён"
            } else {
                "Не удалось выполнить"
            }));
            assert!(!log.exists());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    // Serve llama-server's streaming and token-count endpoints without a model file.
    async fn stub_model(
        state: &mut AppState,
        turns: Vec<(&'static str, serde_json::Value)>,
    ) -> tokio::task::JoinHandle<()> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        state.command_test_config = Some((
            format!("http://{}/v1", listener.local_addr().unwrap()),
            Settings {
                browser: "true".to_owned(),
                file_manager: "/bin/true".to_owned(),
                ..Settings::default()
            },
        ));
        tokio::spawn(async move {
            for (expected, answer) in turns {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("POST /v1/chat/completions "));
                let mut length = 0;
                loop {
                    line.clear();
                    assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let users = request["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|message| message["role"] == "user")
                    .map(|message| message["content"].as_str().unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(users, [expected]);

                let delta =
                    serde_json::json!({"choices":[{"delta":{"content":answer.to_string()}}]});
                let body = format!("data: {delta}\n\ndata: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();

                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request_line = String::new();
                let mut reader = BufReader::new(&mut stream);
                reader.read_line(&mut request_line).await.unwrap();
                assert!(request_line.starts_with("POST /tokenize "));
                while request_line != "\r\n" {
                    request_line.clear();
                    assert_ne!(reader.read_line(&mut request_line).await.unwrap(), 0);
                }
                let response =
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        })
    }

    #[tokio::test]
    async fn natural_language_actions_use_the_same_model_and_executors_as_chat() {
        use serde_json::json;

        let dir = crate::tests::scratch_dir();
        let mut state = scenario_state(&dir);
        let commands = ["ютуб про еду", "открыть домашнюю папку"];
        let model_turns = [
            (
                commands[0],
                json!({"action":"search_youtube","query":"еда"}),
            ),
            (commands[1], json!({"action":"open","target":"домашняя"})),
        ];
        let turns = model_turns.iter().cycle().take(4).cloned().collect();
        let model = stub_model(&mut state, turns).await;
        install_test_scenario(&state, &commands);
        let mut graph = state.list_scenarios().unwrap();
        graph.blocks[0].text = "Вкусный режим".to_owned();
        state.save_scenario(graph).unwrap();

        let mut chat_actions = Vec::new();
        for command in commands {
            let result = state.send_message(command, false, |_| {}).await.unwrap();
            chat_actions.extend(result.actions);
        }
        let scenario = state
            .send_message("ВКУСНЫЙ режим!", true, |_| {})
            .await
            .unwrap();
        assert_eq!(scenario.reply, "Сценарий выполнен.");
        assert_eq!(chat_actions.len(), 2);
        assert!(chat_actions.iter().all(|action| action.ok));
        assert_eq!(chat_actions[0].type_, "search_youtube");
        assert_eq!(chat_actions[1].type_, "open_path");
        assert_eq!(
            serde_json::to_value(scenario.actions).unwrap(),
            json!(chat_actions)
        );
        model.await.unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn allows_compound_action_text_through_the_shared_command_pipeline() {
        let dir = crate::tests::scratch_dir();
        let state = scenario_state(&dir);
        install_test_scenario(&state, &["Перемотай на 5 секунд и перемотай на 7 секунд"]);
        let result = state
            .send_message("Сценарий проверки", false, |_| {})
            .await
            .unwrap();
        assert_eq!(result.reply, "Сценарий выполнен.");
        assert_eq!(
            fs::read_to_string(dir.join("playerctl.calls")).unwrap(),
            "position 5+\nposition 7+\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn continues_with_the_next_step_after_a_successful_confirmation() {
        use serde_json::json;

        let dir = crate::tests::scratch_dir();
        let mut state = scenario_state(&dir);
        let command = "Запусти команду true";
        install_test_scenario(&state, &[command, "Перемотай на 7 секунд"]);
        let model = stub_model(
            &mut state,
            vec![(command, json!({"action":"terminal","command":"true"}))],
        )
        .await;

        let waiting = state
            .send_message("Сценарий проверки", true, |_| {})
            .await
            .unwrap();
        assert_eq!(waiting.actions.len(), 1);
        assert!(waiting.actions[0].pending_confirmation);
        let log = dir.join("playerctl.calls");
        assert!(!log.exists());
        let result = state.confirm_voice_terminal().await.unwrap();
        assert_eq!(result.actions.len(), 2);
        assert!(result.actions.iter().all(|action| action.ok));
        assert_eq!(result.reply, "Сценарий выполнен.");
        assert_eq!(fs::read_to_string(log).unwrap(), "position 7+\n");
        assert!(state.confirm_voice_terminal().await.is_err());
        model.await.unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn status_view_changes_after_the_running_server_exits() {
        let mut status = LlmStatus::Ready {
            base_url: "stub".to_owned(),
            tokens_per_second: Some(12.0),
        };
        status.check_ready(|| Ok(()));
        assert_eq!(status.view().kind, "ready");
        status.check_ready(|| Err("процесс завершился с кодом 1".to_owned()));
        assert_eq!(status.view().kind, "error");
        assert!(status.view().detail.unwrap().contains("кодом 1"));
        assert_eq!(status.view().tokens_per_second, None);
        status.check_ready(|| panic!("exited process must not be checked again"));
    }

    #[test]
    fn encodes_and_normalizes_urls() {
        assert_eq!(urlencode("a b"), "a%20b");
        assert_eq!(
            normalize_url("pinterest.com").unwrap(),
            "https://pinterest.com"
        );
    }

    #[test]
    fn site_table_knows_pinterest() {
        assert!(SITES.iter().any(|(name, _)| *name == "пинтерест"));
    }

    #[test]
    fn tolerates_typos() {
        assert!(is_typo("пинтрест", "пинтерест"));
        assert!(is_typo("телеграмм", "телеграм"));
        assert!(!is_typo("вк", "ок"));
    }

    #[test]
    fn builds_volume_arguments() {
        assert_eq!(pactl_volume_args("30").unwrap()[1], "30%");
        assert_eq!(pactl_volume_args("-10").unwrap()[1], "-10%");
        assert!(pactl_volume_args("mute").is_err());
    }

    #[test]
    fn understands_seek_requests() {
        let seek = |text| detect_seek_request(text);
        assert_eq!(seek("промотай трек на 20 секунд").as_deref(), Some("+20"));
        assert_eq!(
            seek("Промотай трек на 20 секунд вперёд.").as_deref(),
            Some("+20")
        );
        assert_eq!(seek("назад на 10 секунд").as_deref(), Some("-10"));
        assert_eq!(seek("отмотай на минуту").as_deref(), Some("-60"));
        assert_eq!(seek("перемотай на двадцать пять").as_deref(), Some("+25"));
        assert_eq!(
            seek("верни трек на 20 секунд назад").as_deref(),
            Some("-20")
        );
        assert_eq!(seek("перемотай назад").as_deref(), Some("-10"));
        assert_eq!(seek("следующий трек").as_deref(), Some("next"));
        assert_eq!(seek("промотай трек назад").as_deref(), Some("previous"));
        assert_eq!(seek("включи предыдущее видео").as_deref(), Some("previous"));
        assert_eq!(seek("найди прошлое видео"), None);
    }

    #[test]
    fn understands_folder_requests() {
        assert_eq!(folder_name("папку Проекты"), ("проекты".to_owned(), true));
        assert!(split_compound_request("найди папку загрузки и открой мне её").is_none());
    }
}
