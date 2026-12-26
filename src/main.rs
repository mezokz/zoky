mod commands;
mod state;

use std::sync::Arc;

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
            // Модель скачивается только по кнопке; при старте просто
            // проверяем, что настроенный файл существует.
            state.spawn_startup();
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
            commands::install_default_model,
            commands::cancel_model_install,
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
