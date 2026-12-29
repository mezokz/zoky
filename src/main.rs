mod commands;
mod state;

use std::sync::Arc;

use tauri::Manager;
use tracing_subscriber::EnvFilter;

use state::AppState;

fn main() {
    #[cfg(target_os = "linux")]
    ensure_desktop_entry();

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            if let Some(window) = app.get_webview_window("main")
                && let Some(icon) = app.default_window_icon().cloned()
            {
                window.set_icon(icon)?;
            }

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
            commands::stt_model_status,
            commands::install_stt_model,
            commands::cancel_stt_model_install,
            commands::list_microphones,
            commands::voice_listen,
            commands::voice_cancel,
            commands::confirm_voice_terminal,
            commands::cancel_voice_terminal,
            commands::open_url,
            commands::update_from_github,
            commands::install_binary,
        ])
        .build(tauri::generate_context!())
        .expect("error while building ZoKy");

    app.run(|app_handle, event| {
        if let tauri::RunEvent::Exit = event
            && let Some(state) = app_handle.try_state::<Arc<AppState>>()
        {
            state.stop_server_now();
            state.stop_voice_server_now();
        }
    });
}

/// Installs the .desktop entry and icon so Wayland compositors associate the
/// window with the application icon. Runs for every user on first launch.
#[cfg(target_os = "linux")]
fn ensure_desktop_entry() {
    use std::fs;
    use std::path::PathBuf;

    // Matches the Wayland app_id GTK derives from the executable name.
    const APP_ID: &str = "zoky";
    const ICON: &[u8] = include_bytes!("../icons/zoky.png");

    let Some(data_dir) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };

    let icon_path = data_dir
        .join("icons")
        .join("hicolor")
        .join("512x512")
        .join("apps")
        .join(format!("{APP_ID}.png"));
    let desktop_path = data_dir
        .join("applications")
        .join(format!("{APP_ID}.desktop"));

    let exec = exec_field(&exe);
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=ZoKy\n\
         Comment=ZoKy assistant\n\
         Exec={exec}\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=Utility;\n\
         StartupWMClass={APP_ID}\n",
        icon_path.display()
    );

    let result = icon_path
        .parent()
        .map(fs::create_dir_all)
        .unwrap_or_else(|| Ok(()))
        .and_then(|_| write_if_changed(&icon_path, ICON))
        .and_then(|_| fs::create_dir_all(data_dir.join("applications")))
        .and_then(|_| write_if_changed(&desktop_path, desktop.as_bytes()));

    if let Err(error) = result {
        eprintln!("failed to install desktop entry: {error}");
    }
}

/// Escapes the executable path for the Exec key of a desktop entry.
#[cfg(target_os = "linux")]
fn exec_field(path: &std::path::Path) -> String {
    let path = path.to_string_lossy();
    if path.chars().any(|c| " \t\"'$`\\".contains(c)) {
        let escaped = path
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "\\$")
            .replace('`', "\\`");
        format!("\"{escaped}\"")
    } else {
        path.into_owned()
    }
}

#[cfg(target_os = "linux")]
fn write_if_changed(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    let unchanged = std::fs::read(path)
        .map(|old| old == data)
        .unwrap_or(false);
    if unchanged {
        return Ok(());
    }
    std::fs::write(path, data)
}
