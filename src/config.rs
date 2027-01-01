use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use directories::BaseDirs;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

pub const DEFAULT_MODEL_FILENAME: &str = "default-zoky-model.gguf";
pub const DEFAULT_MODEL_URL: &str = "https://huggingface.co/Vikhrmodels/QVikhr-3-1.7B-Instruction-noreasoning-GGUF/resolve/main/QVikhr-3-1.7B-Instruction-noreasoning-Q8_0.gguf?download=true";
pub const STT_MODEL_FILENAME: &str = "defaultSTT-zoky-model.gguf";
pub const STT_MODEL_URL: &str = "https://huggingface.co/amx-community/TinyASR-GGUF/resolve/main/tinyasr-en-ru-uk-q4_0.gguf?download=true";
pub const MODEL_INSTALL_CANCELLED: &str = "Установка модели отменена";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Команда или название файлового менеджера; пусто — системный.
    /// Стоит перед `local`, чтобы TOML записал поле выше таблицы.
    pub file_manager: String,
    /// Имя браузера в PATH. Пустое поле оставляет системный браузер.
    pub browser: String,
    /// Имя терминала в PATH. Пустое поле включает автоматический выбор.
    pub terminal: String,
    /// Источник PulseAudio/PipeWire; пусто — системный по умолчанию.
    pub microphone: String,
    /// Путь к модели STT; пусто — стандартная модель в `~/zoky/models`.
    pub stt_model_path: String,
    pub local: LocalSettings,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            file_manager: String::new(),
            browser: String::new(),
            terminal: String::new(),
            microphone: String::new(),
            stt_model_path: default_stt_model_path()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            local: LocalSettings::default(),
        }
    }
}

impl Settings {
    pub fn load() -> Result<Self, ConfigError> {
        let path = settings_path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|error| ConfigError::Read(format!("{}: {error}", path.display())))?;
        let mut settings: Self =
            toml::from_str(&raw).map_err(|error| ConfigError::Parse(error.to_string()))?;
        settings.normalize();
        Ok(settings)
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
        if self.local.disabled {
            return Ok(());
        }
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

    pub fn normalize(&mut self) {
        self.browser = self.browser.trim().to_owned();
        self.terminal = self.terminal.trim().to_owned();
        if self.stt_model_path.trim().is_empty()
            && let Ok(path) = default_stt_model_path()
        {
            self.stt_model_path = path.to_string_lossy().into_owned();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LocalSettings {
    pub disabled: bool,
    pub thinking: bool,
    pub model_path: String,
    pub gpu_layers: u32,
    pub context_size: u32,
}

impl Default for LocalSettings {
    fn default() -> Self {
        Self {
            disabled: false,
            thinking: false,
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

/// Папка с моделями GGUF: `~/zoky/models`.
pub fn models_dir() -> Result<PathBuf, ConfigError> {
    let base_dirs = BaseDirs::new().ok_or(ConfigError::NoHome)?;
    Ok(base_dirs.home_dir().join("zoky").join("models"))
}

/// Путь, куда устанавливается стандартная модель.
pub fn default_model_path() -> Result<PathBuf, ConfigError> {
    Ok(models_dir()?.join(DEFAULT_MODEL_FILENAME))
}

/// Путь, куда устанавливается стандартная модель STT.
pub fn default_stt_model_path() -> Result<PathBuf, ConfigError> {
    Ok(models_dir()?.join(STT_MODEL_FILENAME))
}

/// Папка, куда приложение устанавливает свой llama-server.
pub fn runtime_dir() -> Result<PathBuf, ConfigError> {
    let base_dirs = BaseDirs::new().ok_or(ConfigError::NoHome)?;
    Ok(base_dirs.home_dir().join("zoky").join("runtime"))
}

/// Старый каталог моделей: `<папка исполняемого файла>/models`.
pub fn legacy_models_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("models"))
}

/// Переносит модель из старого каталога рядом с бинарником в `~/zoky/models`
/// и обновляет путь в настройках. Возвращает `true`, если настройки изменены.
pub fn migrate_legacy_model_paths(settings: &mut Settings) -> Result<bool, ConfigError> {
    let Some(old_dir) = legacy_models_dir() else {
        return Ok(false);
    };
    let new_dir = models_dir()?;
    let changed = migrate_model_paths_from(settings, &old_dir, &new_dir)?;
    if changed {
        settings.save()?;
    }
    Ok(changed)
}

fn migrate_model_paths_from(
    settings: &mut Settings,
    old_dir: &Path,
    new_dir: &Path,
) -> Result<bool, ConfigError> {
    let configured = settings.local.model_path.trim();
    if configured.is_empty() {
        return Ok(false);
    }

    let old_path = Path::new(configured);
    let is_legacy = old_path.parent() == Some(old_dir)
        || old_path
            .parent()
            .and_then(|parent| parent.canonicalize().ok())
            .zip(old_dir.canonicalize().ok())
            .is_some_and(|(parent, old_dir)| parent == old_dir);
    if !is_legacy {
        return Ok(false);
    }

    let Some(file_name) = old_path.file_name() else {
        return Ok(false);
    };
    let new_path = new_dir.join(file_name);

    if old_path.is_file() && !new_path.exists() {
        fs::create_dir_all(new_dir)
            .map_err(|error| ConfigError::Write(format!("{}: {error}", new_dir.display())))?;
        move_file(old_path, &new_path)?;
    }

    let new_value = new_path.to_string_lossy().into_owned();
    if settings.local.model_path == new_value {
        return Ok(false);
    }
    settings.local.model_path = new_value;
    Ok(true)
}

fn move_file(from: &Path, to: &Path) -> Result<(), ConfigError> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(rename_error) => {
            // Между разными файловыми системами rename не работает: копируем
            // файл и только после успешного копирования удаляем исходный.
            fs::copy(from, to).map_err(|copy_error| {
                ConfigError::Write(format!(
                    "не удалось перенести {} в {}: {rename_error}; {copy_error}",
                    from.display(),
                    to.display()
                ))
            })?;
            fs::remove_file(from).map_err(|error| {
                ConfigError::Write(format!(
                    "не удалось удалить старый файл {}: {error}",
                    from.display()
                ))
            })?;
            Ok(())
        }
    }
}

/// Создаёт папку с моделями, если её ещё нет.
pub fn ensure_models_dir() -> Result<PathBuf, ConfigError> {
    let dir = models_dir()?;
    fs::create_dir_all(&dir)
        .map_err(|error| ConfigError::Write(format!("{}: {error}", dir.display())))?;
    Ok(dir)
}

/// Скачивает стандартную модель в `~/zoky/models`. Поддерживает отмену и
/// сообщает прогресс через callback (скачано байт, всего байт).
pub async fn provision_default_model(
    cancel: &AtomicBool,
    cancel_notify: &Notify,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    let models_dir = ensure_models_dir()
        .map_err(|error| format!("Не удалось создать папку моделей: {error}"))?;
    let final_path = models_dir.join(DEFAULT_MODEL_FILENAME);
    download_model_file(
        DEFAULT_MODEL_URL,
        &final_path,
        cancel,
        cancel_notify,
        progress,
    )
    .await
}

/// Скачивает стандартную модель STT в `~/zoky/models`.
pub async fn provision_stt_model(
    cancel: &AtomicBool,
    cancel_notify: &Notify,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    ensure_models_dir().map_err(|error| format!("Не удалось создать папку моделей: {error}"))?;
    let final_path = default_stt_model_path()
        .map_err(|error| format!("Не удалось определить путь STT-модели: {error}"))?;
    download_model_file(STT_MODEL_URL, &final_path, cancel, cancel_notify, progress).await
}

async fn download_model_file(
    url: &str,
    final_path: &Path,
    cancel: &AtomicBool,
    cancel_notify: &Notify,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    let mut part_os = final_path.as_os_str().to_os_string();
    part_os.push(".part");
    let part_path = PathBuf::from(part_os);

    if let Ok(meta) = fs::metadata(&final_path)
        && meta.is_file()
        && meta.len() > 0
    {
        progress(meta.len(), Some(meta.len()));
        return Ok(final_path.to_path_buf());
    }

    if cancel.load(Ordering::SeqCst) {
        return Err(MODEL_INSTALL_CANCELLED.to_owned());
    }

    let client = reqwest::Client::builder()
        .user_agent("ZoKy/0.1")
        .build()
        .map_err(|error| format!("Не удалось создать HTTP-клиент: {error}"))?;

    let mut response = tokio::select! {
        _ = cancel_notify.notified() => {
            let _ = fs::remove_file(&part_path);
            return Err(MODEL_INSTALL_CANCELLED.to_owned());
        }
        result = client.get(url).send() => {
            result.map_err(|error| format!("Не удалось начать загрузку модели: {error}"))?
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        let _ = fs::remove_file(&part_path);
        return Err(format!("Сервер моделей вернул ошибку HTTP {status}"));
    }

    let total = response.content_length();
    let mut file = fs::File::create(&part_path)
        .map_err(|error| format!("Не удалось создать файл загрузки: {error}"))?;
    let mut downloaded: u64 = 0;
    let mut last_reported: u64 = 0;

    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(MODEL_INSTALL_CANCELLED.to_owned());
        }

        let chunk = tokio::select! {
            _ = cancel_notify.notified() => {
                drop(file);
                let _ = fs::remove_file(&part_path);
                return Err(MODEL_INSTALL_CANCELLED.to_owned());
            }
            result = response.chunk() => {
                result.map_err(|error| format!("Ошибка загрузки модели: {error}"))?
            }
        };

        let Some(chunk) = chunk else {
            break;
        };
        if let Err(error) = file.write_all(&chunk) {
            drop(file);
            let _ = fs::remove_file(&part_path);
            return Err(format!("Не удалось записать модель на диск: {error}"));
        }
        downloaded += chunk.len() as u64;
        if downloaded - last_reported >= 1024 * 1024 || total == Some(downloaded) {
            progress(downloaded, total);
            last_reported = downloaded;
        }
    }

    drop(file);

    if downloaded == 0 {
        let _ = fs::remove_file(&part_path);
        return Err("Скачанный файл модели пуст".to_owned());
    }
    if let Some(total) = total
        && downloaded < total
    {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "Загрузка прервалась: скачано {downloaded} из {total} байт"
        ));
    }

    if cancel.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&part_path);
        return Err(MODEL_INSTALL_CANCELLED.to_owned());
    }

    fs::rename(&part_path, final_path)
        .map_err(|error| format!("Не удалось сохранить файл модели: {error}"))?;
    progress(downloaded, Some(downloaded));
    Ok(final_path.to_path_buf())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_defaults_to_system_and_survives_toml_round_trip() {
        let legacy = "[local]\nmodel_path = \"old.gguf\"";
        let mut settings: Settings = toml::from_str(legacy).unwrap();
        assert!(settings.browser.is_empty());
        settings.browser = "mullvad-browser".to_owned();
        settings.terminal = "konsole".to_owned();
        let serialized = toml::to_string(&settings).unwrap();
        assert_eq!(
            toml::from_str::<Settings>(&serialized).unwrap().browser,
            "mullvad-browser"
        );
        assert_eq!(
            toml::from_str::<Settings>(&serialized).unwrap().terminal,
            "konsole"
        );
    }

    #[test]
    fn models_dir_is_home_zoky_models() {
        let base_dirs = BaseDirs::new().expect("home dir");
        assert_eq!(
            models_dir().expect("models dir"),
            base_dirs.home_dir().join("zoky").join("models")
        );
    }

    #[test]
    fn migrates_model_from_legacy_executable_models_dir() {
        let unique = format!(
            "zoky-migration-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time")
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let old_dir = root.join("target/debug/models");
        let new_dir = root.join("home/zoky/models");
        fs::create_dir_all(&old_dir).expect("old models dir");
        let old_path = old_dir.join(DEFAULT_MODEL_FILENAME);
        fs::write(&old_path, b"model").expect("legacy model file");

        let mut settings = Settings::default();
        settings.local.model_path = old_path.to_string_lossy().into_owned();

        let changed = migrate_model_paths_from(&mut settings, &old_dir, &new_dir)
            .expect("migration should succeed");
        let new_path = new_dir.join(DEFAULT_MODEL_FILENAME);

        assert!(changed);
        assert_eq!(settings.local.model_path, new_path.to_string_lossy());
        assert!(new_path.is_file());
        assert!(!old_path.exists());

        let _ = fs::remove_dir_all(root);
    }
}
