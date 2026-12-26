use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub local: LocalSettings,
}

impl Settings {
    pub fn load() -> Result<Self, ConfigError> {
        let path = settings_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|error| ConfigError::Read(format!("{}: {error}", path.display())))?;
        toml::from_str(&raw).map_err(|error| ConfigError::Parse(error.to_string()))
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        let path = settings_path()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)
                .map_err(|error| ConfigError::Write(format!("{}: {error}", dir.display())))?;
        }
        let raw =
            toml::to_string_pretty(self).map_err(|error| ConfigError::Write(error.to_string()))?;
        fs::write(&path, raw)
            .map_err(|error| ConfigError::Write(format!("{}: {error}", path.display())))
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.local.model_path.trim().is_empty() {
            return Err(ConfigError::Invalid(
                "Укажите путь к файлу модели (.gguf)".to_owned(),
            ));
        }
        if self.local.context_size == 0 {
            return Err(ConfigError::Invalid(
                "Размер контекста должен быть больше нуля".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    pub model_path: String,
    pub gpu_layers: u32,
    pub context_size: u32,
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            model_path: String::new(),
            gpu_layers: 0,
            context_size: 4096,
        }
    }
}

fn settings_path() -> Result<PathBuf, ConfigError> {
    let base_dirs = BaseDirs::new().ok_or(ConfigError::NoHome)?;
    Ok(base_dirs.config_dir().join("zoky").join("settings.toml"))
}

/// Папка с моделями GGUF рядом с исполняемым файлом программы.
pub fn models_dir() -> Result<PathBuf, ConfigError> {
    let exe = env::current_exe().map_err(|error| {
        ConfigError::Read(format!("не удалось определить путь к программе: {error}"))
    })?;
    Ok(exe
        .parent()
        .map(|parent| parent.join("models"))
        .unwrap_or_else(|| exe.join("models")))
}

/// Создаёт папку с моделями рядом с программой, если её ещё нет.
pub fn ensure_models_dir() -> Result<PathBuf, ConfigError> {
    let dir = models_dir()?;
    fs::create_dir_all(&dir)
        .map_err(|error| ConfigError::Write(format!("{}: {error}", dir.display())))?;
    Ok(dir)
}

/// Статический лок для предотвращения одновременного скачивания модели.
static PROVISION_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();

fn provision_lock() -> &'static AsyncMutex<()> {
    PROVISION_LOCK.get_or_init(|| AsyncMutex::new(()))
}

/// Асинхронная provisioning-сущность: скачивает модель на первый запуск
/// и возвращает путь к файлу модели. Вызыватель отвечает за обновление настроек.
pub async fn provision_default_model() -> Result<PathBuf, String> {
    // Гарантируем, что папка с моделями существует.
    ensure_models_dir().map_err(|e| format!("Failed to ensure models dir: {e}"))?;

    let models_dir = models_dir().map_err(|e| format!("Failed to get models dir: {e}"))?;
    let final_path = models_dir.join("default-zoky-model.gguf");
    let part_path = models_dir.join("default-zoky-model.gguf.part");

    // Блокируем одновременный вызов из нескольких потоков/экземпляров.
    let _guard = provision_lock().lock().await;

    // Повторно проверяем наличие файла уже внутри лока, так как другой
    // поток мог скачать его, пока мы ждали лок.
    if final_path.exists() {
        return Ok(final_path);
    }

    // URL модели с Hugging Face
    const MODEL_URL: &str = "https://huggingface.co/Vikhrmodels/QVikhr-3-1.7B-Instruction-noreasoning-GGUF/resolve/main/QVikhr-3-1.7B-Instruction-noreasoning-Q8_0.gguf?download=true";

    let client = reqwest::Client::new();

    // Скачиваем в .part файл (stream to temp file)
    let mut response = client.get(MODEL_URL).send().await.map_err(|e| format!("Failed to start download: {e}"))?;

    if !response.status().is_success() {
        let _ = fs::remove_file(&part_path);
        return Err(format!("HTTP error: {}", response.status()));
    }

    // Стримим тело ответа в .part файл
    let mut file = match fs::File::create(&part_path) {
        Ok(f) => f,
        Err(e) => {
            let _ = fs::remove_file(&part_path);
            return Err(format!("Failed to create .part file: {e}"));
        }
    };

    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if let Err(e) = file.write_all(&chunk) {
                    let _ = fs::remove_file(&part_path);
                    return Err(format!("Write error: {e}"));
                }
            }
            Ok(None) => break,
            Err(e) => {
                let _ = fs::remove_file(&part_path);
                return Err(format!("Chunk error: {e}"));
            }
        }
    }

    // Закрываем файл (сбрасываем буферы)
    drop(file);

    // Проверяем, что .part файл не пустой
    let part_metadata = fs::metadata(&part_path).map_err(|e| format!("Failed to read .part metadata: {e}"))?;
    if part_metadata.len() == 0 {
        let _ = fs::remove_file(&part_path);
        return Err("Downloaded model file is empty".to_owned());
    }

    // Атомарная переименовка: .part → final filename
    fs::rename(&part_path, &final_path).map_err(|e| format!("Failed to rename .part to final: {e}"))?;

    Ok(final_path)
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("не удалось определить каталог конфигурации")]
    NoHome,
    #[error("не удалось прочитать настройки: {0}")]
    Read(String),
    #[error("не удалось сохранить настройки: {0}")]
    Write(String),
    #[error("файл настроек повреждён: {0}")]
    Parse(String),
    #[error("некорректные настройки: {0}")]
    Invalid(String),
}
