use std::sync::Arc;

use tauri::{Emitter, State};
use zoky_app::config::Settings;

use crate::builder::{self, Book, Hit};
use crate::state::{AppState, LlmStatusView, SettingsView, SttModelStatusView, VoiceListenResult};
use serde_json::{Value, json};

#[tauri::command]
pub async fn get_settings(state: State<'_, Arc<AppState>>) -> Result<SettingsView, String> {
    Ok(state.inner().settings_view())
}

#[tauri::command]
pub async fn save_settings(
    state: State<'_, Arc<AppState>>,
    settings: Settings,
) -> Result<SettingsView, String> {
    state.inner().save_settings(settings).await
}

#[tauri::command]
pub async fn llm_status(state: State<'_, Arc<AppState>>) -> Result<LlmStatusView, String> {
    Ok(state.inner().status_view())
}

#[tauri::command]
pub async fn send_message(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    text: String,
    voice: Option<bool>,
) -> Result<zoky_app::TurnResult, String> {
    state
        .inner()
        .send_message(&text, voice.unwrap_or(false), |delta| {
            let _ = app.emit("assistant-stream", delta);
        })
        .await
}

#[tauri::command]
pub async fn command_data(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    let apps = zoky_app::list_installed_apps()
        .iter()
        .map(|a| json!([a.desktop_file, a.label()]))
        .collect::<Vec<_>>();
    Ok(json!({"book":state.command_book()?,"catalog":builder::catalog(),"apps":apps}))
}
#[tauri::command]
pub async fn save_commands(state: State<'_, Arc<AppState>>, book: Book) -> Result<(), String> {
    builder::save(state.scenario_path.as_ref().map_err(Clone::clone)?, &book)
}
#[tauri::command]
pub async fn save_commands_partial(
    state: State<'_, Arc<AppState>>,
    book: Book,
    base: Option<Book>,
) -> Result<builder::SaveReport, String> {
    let path = state.scenario_path.as_ref().map_err(Clone::clone)?.clone();
    tokio::task::spawn_blocking(move || builder::save_against(&path, &book, base.as_ref()))
        .await
        .map_err(|e| e.to_string())?
}
#[tauri::command]
pub async fn test_phrase(book: Book, text: String) -> Result<Vec<Hit>, String> {
    book.matches(&text)
}
#[tauri::command]
pub async fn run_command(
    state: State<'_, Arc<AppState>>,
    id: String,
    values: std::collections::BTreeMap<String, String>,
) -> Result<String, String> {
    state
        .engine
        .start(
            state.command_book()?,
            vec![Hit {
                id,
                name: String::new(),
                values,
            }],
            state.command_settings(),
        )
        .await
}
#[tauri::command]
pub async fn debug_command(
    state: State<'_, Arc<AppState>>,
    id: String,
    values: std::collections::BTreeMap<String, String>,
    breakpoints: Vec<builder::Breakpoint>,
) -> Result<String, String> {
    state
        .engine
        .start_with_debug(
            state.command_book()?,
            vec![Hit {
                id,
                name: String::new(),
                values,
            }],
            state.command_settings(),
            Some(breakpoints),
        )
        .await
}

#[tauri::command]
pub fn command_debug_control(
    state: State<'_, Arc<AppState>>,
    action: &str,
    breakpoints: Option<Vec<builder::Breakpoint>>,
) -> Result<(), String> {
    if action == "breakpoints" {
        return state
            .engine
            .set_breakpoints(breakpoints.unwrap_or_default());
    }
    state.engine.debug(action)
}

#[tauri::command]
pub async fn stop_command_block(state: State<'_, Arc<AppState>>, task: u64) -> Result<(), String> {
    state.engine.stop_block(task).await
}

#[tauri::command]
pub async fn command_history(
    state: State<'_, Arc<AppState>>,
) -> Result<Vec<builder::RunRecord>, String> {
    state.engine.history().await
}

#[tauri::command]
pub async fn finish_command_shutdown(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.engine.shutdown().await;
    Ok(())
}

#[tauri::command]
pub async fn command_answer(
    state: State<'_, Arc<AppState>>,
    text: String,
) -> Result<String, String> {
    state
        .engine
        .resume(&text)
        .await
        .ok_or("Ввод не ожидается.")?
}
#[tauri::command]
pub fn command_results(state: State<'_, Arc<AppState>>) -> Value {
    json!(state.engine.results())
}
#[tauri::command]
pub fn command_log(state: State<'_, Arc<AppState>>) -> Value {
    json!(state.engine.journal())
}
#[tauri::command]
pub async fn stop_command(state: State<'_, Arc<AppState>>, pid: Option<u32>) -> Result<(), String> {
    if let Some(pid) = pid {
        state.engine.stop_job(pid).await;
    } else {
        state.engine.stop_and_wait().await;
    }
    Ok(())
}

#[tauri::command]
pub async fn restart_llm(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.inner().restart_llm();
    Ok(())
}

#[tauri::command]
pub async fn install_default_model(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.inner().start_default_model_install()
}

#[tauri::command]
pub async fn cancel_model_install(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.inner().cancel_default_model_install();
    Ok(())
}

#[tauri::command]
pub async fn stt_model_status(
    state: State<'_, Arc<AppState>>,
) -> Result<SttModelStatusView, String> {
    Ok(state.inner().stt_model_status())
}

#[tauri::command]
pub async fn install_stt_model(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.inner().start_stt_model_install()
}

#[tauri::command]
pub async fn cancel_stt_model_install(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.inner().cancel_stt_model_install();
    Ok(())
}

#[tauri::command]
pub async fn list_microphones() -> Result<Vec<String>, String> {
    Ok(crate::state::list_microphones())
}

#[tauri::command]
pub async fn voice_listen(
    state: State<'_, Arc<AppState>>,
    app: tauri::AppHandle,
    manual: bool,
) -> Result<VoiceListenResult, String> {
    state.inner().voice_listen(&app, manual).await
}

#[tauri::command]
pub fn finish_dictation(state: State<'_, Arc<AppState>>) {
    state.inner().finish_dictation();
}

#[tauri::command]
pub fn stop_voice_recording(state: State<'_, Arc<AppState>>) {
    state.inner().stop_voice_recording();
}

#[tauri::command]
pub async fn voice_cancel(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    state.inner().cancel_voice().await;
    Ok(())
}

#[tauri::command]
pub async fn confirm_voice_terminal(
    state: State<'_, Arc<AppState>>,
) -> Result<zoky_app::TurnResult, String> {
    state.inner().confirm_voice_terminal().await
}

#[tauri::command]
pub async fn cancel_voice_terminal(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<zoky_app::TurnResult>, String> {
    Ok(state.inner().cancel_voice_terminal().await)
}

#[tauri::command]
pub async fn default_models_dir() -> Result<String, String> {
    zoky_app::config::ensure_models_dir()
        .map(|path| path.to_string_lossy().to_string())
        .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn update_from_github() -> Result<String, String> {
    run_blocking(zoky_app::update::git_pull).await
}

#[tauri::command]
pub async fn install_binary() -> Result<String, String> {
    run_blocking(zoky_app::update::install_binary).await
}

async fn run_blocking(task: fn() -> Result<String, String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(task)
        .await
        .map_err(|error| format!("Фоновая задача завершилась аварийно: {error}"))?
}

#[tauri::command]
pub fn check_llama_server() -> bool {
    zoky_app::llama_server_available()
}

#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    let url = url.trim();
    if url.is_empty() {
        return Err("URL не указан".to_owned());
    }
    let settings = Settings::load().unwrap_or_default();
    crate::desktop::open_url(url, &settings.browser)
}

#[tauri::command]
pub async fn draft_command(state: State<'_, Arc<AppState>>, text: String) -> Result<Value, String> {
    builder::assistant::draft(&state.ready_base_url()?, &text).await
}
#[tauri::command]
pub async fn suggest_inputs(
    state: State<'_, Arc<AppState>>,
    id: String,
    text: String,
) -> Result<Value, String> {
    Ok(json!(
        builder::assistant::suggest(&state.command_book()?, &state.ready_base_url()?, &id, &text)
            .await?
    ))
}
