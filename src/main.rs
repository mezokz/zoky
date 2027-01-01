mod builder;
mod commands;
mod desktop;
mod scenarios;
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
            commands::draft_command,
            commands::suggest_inputs,
            commands::command_data,
            commands::save_commands,
            commands::save_commands_partial,
            commands::test_phrase,
            commands::run_command,
            commands::debug_command,
            commands::command_debug_control,
            commands::stop_command_block,
            commands::command_history,
            commands::finish_command_shutdown,
            commands::command_answer,
            commands::command_log,
            commands::command_results,
            commands::stop_command,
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
            commands::finish_dictation,
            commands::voice_cancel,
            commands::stop_voice_recording,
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
        .and_then(|_| create_desktop_entry(&desktop_path, desktop.as_bytes()));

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
    let unchanged = std::fs::read(path).map(|old| old == data).unwrap_or(false);
    if unchanged {
        return Ok(());
    }
    std::fs::write(path, data)
}

#[cfg(target_os = "linux")]
fn create_desktop_entry(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::fs::OpenOptions;
    use std::io::{ErrorKind, Write};

    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => file.write_all(data),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(crate) fn scratch_dir() -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("zoky-test-{}-{id}-{stamp}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        dir
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn shortcut_is_created_once_and_preserves_user_settings() {
        let dir = scratch_dir();
        let path = dir.join("zoky.desktop");
        let initial = b"[Desktop Entry]\nExec=/usr/bin/zoky\n";
        let custom = b"[Desktop Entry]\nExec=/home/user/zoky --custom\nName=My ZoKy\n";
        super::create_desktop_entry(&path, initial).unwrap();
        assert_eq!(fs::read(&path).unwrap(), initial);
        fs::write(&path, custom).unwrap();
        super::create_desktop_entry(&path, initial).unwrap();
        assert_eq!(fs::read(&path).unwrap(), custom);
        fs::remove_dir_all(dir).unwrap();
    }
}
