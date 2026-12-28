use std::process::Command;
use std::sync::Arc;

use tauri::State;
use zoky_app::config::Settings;

use crate::state::{AppState, LlmStatusView, SettingsView};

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
    text: String,
) -> Result<zoky_app::TurnResult, String> {
    state.inner().send_message(&text).await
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
    // xdg-open открывает ссылку в дефолтном браузере пользователя.
    Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map_err(|error| format!("не удалось открыть ссылку: {error}"))?;
    Ok(())
}
