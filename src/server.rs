use std::collections::VecDeque;
use std::env;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{Instant, sleep};

pub const LOCAL_MODEL_ID: &str = "zoky";
const STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const STDERR_TAIL_LINES: usize = 20;
const STDERR_LINE_LIMIT: usize = 400;
/// 99 is the usual "offload every layer" value in guides and configs.
const ALL_GPU_LAYERS: u32 = 99;
/// Headroom after automatic fitting; the rest is left for the desktop and
/// other Vulkan clients that may allocate while the server is running.
const GPU_FIT_MARGIN_MIB: u32 = 256;

fn gpu_memory_error(details: &str) -> bool {
    let details = details.to_ascii_lowercase();
    details.contains("outofdevicememory")
        || details.contains("out of device memory")
        || details.contains("cuda_error_out_of_memory")
        || details.contains("cuda error: out of memory")
}

pub struct LlamaServer {
    child: Option<Child>,
    base_url: String,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl LlamaServer {
    pub async fn start(
        model_path: &Path,
        gpu_layers: u32,
        context_size: u32,
    ) -> Result<Self, ServerError> {
        let auto_layers = gpu_layers >= ALL_GPU_LAYERS;
        match Self::start_once(model_path, gpu_layers, context_size, auto_layers).await {
            Err(ServerError::Exited(details))
                if gpu_layers > 0 && !auto_layers && gpu_memory_error(&details) =>
            {
                tracing::warn!(
                    gpu_layers,
                    "insufficient GPU memory, retrying with automatic layer fitting"
                );
                Self::start_once(model_path, gpu_layers, context_size, true).await
            }
            result => result,
        }
    }

    async fn start_once(
        model_path: &Path,
        gpu_layers: u32,
        context_size: u32,
        auto_layers: bool,
    ) -> Result<Self, ServerError> {
        if !model_path.is_file() {
            return Err(ServerError::ModelMissing(model_path.display().to_string()));
        }

        let llama_server = find_llama_server().ok_or(ServerError::NotFound)?;

        if gpu_layers > 0 {
            match gpu_offloading_available(&llama_server) {
                Ok(true) => {}
                Ok(false) => return Err(ServerError::GpuUnavailable(gpu_layers)),
                Err(error) => return Err(ServerError::GpuCheck(error)),
            }
        }

        let port = free_port().map_err(ServerError::Port)?;
        let stderr_tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));

        let mut command = Command::new(&llama_server);
        configure_library_path(&mut command, &llama_server);
        detach_child_on_parent_exit(&mut command);
        command
            .arg("--model")
            .arg(model_path)
            .arg("--host")
            .arg("127.0.0.1")
            .arg("--port")
            .arg(port.to_string())
            .arg("--n-gpu-layers")
            .arg(if auto_layers {
                "auto".to_owned()
            } else {
                gpu_layers.to_string()
            });
        if auto_layers {
            // Offloading fewer layers halves generation speed; fit as many as
            // actually fit instead of retrying with a reduced layer count.
            command
                .arg("--fit")
                .arg("on")
                .arg("--fit-target")
                .arg(GPU_FIT_MARGIN_MIB.to_string());
        }
        command
            .arg("--ctx-size")
            .arg(context_size.to_string())
            .arg("--alias")
            .arg(LOCAL_MODEL_ID)
            .arg("--jinja")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ServerError::NotFound
            } else {
                ServerError::Spawn(error.to_string())
            }
        })?;
        let mut child = ChildGuard { child: Some(child) };
        if let Some(stderr) = child.child.as_mut().and_then(|child| child.stderr.take()) {
            let tail = Arc::clone(&stderr_tail);
            std::thread::spawn(move || read_stderr(stderr, tail));
        }

        let health_client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .map_err(|error| ServerError::Health(error.to_string()))?;
        let health_url = format!("http://127.0.0.1:{port}/health");
        let deadline = Instant::now() + STARTUP_TIMEOUT;

        loop {
            if let Some(process) = child.child.as_mut() {
                match process.try_wait() {
                    Ok(Some(status)) => {
                        return Err(ServerError::Exited(exit_details(status, &stderr_tail)));
                    }
                    Ok(None) => {}
                    Err(error) => return Err(ServerError::Health(error.to_string())),
                }
            }

            let ready = health_client
                .get(&health_url)
                .send()
                .await
                .is_ok_and(|response| response.status().is_success());
            if ready {
                let process = child.child.take().ok_or_else(|| {
                    ServerError::Health("процесс неожиданно завершился".to_owned())
                })?;
                return Ok(Self {
                    child: Some(process),
                    base_url: format!("http://127.0.0.1:{port}/v1"),
                    stderr_tail: Arc::clone(&stderr_tail),
                });
            }

            if Instant::now() >= deadline {
                return Err(ServerError::Timeout(STARTUP_TIMEOUT.as_secs()));
            }
            sleep(HEALTH_POLL_INTERVAL).await;
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Checks that the server process is still running, reaping it if it has exited.
    pub fn check_alive(&mut self) -> Result<(), ServerError> {
        let Some(process) = self.child.as_mut() else {
            return Err(ServerError::Stopped("процесс уже завершён".to_owned()));
        };
        match process.try_wait() {
            Ok(None) => Ok(()),
            Ok(Some(status)) => {
                let details = exit_details(status, &self.stderr_tail);
                self.child.take();
                Err(ServerError::Stopped(details))
            }
            Err(error) => Err(ServerError::Health(error.to_string())),
        }
    }

    pub fn stop(mut self) {
        self.terminate();
    }

    fn terminate(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for LlamaServer {
    fn drop(&mut self) {
        self.terminate();
    }
}

struct ChildGuard {
    child: Option<Child>,
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Не даёт `llama-server` пережить родительский процесс: если приложение
/// завершится аварийно (SIGKILL, Ctrl+C в `cargo tauri dev`), ядро пришлёт
/// дочернему процессу SIGTERM. Иначе такие процессы остаются висеть, занимают
/// VRAM/RAM и следующие запуски падают с `failed to create context`.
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
            // Родитель мог умереть между fork и prctl.
            if libc::getppid() != parent_pid {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn detach_child_on_parent_exit(_command: &mut Command) {}

fn free_port() -> Result<u16, String> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|error| error.to_string())?;
    listener
        .local_addr()
        .map(|address| address.port())
        .map_err(|error| error.to_string())
}

/// llama-server отдаёт слои на GPU только если `--list-devices` показывает
/// хотя бы одно устройство. Иначе `gpu_layers > 0` гарантированно упадёт с
/// `common_init_: failed to create context with model` ещё до запуска сервера.
fn gpu_offloading_available(llama_server: &Path) -> Result<bool, String> {
    let mut command = Command::new(llama_server);
    configure_library_path(&mut command, llama_server);
    let output = command
        .arg("--list-devices")
        .output()
        .map_err(|error| error.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    Ok(device_section_has_entries(&stdout) || device_section_has_entries(&stderr))
}

/// В выводе `--list-devices` строки устройств идут с отступом сразу после
/// заголовка "Available devices:".
fn device_section_has_entries(text: &str) -> bool {
    let mut in_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "Available devices:" {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if trimmed.is_empty() || trimmed == "(none)" {
            continue;
        }
        if line.starts_with(|c: char| c.is_whitespace()) {
            return true;
        }
        break;
    }
    false
}

/// Ищет llama-server в переменной окружения, локальной установке приложения,
/// рядом с бинарником и затем в PATH.
pub fn find_llama_server() -> Option<PathBuf> {
    if let Some(value) = env::var_os("ZOKY_LLAMA_SERVER") {
        let path = PathBuf::from(value);
        if is_executable(&path) {
            return Some(path);
        }
    }

    if let Ok(runtime_dir) = crate::config::runtime_dir() {
        let path = runtime_dir.join("llama-server");
        if is_executable(&path) {
            return Some(path);
        }
    }

    if let Ok(executable) = env::current_exe()
        && let Some(parent) = executable.parent()
    {
        let path = parent.join("llama-server");
        if is_executable(&path) {
            return Some(path);
        }
    }

    let paths = env::var_os("PATH")?;
    env::split_paths(&paths)
        .map(|dir| dir.join("llama-server"))
        .find(|path| is_executable(path))
}

pub fn llama_server_available() -> bool {
    find_llama_server().is_some()
}

#[cfg(target_os = "linux")]
fn configure_library_path(command: &mut Command, executable: &Path) {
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

#[cfg(not(target_os = "linux"))]
fn configure_library_path(_command: &mut Command, _executable: &Path) {}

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
                tracing::info!(target: "llama_server", "{line}");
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

fn exit_details(status: ExitStatus, tail: &Arc<Mutex<VecDeque<String>>>) -> String {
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
pub enum ServerError {
    #[error("файл модели не найден: {0}")]
    ModelMissing(String),
    #[error(
        "GPU недоступен: запрошено слоёв — {0}, но llama-server не нашёл ни одного GPU-устройства. Установите Vulkan/CUDA-сборку llama.cpp (или укажите её через ZOKY_LLAMA_SERVER), либо поставьте «Слои на GPU» = 0"
    )]
    GpuUnavailable(u32),
    #[error(
        "не удалось проверить GPU-устройства llama-server: {0}. Поставьте «Слои на GPU» = 0 или используйте Vulkan/CUDA-сборку llama.cpp"
    )]
    GpuCheck(String),
    #[error("llama-server не найден. Установите llama.cpp и добавьте llama-server в PATH")]
    NotFound,
    #[error("не удалось подобрать свободный порт: {0}")]
    Port(String),
    #[error("не удалось запустить llama-server: {0}")]
    Spawn(String),
    #[error("llama-server завершился до готовности: {0}")]
    Exited(String),
    #[error("llama-server завершился после запуска: {0}")]
    Stopped(String),
    #[error("локальная модель не загрузилась за {0} с")]
    Timeout(u64),
    #[error("не удалось проверить готовность llama-server: {0}")]
    Health(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_exit_of_a_previously_ready_process() {
        let mut child = Command::new("false").spawn().unwrap();
        assert!(!child.wait().unwrap().success());
        let mut server = LlamaServer {
            child: Some(child),
            base_url: "stub".to_owned(),
            stderr_tail: Arc::new(Mutex::new(VecDeque::new())),
        };
        assert!(matches!(server.check_alive(), Err(ServerError::Stopped(_))));
        assert!(server.child.is_none());
    }

    #[test]
    fn none_placeholder_is_not_a_device() {
        assert!(!device_section_has_entries(
            "Available devices:\n  (none)\n"
        ));
    }

    #[test]
    fn listed_device_is_detected() {
        assert!(device_section_has_entries(
            "Available devices:\n  Vulkan0: NVIDIA GeForce GTX 1060\n"
        ));
    }
}
