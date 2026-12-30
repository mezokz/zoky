use std::sync::Arc;

use tauri::{Emitter, State};
use zoky_app::config::Settings;

use crate::scenarios::Scenario;
use crate::state::{
    AppState, LlmStatusView, SettingsView, SttModelStatusView, VoiceListenResult,
};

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
pub async fn list_scenarios(state: State<'_, Arc<AppState>>) -> Result<Scenario, String> {
    state.inner().list_scenarios()
}

#[tauri::command]
pub async fn save_scenario(
    state: State<'_, Arc<AppState>>,
    scenario: Scenario,
) -> Result<Scenario, String> {
    state.inner().save_scenario(scenario)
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
