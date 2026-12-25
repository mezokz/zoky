use std::env;
use std::fs;
use std::path::PathBuf;

use directories::BaseDirs;
use serde::{Deserialize, Serialize};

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
