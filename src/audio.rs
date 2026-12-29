use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{ChildStderr, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::time::{Instant, sleep};

// TinyASR добавлен в audio.cpp после v0.9.9; из релизов он есть только здесь.
pub const AUDIO_VERSION: &str = "v0.9.10-preview";
pub const AUDIO_ARCHIVE_URL: &str = "https://github.com/0xShug0/audio.cpp/releases/download/v0.9.10-preview/audio-v0.9.10-preview-bin-ubuntu-x64-cpu-portable.tar.gz";
pub const AUDIO_ARCHIVE_SHA256: &str =
    "b1ab60359ab20bfd9e0f7cbc2950405fbcdd878c81b8765e07fff6bba340dbaf";

const STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DOWNLOAD_CHUNK_PROGRESS: u64 = 8 * 1024 * 1024;
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_LIMIT: usize = 400;

/// Папка audio.cpp рядом с установкой llama-server.
pub fn audio_dir() -> Result<PathBuf, String> {
    crate::config::runtime_dir()
        .map(|dir| dir.join("audio"))
        .map_err(|error| error.to_string())
}

pub fn find_audio_server() -> Option<PathBuf> {
    if let Some(value) = env::var_os("ZOKY_AUDIO_SERVER") {
        let path = PathBuf::from(value);
        if is_executable(&path) {
            return Some(path);
        }
    }
    let path = audio_dir().ok()?.join("audiocpp_server");
    is_executable(&path).then_some(path)
}

/// Скачивает и распаковывает только сервер, его библиотеки и лицензию.
pub async fn provision_audio_server(
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    let runtime_dir = crate::config::runtime_dir().map_err(|error| error.to_string())?;
    let audio_dir = runtime_dir.join("audio");
    let marker = audio_dir.join(".audio-version");
    let installed = audio_dir.join("audiocpp_server");
    if installed.is_file()
        && fs::read_to_string(&marker).is_ok_and(|version| version.trim() == AUDIO_VERSION)
    {
        return Ok(installed);
    }

    fs::create_dir_all(&runtime_dir)
        .map_err(|error| format!("Не удалось создать {}: {error}", runtime_dir.display()))?;

    let archive_path = runtime_dir.join(format!(".audio-{AUDIO_VERSION}.tar.gz"));
    let part_path = runtime_dir.join(format!(".audio-{AUDIO_VERSION}.tar.gz.part"));
    let _ = fs::remove_file(&archive_path);
    let _ = fs::remove_file(&part_path);

    let client = reqwest::Client::builder()
        .user_agent("ZoKy/1.0")
        .build()
        .map_err(|error| format!("Не удалось создать HTTP-клиент: {error}"))?;
    let mut response = client
        .get(AUDIO_ARCHIVE_URL)
        .send()
        .await
        .map_err(|error| format!("Не удалось начать загрузку audio.cpp: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Не удалось скачать audio.cpp: HTTP {}",
            response.status()
        ));
    }

    let total = response.content_length();
    let mut file = fs::File::create(&part_path)
        .map_err(|error| format!("Не удалось создать файл загрузки: {error}"))?;
    let mut downloaded = 0_u64;
    let mut last_reported = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("Ошибка загрузки audio.cpp: {error}"))?
    {
        file.write_all(&chunk)
            .map_err(|error| format!("Не удалось записать audio.cpp: {error}"))?;
        downloaded += chunk.len() as u64;
        if downloaded - last_reported >= DOWNLOAD_CHUNK_PROGRESS || total == Some(downloaded) {
            progress(downloaded, total);
            last_reported = downloaded;
        }
    }
    drop(file);

    if downloaded == 0 {
        let _ = fs::remove_file(&part_path);
        return Err("Скачанный архив audio.cpp пуст".to_owned());
    }
    if let Some(total) = total
        && downloaded < total
    {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "Загрузка audio.cpp прервалась: скачано {downloaded} из {total} байт"
        ));
    }
    if let Err(error) = verify_sha256(&part_path) {
        let _ = fs::remove_file(&part_path);
        return Err(error);
    }
    fs::rename(&part_path, &archive_path)
        .map_err(|error| format!("Не удалось сохранить архив audio.cpp: {error}"))?;

    let extract_dir = runtime_dir.join(format!(".audio-extract-{}", std::process::id()));
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir)
        .map_err(|error| format!("Не удалось создать временную папку: {error}"))?;

    let result = (|| {
        extract_audio_archive(&archive_path, &extract_dir)?;
        let server = extract_dir.join("audiocpp_server");
        if !server.is_file() {
            return Err("В архиве audio.cpp не найден audiocpp_server".to_owned());
        }
        if audio_dir.exists() {
            fs::remove_dir_all(&audio_dir).map_err(|error| {
                format!(
                    "Не удалось заменить старую установку {}: {error}",
                    audio_dir.display()
                )
            })?;
        }
        fs::rename(&extract_dir, &audio_dir)
            .map_err(|error| format!("Не удалось установить audio.cpp: {error}"))?;
        let installed = audio_dir.join("audiocpp_server");
        make_executable(&installed)?;
        fs::write(&marker, format!("{AUDIO_VERSION}\n"))
            .map_err(|error| format!("Не удалось сохранить версию audio.cpp: {error}"))?;
        Ok(installed)
    })();

    let _ = fs::remove_file(&archive_path);
    if extract_dir.exists() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    result
}

fn verify_sha256(path: &Path) -> Result<(), String> {
    let output = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|error| format!("Не удалось проверить sha256 (sha256sum): {error}"))?;
    if !output.status.success() {
        return Err("sha256sum завершился с ошибкой".to_owned());
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let actual = text
        .split_whitespace()
        .next()
        .ok_or_else(|| "Пустой ответ sha256sum".to_owned())?;
    if actual != AUDIO_ARCHIVE_SHA256 {
        return Err(format!(
            "Несовпадение sha256 архива audio.cpp: ожидалось {AUDIO_ARCHIVE_SHA256}, получено {actual}"
        ));
    }
    Ok(())
}

/// Берём только то, что нужно серверу. libggml-cpu* подгружаются через dlopen
/// и в ldd не видны, поэтому их выбираем по имени, а не по выводу ldd.
fn extract_audio_archive(archive: &Path, destination: &Path) -> Result<(), String> {
    let listing = Command::new("tar")
        .arg("-tzf")
        .arg(archive)
        .output()
        .map_err(|error| format!("Не удалось прочитать список файлов архива audio.cpp: {error}"))?;
    if !listing.status.success() {
        return Err(format!(
            "Не удалось прочитать список файлов архива audio.cpp: tar завершился с кодом {}",
            listing.status
        ));
    }
    let names: Vec<String> = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter(|entry| {
            let name = entry.strip_prefix("./").unwrap_or(entry);
            !name.is_empty()
                && !name.contains('/')
                && (name == "audiocpp_server"
                    || name == "LICENSE"
                    || name == "libggml.so"
                    || name.starts_with("libggml.so.")
                    || name == "libggml-base.so"
                    || name.starts_with("libggml-base.so.")
                    || (name.starts_with("libggml-cpu") && name.contains(".so"))
                    || (name.starts_with("libaudiocpp") && name.contains(".so")))
        })
        .map(str::to_owned)
        .collect();
    if names.is_empty() {
        return Err("В архиве audio.cpp не найдены нужные файлы".to_owned());
    }

    let mut command = Command::new("tar");
    command
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(destination)
        .arg("--")
        .args(&names);
    let status = command
        .status()
        .map_err(|error| format!("Не удалось запустить tar: {error}"))?;
    if !status.success() {
        return Err(format!(
            "Не удалось распаковать архив audio.cpp: tar завершился с кодом {status}"
        ));
    }
    Ok(())
}

fn make_executable(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path)
            .map_err(|error| format!("Не удалось проверить audiocpp_server: {error}"))?
            .permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        fs::set_permissions(path, permissions)
            .map_err(|error| format!("Не удалось сделать audiocpp_server исполняемым: {error}"))?;
    }
    Ok(())
}

pub struct AudioServer {
    base_url: String,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    exit_info: Arc<Mutex<Option<String>>>,
}

impl AudioServer {
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn is_alive(&self) -> bool {
        self.exit_info
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_none()
    }

    pub fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for AudioServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Запускает audiocpp_server. Процесс создаёт отдельный долгоживущий поток:
/// PR_SET_PDEATHSIG привязывает процесс к потоку-родителю, и из
/// spawn_blocking сервер был бы убит сразу после завершения задачи.
pub async fn start_audio_server(model_path: &Path) -> Result<AudioServer, AudioError> {
    if !model_path.is_file() {
        return Err(AudioError::ModelMissing(
            model_path.display().to_string(),
        ));
    }
    let binary = find_audio_server().ok_or(AudioError::NotFound)?;
    let port = free_port().map_err(AudioError::Port)?;
    let base_url = format!("http://127.0.0.1:{port}");
    let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
    let exit_info = Arc::new(Mutex::new(None::<String>));
    let (started_tx, started_rx) = mpsc::channel::<Result<(), String>>();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();

    let model_path = model_path.to_path_buf();
    let tail = Arc::clone(&stderr_tail);
    let exit = Arc::clone(&exit_info);
    let thread = std::thread::Builder::new()
        .name("zoky-audio-parent".to_owned())
        .spawn(move || {
            let mut command = Command::new(&binary);
            configure_library_path(&mut command, &binary);
            detach_child_on_parent_exit(&mut command);
            command
                .arg("--model")
                .arg(&model_path)
                .arg("--family")
                .arg("tinyasr")
                .arg("--task")
                .arg("asr")
                .arg("--mode")
                .arg("offline")
                .arg("--host")
                .arg("127.0.0.1")
                .arg("--port")
                .arg(port.to_string())
                .arg("--backend")
                .arg("cpu")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped());

            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    let message = format!("не удалось запустить audiocpp_server: {error}");
                    let _ = started_tx.send(Err(message));
                    return;
                }
            };
            if let Some(stderr) = child.stderr.take() {
                let tail = Arc::clone(&tail);
                std::thread::spawn(move || read_stderr(stderr, tail));
            }
            if started_tx.send(Ok(())).is_err() {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }

            loop {
                match stop_rx.try_recv() {
                    Ok(()) | Err(mpsc::TryRecvError::Disconnected) => break,
                    Err(mpsc::TryRecvError::Empty) => {}
                }
                match child.try_wait() {
                    Ok(Some(status)) => {
                        *exit.lock().unwrap_or_else(|error| error.into_inner()) =
                            Some(exit_details(status, &tail));
                        return;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        *exit.lock().unwrap_or_else(|error| error.into_inner()) =
                            Some(format!("ошибка ожидания процесса: {error}"));
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            let _ = child.kill();
            let _ = child.wait();
        })
        .map_err(|error| AudioError::Spawn(error.to_string()))?;

    let mut server = AudioServer {
        base_url,
        stop: Some(stop_tx),
        thread: Some(thread),
        exit_info: Arc::clone(&exit_info),
    };

    match started_rx.recv_timeout(Duration::from_secs(30)) {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            server.stop();
            return Err(AudioError::Spawn(message));
        }
        Err(_) => {
            server.stop();
            return Err(AudioError::Spawn(
                "audiocpp_server не запустился за 30 с".to_owned(),
            ));
        }
    }

    let health_client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|error| AudioError::Health(error.to_string()))?;
    let health_url = format!("{}/health", server.base_url);
    let deadline = Instant::now() + STARTUP_TIMEOUT;

    loop {
        if let Some(details) = exit_info
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            server.stop();
            return Err(AudioError::Exited(details));
        }
        let ready = health_client
            .get(&health_url)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success());
        if ready {
            return Ok(server);
        }
        if Instant::now() >= deadline {
            server.stop();
            return Err(AudioError::Timeout(STARTUP_TIMEOUT.as_secs()));
        }
        sleep(HEALTH_POLL_INTERVAL).await;
    }
}

fn free_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| error.to_string())
}

/// LD_LIBRARY_PATH начинается с папки audio.cpp, иначе подхватятся libggml
/// от llama-server с теми же именами.
pub fn configure_library_path(command: &mut Command, executable: &Path) {
    let Some(dir) = executable.parent() else {
        return;
    };
    let mut paths = vec![dir.to_path_buf()];
    if let Some(existing) = env::var_os("LD_LIBRARY_PATH") {
        paths.extend(env::split_paths(&existing));
    }
    if let Ok(joined) = env::join_paths(paths) {
        command.env("LD_LIBRARY_PATH", joined);
    }
}

#[cfg(target_os = "linux")]
fn detach_child_on_parent_exit(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    let parent_pid = unsafe { libc::getpid() };
    // SAFETY: в pre_exec вызываются только async-signal-safe системные вызовы.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent_pid {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn detach_child_on_parent_exit(_command: &mut Command) {}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn read_stderr(stderr: ChildStderr, tail: Arc<Mutex<VecDeque<String>>>) {
    let mut reader = BufReader::new(stderr);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        match reader.read_until(b'\n', &mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buffer).trim_end().to_owned();
                tracing::info!(target: "audio_server", "{line}");
                if let Ok(mut tail) = tail.lock() {
                    if tail.len() == STDERR_TAIL_LINES {
                        tail.pop_front();
                    }
                    tail.push_back(line.chars().take(STDERR_LINE_LIMIT).collect());
                }
            }
        }
    }
}

fn exit_details(status: std::process::ExitStatus, tail: &Arc<Mutex<VecDeque<String>>>) -> String {
    let details = tail
        .lock()
        .ok()
        .map(|tail| tail.iter().cloned().collect::<Vec<_>>().join(" | "))
        .unwrap_or_default();
    if details.is_empty() {
        format!("код выхода {status}")
    } else {
        format!("код выхода {status}; {details}")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("файл STT-модели не найден: {0}")]
    ModelMissing(String),
    #[error("audiocpp_server не найден. Установите audio.cpp в ~/zoky/runtime/audio")]
    NotFound,
    #[error("не удалось подобрать свободный порт: {0}")]
    Port(String),
    #[error("не удалось запустить audiocpp_server: {0}")]
    Spawn(String),
    #[error("audiocpp_server завершился до готовности: {0}")]
    Exited(String),
    #[error("audiocpp_server не запустился за {0} с")]
    Timeout(u64),
    #[error("не удалось проверить готовность audiocpp_server: {0}")]
    Health(String),
}
