mod commands;
mod state;

use std::sync::Arc;
use std::path::PathBuf;

use tauri::Manager;
use tracing_subscriber::EnvFilter;

use state::AppState;

fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let state = Arc::new(AppState::new());
            app.manage(Arc::clone(&state));

            // Check if the default model file already exists.
            let models_dir = zoky_app::config::models_dir().unwrap_or_else(|_| PathBuf::from("models"));
            let model_path = models_dir.join("default-zoky-model.gguf");
            let model_exists = model_path.exists();

            if model_exists {
                // Model already downloaded — update settings path and restart server.
                let abs_path = model_path
                    .canonicalize()
                    .unwrap_or_else(|_| model_path.clone())
                    .to_string_lossy()
                    .to_string();

                // Update settings.local.model_path to point to the existing model.
                if let Ok(mut settings) = zoky_app::config::Settings::load() {
                    if settings.local.model_path.is_empty()
                        || !PathBuf::from(&settings.local.model_path).exists()
                    {
                        settings.local.model_path = abs_path.clone();
                        // Save settings to disk; save() validates and writes the TOML file.
                        if let Err(e) = settings.save() {
                            tracing::error!("Failed to save settings: {e}");
                        }
                    }
                }
                // Spawn restart in async runtime so setup doesn't block.
                state.spawn_restart();
            } else {
                // Model does not exist yet — start async provisioning so the app
                // starts immediately without blocking, then restart the server.
                tauri::async_runtime::spawn({
                    let state = Arc::clone(&state);
                    async move {
                        // Provision the model (download if needed, atomic .part rename).
                        match zoky_app::config::provision_default_model().await {
                            Ok(abs_path) => {
                                // Load settings and update model path only on success.
                                if let Ok(mut settings) = zoky_app::config::Settings::load() {
                                    if settings.local.model_path.is_empty()
                                        || !PathBuf::from(&settings.local.model_path).exists()
                                    {
                                        settings.local.model_path = abs_path.to_string_lossy().to_string();
                                        // Save settings to disk (this also validates and restarts server).
                                        if let Err(e) = settings.save() {
                                            tracing::error!("Failed to save settings: {e}");
                                        }
                                    }
                                }
                                // Restart the llama-server so it uses the downloaded model path.
                                state.spawn_restart();
                            }
                            Err(e) => {
                                tracing::error!("Model provisioning failed: {e}");
                                // Preserve any existing valid model path; do not touch settings.
                                // Start the server anyway so the app can still run (possibly
                                // without a model, but UI remains functional).
                                state.spawn_restart();
                            }
                        }
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::llm_status,
            commands::send_message,
            commands::restart_llm,
            commands::check_llama_server,
            commands::default_models_dir,
            commands::open_url,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ZoKy");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event
            && let Some(state) = app_handle.try_state::<Arc<AppState>>()
        {
            state.stop_server_now();
        }
    });
}