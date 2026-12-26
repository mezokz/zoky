use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::json;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use zoky_app::apps::{
    InstalledApp, extract_launch_query, find_exact_app, find_matching_apps_with_confidence,
    launch_installed_app, list_installed_apps,
};
use zoky_app::brain::{ActionSummary, AgentAction};
use zoky_app::config::Settings;
use zoky_app::core::ChatMessage;
use zoky_app::{Brain, LOCAL_MODEL_ID, LlamaServer, LlmClient, TurnResult};

const MAX_AGENT_ITERATIONS: usize = 8;
const TIME_COMMAND: &str = "date '+%H:%M %d.%m.%Y'";
const MAX_CLARIFICATION_MESSAGES: usize = 6;

#[derive(Debug, Clone)]
struct PendingClarification {
    /// Короткий фрагмент диалога: исходный запрос, вопрос ассистента и ответы.
    /// Используется только на следующем ходу и затем очищается.
    history: Vec<ChatMessage>,
    /// Если уточнение связано с закрытием приложения, здесь лежат варианты.
    close_options: Option<Vec<String>>,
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

    pub async fn send_message(&self, text: &str) -> Result<TurnResult, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("Пустое сообщение".to_owned());
        }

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
                self.send_message_single(text, &pending.history).await
            }
        } else if let Some(parts) = split_compound_request(text) {
            let mut combined = TurnResult {
                reply: String::new(),
                tokens_per_second: None,
                actions: Vec::new(),
            };
            let mut outcome: Result<(), String> = Ok(());
            for part in parts {
                match self.send_message_single(&part, &[]).await {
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
                        combined.actions.append(&mut part_result.actions);
                        if asked {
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
            self.send_message_single(text, &[]).await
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
    ) -> Result<TurnResult, String> {
        let text = text.trim();

        let base_url = self.ready_base_url()?;
        let client =
            LlmClient::new(&base_url, LOCAL_MODEL_ID).map_err(|error| error.to_string())?;
        let brain = Brain::new(client);

        let apps = list_installed_apps();

        // Закрытие приложения — однозначный сценарий: ищем по названию,
        // при неоднозначности переспрашиваем, затем завершаем найденные процессы.
        if history.is_empty()
            && let Some(query) = detect_close_app_request(text)
        {
            return Ok(self.close_request_result(&query, text, &apps, Vec::new()));
        }

        // Простые задачи про дату и Новый год решаем через terminal сразу:
        // маленькая модель часто путает арифметику дат, а агенту всё равно
        // нужен точный вывод команды.
        if history.is_empty()
            && let Some(result) = direct_date_calculation_result(text)
        {
            return Ok(result);
        }

        // Если просьба открыть приложение неоднозначна, не запускаем случайное
        // совпадение по описанию, а сразу задаём короткий уточняющий вопрос.
        if history.is_empty()
            && let Some(question) = ambiguous_launch_question(text, &apps)
        {
            return Ok(clarification_turn(question));
        }

        let agent_context = build_agent_context(text, &apps);
        let followup_context = (!history.is_empty()).then_some(
            "Пользователь отвечает на уточняющий вопрос. Используй исходный запрос \
             из истории и выполни задачу.",
        );
        let agent_context = match (followup_context, agent_context) {
            (Some(prefix), Some(context)) => Some(format!("{prefix} {context}")),
            (Some(prefix), None) => Some(prefix.to_owned()),
            (None, context) => context,
        };

        let launch_query = extract_launch_query(text);
        let exact_app = launch_query
            .as_deref()
            .and_then(|query| find_exact_app(query, &apps));

        let mut execute_action = |action: &AgentAction| -> Result<ActionSummary, String> {
            match action.normalized_kind().as_str() {
                "find_apps" => execute_find_apps(action, &apps),
                "terminal" => execute_terminal(action),
                "run_command" => execute_run_command(action, &apps),
                "close_app" => execute_close_app(action, &apps),
                "open_path" => execute_open_path(action),
                "list_apps" => execute_list_apps(&apps),
                "open_url" => execute_open_url(action),
                "search_google" => execute_search(action, "search_google", "Google"),
                "search_youtube" => execute_search(action, "search_youtube", "YouTube"),
                other => Err(format!("Неизвестное действие: {other}")),
            }
        };

        let result = brain
            .handle_iterative(
                text,
                history,
                agent_context.as_deref(),
                &mut execute_action,
                MAX_AGENT_ITERATIONS,
            )
            .await
            .map_err(|error| error.to_string())?;

        // Если модель вообще не вызвала действие, но запрос однозначно распознан
        // (точное имя приложения, поиск, список) — выполняем безопасный fallback.
        let result = if result.actions.is_empty() {
            fallback_result_for_request(text, &apps, exact_app.as_ref()).unwrap_or(result)
        } else {
            result
        };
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

fn build_agent_context(text: &str, apps: &[InstalledApp]) -> Option<String> {
    let lower = text.to_lowercase();
    if let Some((kind, query)) = detect_search_request(&lower) {
        let tool = if kind == "search_youtube" {
            "search_youtube"
        } else {
            "search_google"
        };
        let action = json!({"action": tool, "query": query});
        return Some(format!(
            "Пользователь просит поиск. Сразу выполни действие {action}. \
             Не меняй запрос и не выдумывай результаты."
        ));
    }

    if let Some(query) = detect_weather_request(text) {
        let action = json!({"action": "search_google", "query": query});
        return Some(format!(
            "Пользователь спрашивает погоду. Открой поиск действием {action}. \
             Не говори, что не можешь узнать погоду."
        ));
    }

    if looks_like_time_request(text) {
        let action = json!({"action": "terminal", "command": TIME_COMMAND});
        return Some(format!(
            "Пользователь спрашивает текущее время или дату. Выполни действие {action}. \
             Не отвечай, что не имеешь доступа ко времени."
        ));
    }

    if looks_like_date_calculation_task(&lower) {
        let action = json!({"action": "terminal", "command": "date '+%Y-%m-%d %H:%M %Z'"});
        return Some(format!(
            "Пользователь просит дату или расчёт. Сначала выполни действие {action}. \
             Затем обязательно вычисли точный ответ через terminal (например python3), \
             не считай в уме и не угадывай. Только после этого верни final."
        ));
    }

    if let Some(path) = detect_open_path_request(text) {
        let action = json!({"action": "open_path", "path": path});
        return Some(format!(
            "Пользователь просит открыть путь. Выполни действие {action}."
        ));
    }

    if looks_like_process_request(&lower) {
        let target = extract_process_target(text).unwrap_or_else(|| text.trim().to_owned());
        let quoted = shell_single_quote(&target);
        let diagnostic = json!({
            "action": "terminal",
            "command": format!("pgrep -af {quoted}")
        });
        return Some(format!(
            "Пользователь просит управлять процессом «{target}». Начни с диагностики: \
             выполни действие {diagnostic}. Не объединяй диагностику и остановку. \
             Если процесс найден, следующим действием останови его через terminal \
             (`pkill -f` или `kill PID`). Если это systemd/служба — используй systemctl, \
             не убивай PID 1. Не используй pactl, find_apps и run_command."
        ));
    }

    if let Some(query) = detect_close_app_request(text) {
        let action = json!({"action": "close_app", "query": query});
        return Some(format!(
            "Пользователь просит закрыть приложение («{query}»). Выполни действие {action}. \
             Если приложение неоднозначно — сначала ask. Не убивай процессы вручную через terminal."
        ));
    }

    if looks_like_volume_request(&lower) {
        let command = extract_percentage(text)
            .map(|percent| format!("pactl set-sink-volume @DEFAULT_SINK@ {percent}%"))
            .unwrap_or_else(|| "pactl set-sink-volume @DEFAULT_SINK@ 50%".to_owned());
        let action = json!({"action": "terminal", "command": command});
        return Some(format!(
            "Пользователь просит изменить громкость. Выполни действие {action}. \
             Не используй find_apps и run_command."
        ));
    }

    if looks_like_compound_request(text) {
        return Some(format!(
            "В запросе пользователя несколько задач. Выполни их ВСЕ по порядку \
             и не возвращай final после первой. Исходный запрос: «{text}»."
        ));
    }

    let query = extract_launch_query(text)?;
    let matches = find_matching_apps_with_confidence(&query, apps);
    if apps.is_empty() || matches.iter().any(|item| item.name_match) {
        let action = json!({"action": "find_apps", "query": query});
        return Some(format!(
            "Пользователь просит открыть/запустить приложение («{query}»). \
             Начни с действия {action}. После результата find_apps следующим отдельным \
             действием вызови run_command с точной командой из результата. \
             Не используй kill/pkill и terminal для запуска приложения."
        ));
    }
    Some(format!(
        "Пользователь просит открыть «{query}». Среди установленных приложений \
         точного совпадения нет. Если это сайт или сервис — открой его действием \
         open_url с полным https-адресом. Если адрес неизвестен или это приложение — \
         верни ask с коротким уточняющим вопросом. Не запускай случайное приложение \
         через run_command и terminal."
    ))
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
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

/// При неоднозначном запуске приложения возвращает короткий вопрос пользователю.
/// Точное совпадение или единственное уверенное имя приложения вопрос не вызывает.
fn direct_date_calculation_result(text: &str) -> Option<TurnResult> {
    let lower = text.to_lowercase();
    let is_new_year = lower.contains("новый год")
        || lower.contains("нового года")
        || lower.contains("новым годом")
        || lower.contains("до нг");
    if !is_new_year {
        return None;
    }
    let asks_date = [
        "когда",
        "через сколько",
        "сколько",
        "сравни",
        "дата",
        "дату",
        "дней",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    if !asks_date {
        return None;
    }

    let command = "python3 -c \"import datetime as d; t=d.date.today(); n=d.date(t.year+1,1,1); print(t.strftime('%d.%m.%Y')); print(n.strftime('%d.%m.%Y')); print((n-t).days)\"";
    let action = AgentAction {
        action: "terminal".to_owned(),
        command: Some(command.to_owned()),
        target: None,
        url: None,
        path: None,
        query: None,
        text: None,
    };
    let summary = execute_terminal(&action).ok()?;
    let detail = summary.detail.as_deref().unwrap_or_default();
    let lines = detail
        .trim_start_matches("stdout:\n")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();
    if lines.len() < 3 {
        return None;
    }
    let today = lines[0];
    let new_year = lines[1];
    let days = lines[2];
    let reply = if lower.contains("сравни") || lower.contains("сегодняшн") {
        format!("Сегодня {today}. Новый год — {new_year}, через {days} дн.")
    } else if lower.contains("через сколько") || lower.contains("сколько") {
        format!("До Нового года ({new_year}) осталось {days} дн.")
    } else {
        format!("Новый год — {new_year}, через {days} дн.")
    };
    Some(TurnResult {
        reply,
        tokens_per_second: None,
        actions: vec![summary],
    })
}

fn ambiguous_launch_question(text: &str, apps: &[InstalledApp]) -> Option<String> {
    let query = extract_launch_query(text)?;
    let matches = find_matching_apps_with_confidence(&query, apps);
    if matches.is_empty() || matches.iter().any(|item| item.exact_name) {
        return None;
    }
    if matches.len() == 1 && matches[0].name_match {
        return None;
    }

    let names = matches
        .iter()
        .take(3)
        .map(|item| format!("«{}»", item.app.name))
        .collect::<Vec<_>>();
    if names.len() == 1 {
        Some(format!("Точного совпадения нет. Открыть {}?", names[0]))
    } else {
        Some(format!("Уточните, что открыть: {}?", names.join(" или ")))
    }
}

fn extract_percentage(text: &str) -> Option<u32> {
    let mut digits = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            break;
        }
    }
    let value: u32 = digits.parse().ok()?;
    (value <= 150).then_some(value)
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
    extract_close_target(text)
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

fn execute_run_command(
    action: &AgentAction,
    apps: &[InstalledApp],
) -> Result<ActionSummary, String> {
    let requested = action.command().map(str::trim).unwrap_or_default();
    if requested.is_empty() {
        return Err(
            "Не указана команда приложения. Вызови find_apps и выбери команду из результата."
                .to_owned(),
        );
    }

    // Модель должна передать команду/имя из результата find_apps или list_apps.
    // Разрешаем точное совпадение, а также общий поиск по метаданным, если модель
    // назвала приложение чуть иначе.
    let mut exact = find_exact_app(requested, apps);
    if exact.is_none()
        && let Some(first) = requested.split_whitespace().next()
    {
        // Слабая модель иногда добавляет аргументы к команде приложения
        // («com.discordapp.Discord --version»). Запускаем приложение штатно.
        exact = find_exact_app(first, apps);
    }
    if exact.is_none() && (requested.contains("find_apps") || requested.contains("run_command")) {
        return Err(
            "Не объединяй инструменты в одну команду. Сначала отдельным действием вызови \
             find_apps, затем run_command с точной командой из результата. \
             Для shell-команд используй terminal."
                .to_owned(),
        );
    }
    if exact.is_none() && looks_like_shell_command(requested) {
        return Err(
            "Это shell-команда, а не приложение. run_command запускает только приложения. \
             Для запуска приложения возьми точную команду из find_apps; \
             для shell-операций используй terminal."
                .to_owned(),
        );
    }
    // Если точной команды нет, допускаем только единственное уверенное
    // совпадение по названию. Догадки по описанию не запускаем.
    let app = exact.or_else(|| {
        let matches = find_matching_apps_with_confidence(requested, apps);
        (matches.len() == 1 && matches[0].name_match).then(|| matches[0].app.clone())
    });

    let Some(app) = app else {
        if let Some(hint) = search_hint_for_command(requested) {
            return Err(hint);
        }
        return Err(format!(
            "Приложение «{requested}» не найдено. Если это команда терминала — \
             используй действие terminal. Иначе вызови find_apps с ключевыми словами \
             и используй точную команду из его результата."
        ));
    };

    launch_installed_app(&app)?;
    Ok(ActionSummary::run_command(
        app.name.clone(),
        Some(app.command.clone()),
    ))
}

/// Ищет установленные приложения по произвольному запросу модели.
fn execute_find_apps(action: &AgentAction, apps: &[InstalledApp]) -> Result<ActionSummary, String> {
    let query = action
        .query()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Не указан запрос для поиска приложений.".to_owned())?;
    if looks_like_filesystem_path(query) {
        return Err(format!(
            "«{query}» — это путь, а не приложение. Используй действие open_path с path «{query}»."
        ));
    }
    let matches = find_matching_apps_with_confidence(query, apps);
    if matches.is_empty() {
        return Err(format!(
            "По запросу «{query}» приложения не найдены. Если это сайт — используй open_url. \
             Если приложение неизвестно — верни ask или честно скажи в final, что оно не найдено."
        ));
    }

    let has_exact = matches.iter().any(|item| item.exact_name);
    let has_name = matches.iter().any(|item| item.name_match);
    let needs_choice = (!has_exact && matches.len() > 1) || !has_name;

    let detail = matches
        .iter()
        .map(|item| {
            let app = &item.app;
            let confidence = if item.exact_name {
                "точное совпадение"
            } else if item.name_match {
                "похожее название"
            } else {
                "только по описанию"
            };
            let description = app
                .description
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| {
                    let mut short: String = value.chars().take(90).collect();
                    if value.chars().count() > 90 {
                        short.push('…');
                    }
                    format!(" — {short}")
                })
                .unwrap_or_default();
            format!(
                "{} — команда: {} — {}{}",
                app.name, app.command, confidence, description
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let title = format!("Найдено приложений: {} по запросу «{query}»", matches.len());
    if needs_choice {
        Ok(ActionSummary::find_apps_choices(title, detail))
    } else {
        Ok(ActionSummary::find_apps(title, detail))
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

/// Открывает папку или файл системным приложением по умолчанию.
fn execute_open_path(action: &AgentAction) -> Result<ActionSummary, String> {
    let raw = action
        .path()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Не указан путь для открытия.".to_owned())?;
    let raw = raw.trim_matches(['"', '\'', '«', '»']);
    let expanded = expand_home_path(raw);
    let path = PathBuf::from(&expanded);
    if !path.exists() {
        return Err(format!(
            "Путь «{expanded}» не существует. Проверь путь или используй terminal."
        ));
    }

    Command::new("xdg-open")
        .arg(&path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("не удалось открыть путь «{expanded}»: {error}"))?;

    Ok(ActionSummary::open_path(expanded))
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
    if let Some(parts) = split_weather_time_request(text) {
        return Some(parts);
    }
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
    if !parts.iter().all(|part| clause_starts_with_action(part)) {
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
    ];
    VERBS.iter().any(|verb| lower.starts_with(verb))
}

fn looks_like_compound_request(request: &str) -> bool {
    let lower = request.to_lowercase();
    let has_connector = [" и ", " затем ", " потом ", " после этого ", " также "]
        .iter()
        .any(|word| lower.contains(word));
    if !has_connector {
        return false;
    }
    let verbs = [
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
    ];
    verbs.iter().filter(|verb| lower.contains(**verb)).count() >= 2
}

fn looks_like_process_request(lower: &str) -> bool {
    let process_words = [
        "процесс",
        "process",
        "останови",
        "остановить",
        "заверши",
        "завершить",
        "убей",
        "убить",
        "kill",
        "pkill",
        "systemctl",
        "служб",
    ];
    let has_word = process_words.iter().any(|word| lower.contains(word));
    let is_process = lower.contains("процесс")
        || lower.contains("process")
        || lower.contains("служб")
        || lower.contains("systemctl")
        || lower.contains("pgrep")
        || lower.contains("pkill");
    has_word && is_process
}

fn extract_process_target(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    for marker in ["процесс ", "process ", "службу ", "служба "] {
        if let Some(index) = lower.find(marker) {
            let start = index + marker.len();
            let target = text[start..]
                .trim()
                .trim_matches(['"', '\'', '«', '»', '.', '!', '?', ','])
                .trim();
            if !target.is_empty() {
                return Some(target.to_owned());
            }
        }
    }
    None
}

fn looks_like_volume_request(lower: &str) -> bool {
    (lower.contains("громкост") || lower.contains("volume") || lower.contains("звук"))
        && (lower.contains('%') || lower.chars().any(|ch| ch.is_ascii_digit()))
}

fn looks_like_shell_command(value: &str) -> bool {
    value.contains(char::is_whitespace) || value.contains(['|', ';', '&', '$', '>', '<', '%', '@'])
}

fn looks_like_filesystem_path(value: &str) -> bool {
    let value = value.trim();
    value == "~"
        || value.starts_with('/')
        || value.starts_with("~/")
        || value.starts_with("./")
        || value.starts_with("../")
}

/// Узнаёт однозначную просьбу открыть папку/файл по пути, например
/// «открой файлы в папке /» или «открой ~/Downloads».
fn detect_open_path_request(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let asks_open = ["открой", "открыть", "open", "покажи", "show"]
        .iter()
        .any(|verb| lower.contains(verb));
    if !asks_open {
        return None;
    }

    for raw in text.split_whitespace() {
        let token = raw
            .trim_matches(['"', '\'', '«', '»', '(', ')', ',', '!', '?', ';'])
            .trim_end_matches('.');
        if token.is_empty() {
            continue;
        }
        if token == "~"
            || token == "/"
            || token.starts_with('/')
            || token.starts_with("~/")
            || token.starts_with("./")
            || token.starts_with("../")
        {
            return Some(expand_home_path(token));
        }
    }
    None
}

fn search_hint_for_command(command: &str) -> Option<String> {
    let lower = command.trim().to_lowercase();
    if matches!(lower.as_str(), "google" | "гугл" | "search") {
        return Some(
            "Команда не является приложением. Для поиска в Google используй действие \
             search_google с query."
                .to_owned(),
        );
    }
    if matches!(lower.as_str(), "youtube" | "ютуб" | "ютюб") {
        return Some(
            "Команда не является приложением. Для поиска в YouTube используй действие \
             search_youtube с query."
                .to_owned(),
        );
    }
    None
}

fn execute_list_apps(apps: &[InstalledApp]) -> Result<ActionSummary, String> {
    // Не отдаём в чат и в контекст модели весь каталог: для выбора конкретного
    // приложения есть find_apps. Здесь только короткая сводка.
    let detail = format!(
        "Установлено приложений: {}. Для поиска конкретного приложения используй find_apps.",
        apps.len()
    );
    Ok(ActionSummary::list_apps(
        format!("Установленные приложения: {}", apps.len()),
        detail,
    ))
}

fn execute_open_url(action: &AgentAction) -> Result<ActionSummary, String> {
    let raw = action
        .url()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            "URL не указан. Для поиска используй search_google или search_youtube.".to_owned()
        })?;
    let url = normalize_url(raw)?;
    open_in_browser(&url)?;
    Ok(ActionSummary::open_url(url))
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

fn fallback_result_for_request(
    text: &str,
    apps: &[InstalledApp],
    expected_app: Option<&InstalledApp>,
) -> Option<TurnResult> {
    if let Some(app) = expected_app {
        if let Err(error) = launch_installed_app(app) {
            return Some(TurnResult {
                reply: format!("Не удалось запустить «{}»: {error}", app.name),
                tokens_per_second: None,
                actions: vec![ActionSummary::failed(
                    "run_command",
                    app.name.clone(),
                    error,
                )],
            });
        }
        return Some(TurnResult {
            reply: format!("Готово: {} запущено.", app.name),
            tokens_per_second: None,
            actions: vec![ActionSummary::run_command(
                app.name.clone(),
                Some(app.command.clone()),
            )],
        });
    }

    if let Some(path) = detect_open_path_request(text) {
        return Some(open_path_fallback(&path));
    }

    let lower = text.to_lowercase();
    if looks_like_time_request(&lower) {
        return Some(time_fallback());
    }

    if let Some(query) = detect_weather_request(text) {
        return Some(search_fallback("search_google", "Google", &query));
    }
    if asks_for_app_list(&lower) {
        let detail = format!(
            "Установлено приложений: {}. Назовите нужное — найду его.",
            apps.len()
        );
        return Some(TurnResult {
            reply: detail.clone(),
            tokens_per_second: None,
            actions: vec![ActionSummary::list_apps(
                format!("Установленные приложения: {}", apps.len()),
                detail,
            )],
        });
    }

    if let Some((kind, query)) = detect_search_request(&lower) {
        let label = if kind == "search_youtube" {
            "YouTube"
        } else {
            "Google"
        };
        return Some(search_fallback(kind, label, &query));
    }
    None
}

fn search_fallback(kind: &str, label: &str, query: &str) -> TurnResult {
    let encoded = urlencode(query);
    let url = if kind == "search_youtube" {
        format!("https://www.youtube.com/results?search_query={encoded}")
    } else {
        format!("https://www.google.com/search?q={encoded}")
    };
    if let Err(error) = open_in_browser(&url) {
        return TurnResult {
            reply: format!("Не удалось открыть поиск: {error}"),
            tokens_per_second: None,
            actions: vec![ActionSummary::failed(kind, query.to_owned(), error)],
        };
    }
    TurnResult {
        reply: format!("Открыл поиск в {label}: {query}"),
        tokens_per_second: None,
        actions: vec![ActionSummary::search(
            kind,
            format!("{label}: {query}"),
            url,
        )],
    }
}

fn time_fallback() -> TurnResult {
    let action = AgentAction {
        action: "terminal".to_owned(),
        command: Some(TIME_COMMAND.to_owned()),
        target: None,
        url: None,
        path: None,
        query: None,
        text: None,
    };
    match execute_terminal(&action) {
        Ok(summary) => {
            let output = summary
                .detail
                .as_deref()
                .unwrap_or_default()
                .trim_start_matches("stdout:\n")
                .lines()
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned();
            let reply = if output.is_empty() {
                "Текущее время получено.".to_owned()
            } else {
                format!("Сейчас: {output}.")
            };
            TurnResult {
                reply,
                tokens_per_second: None,
                actions: vec![summary],
            }
        }
        Err(error) => TurnResult {
            reply: format!("Не удалось узнать время: {error}"),
            tokens_per_second: None,
            actions: vec![ActionSummary::failed(
                "terminal",
                TIME_COMMAND.to_owned(),
                error,
            )],
        },
    }
}

fn open_path_fallback(path: &str) -> TurnResult {
    let path_buf = PathBuf::from(path);
    if !path_buf.exists() {
        return TurnResult {
            reply: format!("Не удалось открыть «{path}»: путь не существует."),
            tokens_per_second: None,
            actions: vec![ActionSummary::failed(
                "open_path",
                path.to_owned(),
                "путь не существует",
            )],
        };
    }
    match Command::new("xdg-open")
        .arg(&path_buf)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(_) => TurnResult {
            reply: format!("Открыл: {path}"),
            tokens_per_second: None,
            actions: vec![ActionSummary::open_path(path.to_owned())],
        },
        Err(error) => TurnResult {
            reply: format!("Не удалось открыть «{path}»: {error}"),
            tokens_per_second: None,
            actions: vec![ActionSummary::failed(
                "open_path",
                path.to_owned(),
                error.to_string(),
            )],
        },
    }
}

fn asks_for_app_list(lower: &str) -> bool {
    (lower.contains("какие") || lower.contains("список") || lower.contains("что"))
        && (lower.contains("программ")
            || lower.contains("приложен")
            || lower.contains("установлен"))
}

/// Распознаёт бытовой составной запрос «какая погода и время» и разделяет
/// его на два независимых действия, чтобы модель не потеряла вторую часть.
fn split_weather_time_request(text: &str) -> Option<Vec<String>> {
    if detect_weather_request(text).is_none() || !looks_like_time_request(text) {
        return None;
    }
    for separator in [" и ", ", "] {
        let mut parts = text.splitn(2, separator);
        let left = parts.next()?.trim();
        let right = parts.next()?.trim();
        if left.is_empty() || right.is_empty() {
            continue;
        }
        if (detect_weather_request(left).is_some() && looks_like_time_request(right))
            || (looks_like_time_request(left) && detect_weather_request(right).is_some())
        {
            return Some(vec![left.to_owned(), right.to_owned()]);
        }
    }
    None
}

fn looks_like_date_calculation_task(lower: &str) -> bool {
    [
        "сравни",
        "через сколько",
        "сколько дней",
        "сколько осталось",
        "новый год",
        "посчитай",
        "разниц",
        "когда ",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
        && (lower.contains("дат")
            || lower.contains("время")
            || lower.contains("год")
            || lower.contains("дн")
            || lower.contains("час")
            || lower.contains("месяц"))
}

fn looks_like_time_request(text: &str) -> bool {
    let lower = text.to_lowercase();
    let compact = lower
        .trim()
        .trim_matches(|ch: char| ch.is_ascii_punctuation() || ch == '?' || ch == '!')
        .to_owned();
    if matches!(
        compact.as_str(),
        "время"
            | "сколько время"
            | "сколько времени"
            | "который час"
            | "текущее время"
            | "какое время"
            | "дата"
            | "какая дата"
            | "какое число"
            | "какое сегодня число"
    ) {
        return true;
    }
    if lower.contains("во время")
        || lower.contains("время работы")
        || lower.contains("в течение")
        || lower.contains("время ожидания")
    {
        return false;
    }
    // Сложные задачи с датами и расчётами должен решать агент через terminal,
    // а не готовый шаблон «показать текущее время».
    if [
        "сравни",
        "когда",
        "через сколько",
        "новый год",
        "посчитай",
        "разниц",
        "сколько дней",
        "сколько осталось",
        "до ",
        "после ",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
    {
        return false;
    }
    if lower.split_whitespace().count() > 6 {
        return false;
    }
    let asks = [
        "сколько",
        "который",
        "какое",
        "какая",
        "текущ",
        "скажи",
        "подскажи",
    ]
    .iter()
    .any(|word| lower.contains(word));
    let mentions = lower.contains("время")
        || lower.contains("час")
        || lower.contains("дата")
        || lower.contains("дат")
        || lower.contains("число");
    asks && mentions
}

fn detect_weather_request(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    if !lower.contains("погод") && !lower.contains("weather") {
        return None;
    }
    const COMMAND_WORDS: &[&str] = &[
        "скажи",
        "расскажи",
        "узнай",
        "посмотри",
        "покажи",
        "подскажи",
        "какая",
        "какой",
        "какое",
        "каков",
        "какова",
        "пожалуйста",
        "мне",
    ];
    let words = lower
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|ch: char| ch.is_ascii_punctuation() || ch == '?' || ch == '!')
        })
        .filter(|word| !word.is_empty() && !COMMAND_WORDS.contains(word))
        .collect::<Vec<_>>();
    if words.is_empty() {
        Some("погода".to_owned())
    } else {
        Some(words.join(" "))
    }
}

fn detect_search_request(lower: &str) -> Option<(&'static str, String)> {
    let youtube = lower.contains("ютуб") || lower.contains("youtube");
    let google = lower.contains("гугл") || lower.contains("google");
    if !youtube && !google {
        return None;
    }
    const STOP_WORDS: &[&str] = &[
        "пожалуйста",
        "найди",
        "найти",
        "поищи",
        "поиск",
        "search",
        "открой",
        "открыть",
        "запусти",
        "запустить",
        "закрой",
        "закрыть",
        "выключи",
        "выключить",
        "включи",
        "посмотри",
        "смотреть",
        "покажи",
        "ютубе",
        "ютуб",
        "youtube",
        "гугле",
        "гугл",
        "google",
        "загугли",
        "погугли",
        "загуглить",
        "погуглить",
    ];
    let mut words: Vec<&str> = lower
        .split_whitespace()
        .filter(|word| !STOP_WORDS.contains(word))
        .collect();
    while matches!(words.first().copied(), Some("в" | "на" | "во")) {
        words.remove(0);
    }
    let query = words.join(" ");
    if query.trim().is_empty() {
        return None;
    }
    let kind = if youtube {
        "search_youtube"
    } else {
        "search_google"
    };
    Some((kind, query.trim().to_owned()))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_file_is_not_starting() {
        let mut settings = Settings::default();
        settings.local.model_path = "/definitely/missing/zoky-model.gguf".to_owned();
        assert!(matches!(
            initial_status(&settings),
            LlmStatus::ModelMissing { .. }
        ));
    }

    #[test]
    fn empty_model_path_is_not_configured() {
        assert!(matches!(
            initial_status(&Settings::default()),
            LlmStatus::NotConfigured { .. }
        ));
    }

    #[test]
    fn encodes_cyrillic_query_as_utf8() {
        assert_eq!(
            urlencode("новости"),
            "%D0%BD%D0%BE%D0%B2%D0%BE%D1%81%D1%82%D0%B8"
        );
        assert_eq!(urlencode("a b"), "a%20b");
    }

    #[test]
    fn detects_youtube_and_google_search_requests() {
        assert_eq!(
            detect_search_request("найди в ютуб новости"),
            Some(("search_youtube", "новости".to_owned()))
        );
        assert_eq!(
            detect_search_request("найди в гугл новости"),
            Some(("search_google", "новости".to_owned()))
        );
        assert_eq!(
            detect_search_request("найди в ютубе смешные видео"),
            Some(("search_youtube", "смешные видео".to_owned()))
        );
        assert_eq!(
            detect_search_request("ютуб видео"),
            Some(("search_youtube", "видео".to_owned()))
        );
        assert_eq!(
            detect_search_request("открой ютуб видео"),
            Some(("search_youtube", "видео".to_owned()))
        );
        assert_eq!(
            detect_search_request("загугли что такое мышь"),
            Some(("search_google", "что такое мышь".to_owned()))
        );
    }

    #[test]
    fn normalizes_urls_and_detects_app_list_request() {
        assert_eq!(
            normalize_url("music.yandex.ru").unwrap(),
            "https://music.yandex.ru"
        );
        assert_eq!(normalize_url("https://ya.ru").unwrap(), "https://ya.ru");
        assert!(normalize_url("не ссылка").is_err());
        assert!(asks_for_app_list("какие программы установлены"));
    }

    #[test]
    fn splits_compound_requests_into_actions() {
        assert_eq!(
            split_compound_request("Открой плеер и поставь громкость 70"),
            Some(vec![
                "Открой плеер".to_owned(),
                "поставь громкость 70".to_owned(),
            ])
        );
        assert_eq!(split_compound_request("Открой файлы и папки"), None);
        assert_eq!(
            split_compound_request("Найди в гугл новости и погоду"),
            None
        );
    }

    #[test]
    fn agent_context_contains_concrete_actions() {
        let launch = build_agent_context("запусти дискорд", &[]).unwrap();
        assert!(launch.contains("\"action\":\"find_apps\""));
        assert!(launch.contains("\"query\":\"дискорд\""));

        let process = build_agent_context("Останови процесс discord", &[]).unwrap();
        assert!(process.contains("\"action\":\"terminal\""));
        assert!(process.contains("pgrep -af"));
        assert!(process.contains("discord"));

        let volume = build_agent_context("поставь громкость 60", &[]).unwrap();
        assert!(volume.contains("pactl set-sink-volume @DEFAULT_SINK@ 60%"));

        let search = build_agent_context("ютуб видео", &[]).unwrap();
        assert!(search.contains("\"action\":\"search_youtube\""));
        assert!(search.contains("\"query\":\"видео\""));

        let weather = build_agent_context("Какая погода", &[]).unwrap();
        assert!(weather.contains("\"action\":\"search_google\""));
        assert!(weather.contains("\"query\":\"погода\""));

        let time = build_agent_context("сколько время", &[]).unwrap();
        assert!(time.contains("\"action\":\"terminal\""));
        assert!(time.contains("date"));
    }

    #[test]
    fn splits_weather_and_time_requests() {
        assert_eq!(
            split_compound_request("Скажи какая погода и время"),
            Some(vec!["Скажи какая погода".to_owned(), "время".to_owned(),])
        );
        assert!(looks_like_time_request("Время"));
        assert!(looks_like_time_request("сколько время"));
        assert!(!looks_like_time_request("во время работы"));
    }

    #[test]
    fn complex_date_questions_are_left_to_terminal_agent() {
        assert!(!looks_like_time_request(
            "сравни сегодняшнюю дату и когда новый год. скажи когда новый год"
        ));
        assert!(!looks_like_time_request("когда новый год через сколько"));
        assert!(looks_like_time_request("какая сегодня дата"));
    }

    #[test]
    fn date_calculation_uses_terminal_output() {
        let result =
            direct_date_calculation_result("сравни сегодняшнюю дату и когда новый год").unwrap();
        assert_eq!(result.actions.len(), 1);
        assert_eq!(result.actions[0].type_, "terminal");
        assert!(result.reply.contains("Новый год"));
        assert!(result.reply.contains("Сегодня"));
        assert!(result.reply.contains("дн."));
    }

    #[test]
    fn detects_close_app_requests_and_keeps_process_requests_separate() {
        assert_eq!(
            detect_close_app_request("Закрой дискорд"),
            Some("дискорд".to_owned())
        );
        assert_eq!(
            detect_close_app_request("закрой приложение Discord"),
            Some("Discord".to_owned())
        );
        assert_eq!(detect_close_app_request("Останови процесс discord"), None);
    }

    #[test]
    fn ambiguous_close_asks_and_resolves_choice() {
        let apps = vec![
            InstalledApp {
                name: "Системные настройки".into(),
                aliases: vec!["Системные настройки".into(), "systemsettings".into()],
                command: "systemsettings".into(),
                description: Some("Настройка системы и оборудования".into()),
                keywords: Vec::new(),
                exec: vec!["systemsettings".into()],
                desktop_file: PathBuf::from("systemsettings.desktop"),
            },
            InstalledApp {
                name: "Настройки экрана".into(),
                aliases: vec!["Настройки экрана".into(), "display-settings".into()],
                command: "display-settings".into(),
                description: Some("Настройка дисплея и разрешений".into()),
                keywords: Vec::new(),
                exec: vec!["display-settings".into()],
                desktop_file: PathBuf::from("display-settings.desktop"),
            },
        ];
        match resolve_close_query("настройки", &apps) {
            CloseResolution::Ask { question, options } => {
                assert!(question.contains("закрыть"));
                assert_eq!(options.len(), 2);
                assert_eq!(resolve_clarification_choice("первое", &options), options[0]);
            }
            other => panic!("expected ambiguous close, got {other:?}"),
        }
    }

    #[test]
    fn ambiguous_app_launch_asks_instead_of_guessing() {
        let apps = vec![
            InstalledApp {
                name: "Системные настройки".into(),
                aliases: vec!["Системные настройки".into(), "systemsettings".into()],
                command: "systemsettings".into(),
                description: Some("Настройка системы и оборудования".into()),
                keywords: Vec::new(),
                exec: vec!["systemsettings".into()],
                desktop_file: PathBuf::from("systemsettings.desktop"),
            },
            InstalledApp {
                name: "Настройки экрана".into(),
                aliases: vec!["Настройки экрана".into(), "display-settings".into()],
                command: "display-settings".into(),
                description: Some("Настройка дисплея и разрешений".into()),
                keywords: Vec::new(),
                exec: vec!["display-settings".into()],
                desktop_file: PathBuf::from("display-settings.desktop"),
            },
        ];
        let question = ambiguous_launch_question("Открой настройки", &apps).unwrap();
        assert!(question.contains("Уточните"));
        assert!(ambiguous_launch_question("запусти cups", &apps).is_none());
    }

    #[test]
    fn website_like_launch_uses_agent_instead_of_forced_find_apps() {
        let apps = vec![InstalledApp {
            name: "Firefox".into(),
            aliases: vec!["Firefox".into(), "firefox".into()],
            command: "firefox".into(),
            description: None,
            keywords: Vec::new(),
            exec: vec!["firefox".into()],
            desktop_file: PathBuf::from("firefox.desktop"),
        }];
        let context = build_agent_context("Открой ютуб", &apps).unwrap();
        assert!(context.contains("open_url"));
        assert!(context.contains("ask"));
        assert!(!context.contains("\"action\":\"find_apps\""));
    }

    #[test]
    fn detects_open_path_requests() {
        assert_eq!(
            detect_open_path_request("открой файлы в папке /"),
            Some("/".to_owned())
        );
        assert_eq!(
            detect_open_path_request("открой ~/Downloads"),
            Some(expand_home_path("~/Downloads"))
        );
        assert_eq!(detect_open_path_request("открой настройки"), None);
    }

    #[test]
    fn rejects_shell_command_in_run_command() {
        let action = AgentAction {
            action: "run_command".to_owned(),
            command: Some("pactl set-sink-volume @DEFAULT_SINK@ 70%".to_owned()),
            target: None,
            url: None,
            path: None,
            query: None,
            text: None,
        };
        let error = execute_run_command(&action, &[]).unwrap_err();
        assert!(error.contains("terminal"));
        assert!(looks_like_volume_request("поставь громкость 70"));
        assert!(looks_like_process_request("останови процесс discord"));
        assert_eq!(
            extract_process_target("Останови процесс системд запрет").as_deref(),
            Some("системд запрет")
        );
    }

    #[test]
    fn path_query_in_find_apps_points_to_open_path() {
        let action = AgentAction {
            action: "find_apps".to_owned(),
            command: None,
            target: None,
            url: None,
            path: None,
            query: Some("/".to_owned()),
            text: None,
        };
        let error = execute_find_apps(&action, &[]).unwrap_err();
        assert!(error.contains("open_path"));
    }

    #[test]
    fn missing_path_fails_cleanly() {
        let action = AgentAction {
            action: "open_path".to_owned(),
            command: None,
            target: None,
            url: None,
            path: Some("/definitely/not/existing/zoky-path".to_owned()),
            query: None,
            text: None,
        };
        let error = execute_open_path(&action).unwrap_err();
        assert!(error.contains("не существует"));
    }

    #[test]
    fn terminal_executes_command_and_returns_output() {
        let action = AgentAction {
            action: "terminal".to_owned(),
            command: Some("printf zoky-terminal".to_owned()),
            target: None,
            url: None,
            path: None,
            query: None,
            text: None,
        };
        let summary = execute_terminal(&action).unwrap();
        assert_eq!(summary.type_, "terminal");
        assert!(summary.detail.unwrap().contains("zoky-terminal"));
    }
}
