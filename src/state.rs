use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::Emitter;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use zoky_app::audio::{AudioServer, provision_audio_server, start_audio_server};
use zoky_app::apps::{
    InstalledApp, find_exact_app, find_matching_apps_with_confidence,
    launch_installed_app, list_installed_apps,
};
use zoky_app::brain::{ActionSummary, AgentAction};
use zoky_app::config::Settings;
use zoky_app::core::ChatMessage;
use zoky_app::stt::transcribe;
use zoky_app::voice::{CancelToken, RecordOutcome, record_phrase};
use zoky_app::{Brain, LOCAL_MODEL_ID, LlamaServer, LlmClient, TurnResult};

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

pub struct AppState {
    settings: RwLock<Settings>,
    settings_error: Mutex<Option<String>>,
    status: Mutex<LlmStatus>,
    server: Mutex<Option<LlamaServer>>,
    lifecycle: AsyncMutex<()>,
    pending_clarification: Mutex<Option<PendingClarification>>,
    install_running: AtomicBool,
    install_cancel: AtomicBool,
    install_cancel_notify: Notify,
    stt_install_running: AtomicBool,
    stt_install_cancel: AtomicBool,
    stt_install_cancel_notify: Notify,
    stt_install_state: Mutex<SttInstallState>,
    stt_server: AsyncMutex<Option<AudioServer>>,
    voice_cancel: Mutex<Option<Arc<CancelToken>>>,
    pending_terminal: Mutex<Option<String>>,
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
        let status = initial_status(&settings);

        Self {
            settings: RwLock::new(settings),
            settings_error: Mutex::new(settings_error),
            status: Mutex::new(status),
            server: Mutex::new(None),
            lifecycle: AsyncMutex::new(()),
            pending_clarification: Mutex::new(None),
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
        self.stop_server_now();
        let settings = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone();

        let model_path = settings.local.model_path.trim();
        if model_path.is_empty() {
            self.set_status(LlmStatus::NotConfigured { detail: None });
            return;
        }
        if !Path::new(model_path).is_file() {
            self.set_status(LlmStatus::ModelMissing {
                path: model_path.to_owned(),
            });
            return;
        }

        self.set_status(LlmStatus::Starting);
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
        *self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;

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
            tauri::async_runtime::spawn(async move { state_for_server.ensure_audio_server().await });

        let level_app = app.clone();
        let record_token = Arc::clone(&token);
        let record = record_phrase(
            settings.microphone.trim(),
            &record_token,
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

    /// Микрофон выключен или экран закрыт: запись и ожидание STT прекращаются.
    pub fn cancel_voice(&self) {
        let token = self
            .voice_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(token) = token {
            token.cancel();
        }
        *self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    /// Выполняет голосовую команду терминала только после нажатия кнопки.
    pub async fn confirm_voice_terminal(&self) -> Result<TurnResult, String> {
        let command = self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .ok_or_else(|| "Нет команды терминала для подтверждения".to_owned())?;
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

    pub fn cancel_voice_terminal(&self) {
        *self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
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
        *self
            .pending_terminal
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;

        let previous = self
            .pending_clarification
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();

        let result = if let Some(pending) = previous.as_ref() {
            if let Some(options) = pending.close_options.as_ref() {
                // Уточнение по закрытию приложения разрешаем сразу, без модели:
                // пользователь мог ответить названием, «первое» или «да».
                let query = resolve_clarification_choice(text, options);
                let apps = list_installed_apps();
                Ok(self.close_request_result(&query, text, &apps, pending.history.clone()))
            } else {
                // Ответ на уточнение: в модель уходит короткий фрагмент диалога.
                self.send_message_single(text, &pending.history, voice, &mut on_text)
                    .await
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
                match self
                    .send_message_single(&part, &[], voice, &mut on_text)
                    .await
                {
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
            self.send_message_single(text, &[], voice, &mut on_text)
                .await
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
                history.push(ChatMessage::user(text));
                history.push(ChatMessage::assistant(result.reply.trim().to_owned()));
                if history.len() > MAX_CLARIFICATION_MESSAGES {
                    history = history[history.len() - MAX_CLARIFICATION_MESSAGES..].to_vec();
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

        let base_url = self.ready_base_url()?;
        let client =
            LlmClient::new(&base_url, LOCAL_MODEL_ID).map_err(|error| error.to_string())?;
        let brain = Brain::new(client);

        let apps = list_installed_apps();
        // Читаем при каждом запросе: настройка действует сразу после сохранения.
        let file_manager = Settings::load()
            .map(|settings| settings.file_manager.trim().to_owned())
            .unwrap_or_default();

        // Закрытие приложения — однозначный сценарий: ищем по названию,
        // при неоднозначности переспрашиваем, затем завершаем найденные процессы.
        if history.is_empty()
            && let Some(query) = detect_close_app_request(text)
        {
            return Ok(self.close_request_result(&query, text, &apps, Vec::new()));
        }

        // Перемотку разбирает код: маленькая модель путает знак и «next».
        if history.is_empty()
            && let Some(value) = detect_seek_request(text)
        {
            return Ok(match media_control(&value) {
                Ok(summary) => TurnResult {
                    reply: format!("{}.", summary.title),
                    tokens_per_second: None,
                    actions: vec![summary],
                },
                Err(error) => TurnResult {
                    reply: format!("Не получилось: {error}"),
                    tokens_per_second: None,
                    actions: vec![ActionSummary::failed("media", value, error)],
                },
            });
        }

        let context = (!history.is_empty())
            .then_some("Пользователь отвечает на твой вопрос. Выполни исходный запрос.");

        let mut execute_action = |action: &AgentAction| -> Result<ActionSummary, String> {
            match action.normalized_kind().as_str() {
                "open" => execute_open(action, &apps, &file_manager),
                "time" => current_time(),
                "volume" => set_volume(action),
                "media" => set_media(action),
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
                            Some(command.to_owned());
                        Ok(ActionSummary::pending_terminal(
                            command.to_owned(),
                            "Ожидает подтверждения",
                        ))
                    } else {
                        execute_terminal(action)
                    }
                }
                "close_app" => execute_close_app(action, &apps),
                "search_google" => execute_search(action, "search_google", "Google"),
                "search_youtube" => execute_search(action, "search_youtube", "YouTube"),
                other => Err(format!("Неизвестное действие: {other}")),
            }
        };

        let result = brain
            .handle(text, history, context, &mut execute_action, on_text)
            .await
            .map_err(|error| error.to_string())?;

        self.set_status(LlmStatus::Ready {
            base_url,
            tokens_per_second: result.tokens_per_second,
        });
        Ok(result)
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
        let stt_changed = self
            .settings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .stt_model_path
            != settings.stt_model_path;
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
        if stt_changed {
            self.stop_voice_server().await;
        }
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

fn asks_for_clarification(result: &TurnResult) -> bool {
    result.actions.iter().any(|action| action.type_ == "ask")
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

fn resolve_clarification_choice(answer: &str, options: &[String]) -> String {
    let lower = answer.trim().to_lowercase();
    if options.len() == 1
        && matches!(
            lower.trim_matches(|c: char| !c.is_alphanumeric()),
            "да" | "ага" | "yes" | "ок" | "окей"
        )
    {
        return options[0].clone();
    }
    let ordinals: &[(&[&str], usize)] = &[
        (&["перв", "1"], 0),
        (&["втор", "2"], 1),
        (&["трет", "3"], 2),
        (&["четверт", "4"], 3),
    ];
    for (prefixes, index) in ordinals {
        if prefixes.iter().any(|prefix| lower.contains(prefix))
            && let Some(option) = options.get(*index)
        {
            return option.clone();
        }
    }
    answer.trim().to_owned()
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

        let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        let comm = process_normalize(comm.trim());
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| path.file_name().map(|name| name.to_owned()))
            .map(|name| process_normalize(&name.to_string_lossy()))
            .unwrap_or_default();
        let cmdline = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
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
    if !CLOSE_VERBS.iter().any(|verb| lower.contains(verb)) {
        return None;
    }
    let target = extract_close_target(text)?;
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
    if head.to_lowercase() == word.to_lowercase() {
        Some(&value[end..])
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
const SITES: &[(&str, &str)] = &[
    ("пинтерест", "pinterest.com"),
    ("pinterest", "pinterest.com"),
    ("ютуб", "youtube.com"),
    ("youtube", "youtube.com"),
    ("вк", "vk.com"),
    ("телеграм", "web.telegram.org"),
    ("дискорд", "discord.com/app"),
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
fn execute_open(
    action: &AgentAction,
    apps: &[InstalledApp],
    file_manager: &str,
) -> Result<ActionSummary, String> {
    let target = action
        .target()
        .map(|value| value.trim().trim_matches(['"', '«', '»', '.', '!', '?']))
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Не указано, что открыть.".to_owned())?;

    if target.starts_with('/') || target.starts_with('~') {
        let path = expand_home_path(target);
        if !Path::new(&path).exists() {
            return Err(format!("Путь «{path}» не существует."));
        }
        open_in_browser(&path)?;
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
    if exact_site.is_none() || matches!(lower.as_str(), "телеграм" | "дискорд") {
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
        open_in_browser(&url)?;
        return Ok(ActionSummary::open_url(url));
    }

    let url = format!("https://www.google.com/search?q={}", urlencode(target));
    open_in_browser(&url)?;
    Ok(ActionSummary::search(
        "search_google",
        format!("Google: {target}"),
        url,
    ))
}

/// Открывает папку в выбранном файловом менеджере или в системном.
fn open_folder(path: String, file_manager: &str) -> Result<ActionSummary, String> {
    if file_manager.is_empty() {
        open_in_browser(&path)?;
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
        "файлы" | "проводник" | "домашняя" | "домашнюю" | "домой" => return Some(home),
        "файлы домашнем разделе" | "домашний раздел" => return Some(home),
        "загрузки" => "DOWNLOAD",
        "документы" => "DOCUMENTS",
        "музыка" | "музыку" => "MUSIC",
        "видео" => "VIDEOS",
        "картинки" | "изображения" => "PICTURES",
        "рабочий стол" => "DESKTOP",
        "" => return Some(home),
        _ => return search.then(|| search_folder(Path::new(&home), name, 3)).flatten(),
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
fn pactl_volume_args(value: &str) -> Result<[String; 2], String> {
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
    if value.contains("предыдущ") || value.contains("прошл") || value.contains("previous") {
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
            return Ok((vec!["play".to_owned()], "Продолжаю воспроизведение".to_owned()));
        }
        "next" => {
            return Ok((vec!["next".to_owned()], "Следующий трек".to_owned()));
        }
        "previous" => {
            return Ok((vec!["previous".to_owned()], "Предыдущий трек".to_owned()));
        }
        _ => {}
    }
    let number: i64 = value
        .trim_end_matches("секунд")
        .trim_end_matches("сек")
        .trim_end_matches('с')
        .trim()
        .parse()
        .map_err(|_| format!("Непонятная перемотка: «{value}»"))?;
    let (amount, sign, direction) = if number < 0 {
        (number.unsigned_abs(), "-", "назад")
    } else {
        (number.unsigned_abs(), "+", "вперёд")
    };
    Ok((
        vec!["position".to_owned(), format!("{amount}{sign}")],
        format!("Перемотка {direction} на {amount} с"),
    ))
}

/// «промотай на 20 секунд» → «+20», «отмотай на минуту» → «-60».
/// Без слова о направлении мотаем вперёд.
fn detect_seek_request(text: &str) -> Option<String> {
    let lower = text.to_lowercase().replace('ё', "е");
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has = |stem: &str| words.iter().any(|word| word.starts_with(stem));

    // «трек назад», «предыдущее видео» — это переключение, а не перемотка.
    let object = ["трек", "песн", "видео", "ролик"].iter().any(|s| has(s));
    let other_task = ["найди", "открой", "поищи", "покажи"].iter().any(|s| has(s));
    let seconds_given = has("секунд") || has("сек") || has("минут");
    let big_number = words
        .iter()
        .filter_map(|word| word.parse().ok().or_else(|| number_word(word)))
        .any(|number: u64| number > 1);
    if object && !other_task && !seconds_given && !big_number && words.len() <= 6 {
        if has("предыдущ") || has("прошл") || has("назад") {
            return Some("previous".to_owned());
        }
        if has("следующ") || has("вперед") {
            return Some("next".to_owned());
        }
    }

    let seek_verb = ["промот", "перемот", "отмот", "мотни", "мотай"].iter().any(|s| has(s));
    let direction = has("вперед") || has("назад");
    let unit = has("секунд") || has("сек") || has("минут");
    // Без глагола перемотки берём только короткое «назад на 10 секунд».
    let back_verb = has("верни") || has("вернись");
    if !seek_verb && !((direction || back_verb) && unit && words.len() <= 8) {
        return None;
    }

    let mut total = 0u64;
    let mut number = 0u64;
    let mut found = false;
    for word in &words {
        if let Some(value) = word.parse().ok().or_else(|| number_word(word)) {
            number = number.saturating_add(value);
        } else if word.starts_with("минут") {
            total = total.saturating_add(number.max(1).saturating_mul(60));
            number = 0;
            found = true;
        } else if word.starts_with("сек") {
            total = total.saturating_add(number);
            found |= number > 0;
            number = 0;
        }
    }
    total = total.saturating_add(number);
    found |= number > 0;
    if !found {
        if !(seek_verb && direction) {
            return None;
        }
        total = 10;
    }
    let sign = if has("назад") || has("отмот") || back_verb {
        '-'
    } else {
        '+'
    };
    Some(format!("{sign}{total}"))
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

fn current_track() -> Option<String> {
    let output = Command::new("playerctl")
        .args(["metadata", "title"])
        .output()
        .ok()?;
    let title = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !title.is_empty()).then_some(title)
}

fn set_media(action: &AgentAction) -> Result<ActionSummary, String> {
    let value = action.query().ok_or("Не указано действие с плеером.")?;
    media_control(value)
}

fn media_control(value: &str) -> Result<ActionSummary, String> {
    let (mut args, title) = playerctl_media_args(value)?;
    // Некоторые плееры не понимают сдвиг «20-»: считаем новую позицию сами.
    if let [command, offset] = args.as_mut_slice()
        && command == "position"
        && let Some(seconds) = offset.strip_suffix('-').and_then(|s| s.parse::<f64>().ok())
        && let Ok(output) = Command::new("playerctl").arg("position").output()
        && let Ok(now) = String::from_utf8_lossy(&output.stdout).trim().parse::<f64>()
    {
        *offset = format!("{:.0}", (now - seconds).max(0.0));
    }
    let title_before = (args[0] == "previous").then(current_track);
    let output = Command::new("playerctl")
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
            return Err("активный плеер не найден. Запустите воспроизведение в приложении."
                .to_owned());
        }
        return Err("playerctl не смог управлять плеером.".to_owned());
    }
    // Многие плееры на первый «previous» лишь начинают трек заново.
    if let Some(before) = title_before {
        std::thread::sleep(std::time::Duration::from_millis(400));
        if before.is_some() && current_track() == before {
            let _ = Command::new("playerctl").arg("previous").status();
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
fn split_compound_request(text: &str) -> Option<Vec<String>> {
    let separators = [" после этого ", " затем ", " потом ", " также ", " и "];
    let mut parts = vec![text.trim().to_owned()];
    for separator in separators {
        let mut next = Vec::new();
        for part in parts {
            next.extend(part.split(separator).map(|piece| piece.trim().to_owned()));
        }
        parts = next;
    }
    if parts.len() < 2 || parts.iter().any(|part| part.is_empty()) {
        return None;
    }
    // «…и открой её» нельзя отрывать от первой части: потеряется, что открыть.
    let refers_back = parts.iter().skip(1).any(|part| {
        part.split_whitespace()
            .any(|word| matches!(word, "её" | "ее" | "его" | "их"))
    });
    if refers_back || !parts.iter().all(|part| clause_starts_with_action(part)) {
        return None;
    }
    Some(parts)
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

fn execute_search(action: &AgentAction, kind: &str, label: &str) -> Result<ActionSummary, String> {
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
    open_in_browser(&url)?;
    Ok(ActionSummary::search(
        kind,
        format!("{label}: {query}"),
        url,
    ))
}

fn open_in_browser(url: &str) -> Result<(), String> {
    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("не удалось открыть ссылку: {error}"))?;
    Ok(())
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
    fn view(&self) -> LlmStatusView {
        match self {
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
    fn encodes_and_normalizes_urls() {
        assert_eq!(urlencode("a b"), "a%20b");
        assert_eq!(normalize_url("pinterest.com").unwrap(), "https://pinterest.com");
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
        assert_eq!(seek("Промотай трек на 20 секунд вперёд.").as_deref(), Some("+20"));
        assert_eq!(seek("назад на 10 секунд").as_deref(), Some("-10"));
        assert_eq!(seek("отмотай на минуту").as_deref(), Some("-60"));
        assert_eq!(seek("перемотай на двадцать пять").as_deref(), Some("+25"));
        assert_eq!(seek("верни трек на 20 секунд назад").as_deref(), Some("-20"));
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
