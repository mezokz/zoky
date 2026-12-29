use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const RELEASES_URL: &str = "https://api.github.com/repos/ggml-org/llama.cpp/releases?per_page=10";
const LLAMA_SERVER_BINARY: &str = "llama-server";
const DOWNLOAD_ARCHIVE: &str = ".llama-server.tar.gz";

/// Скачивает официальный Linux-бинарник llama-server в `~/zoky/runtime`,
/// если его ещё нет ни в PATH, ни в локальной папке приложения.
pub async fn provision_llama_server(
    want_gpu: bool,
    progress: impl Fn(u64, Option<u64>),
) -> Result<PathBuf, String> {
    let runtime_dir = crate::config::runtime_dir()
        .map_err(|error| format!("Не удалось определить папку для llama-server: {error}"))?;
    let managed_binary = runtime_dir.join(LLAMA_SERVER_BINARY);

    if let Some(path) = crate::server::find_llama_server() {
        let managed = path == managed_binary;
        let backend_is_gpu = fs::read_to_string(runtime_dir.join(".backend"))
            .is_ok_and(|backend| backend.trim() == "vulkan");
        if !managed || !want_gpu || backend_is_gpu {
            return Ok(path);
        }
    }

    if !cfg!(target_os = "linux") {
        return Err(
            "llama-server не найден. Установите llama.cpp и добавьте llama-server в PATH"
                .to_owned(),
        );
    }

    let arch = match env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => {
            return Err(format!(
                "Автоматическая установка llama-server не поддерживается для архитектуры {other}. Установите llama.cpp вручную"
            ));
        }
    };

    let root = runtime_dir
        .parent()
        .ok_or_else(|| "Не удалось определить папку установки llama-server".to_owned())?;
    fs::create_dir_all(root)
        .map_err(|error| format!("Не удалось создать {}: {error}", root.display()))?;

    let client = reqwest::Client::builder()
        .user_agent("ZoKy/0.1")
        .build()
        .map_err(|error| format!("Не удалось создать HTTP-клиент: {error}"))?;

    let response = client
        .get(RELEASES_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| format!("Не удалось получить список релизов llama.cpp: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHub вернул ошибку HTTP {} при поиске llama-server",
            response.status()
        ));
    }
    let releases: Value = response
        .json()
        .await
        .map_err(|error| format!("Некорректный ответ GitHub о релизах llama.cpp: {error}"))?;
    let (asset_name, asset_url) = select_linux_asset(&releases, arch, want_gpu).map_err(
        |error| {
            if want_gpu {
                format!(
                    "{error}. Установите Vulkan/CUDA-сборку llama.cpp вручную или поставьте «Слои на GPU» = 0"
                )
            } else {
                error
            }
        },
    )?;

    let archive_path = root.join(DOWNLOAD_ARCHIVE);
    let part_path = root.join(format!("{DOWNLOAD_ARCHIVE}.part"));
    let _ = fs::remove_file(&archive_path);
    let _ = fs::remove_file(&part_path);

    let mut response = client
        .get(&asset_url)
        .send()
        .await
        .map_err(|error| format!("Не удалось начать загрузку {asset_name}: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Не удалось скачать {asset_name}: HTTP {}",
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
        .map_err(|error| format!("Ошибка загрузки {asset_name}: {error}"))?
    {
        file.write_all(&chunk)
            .map_err(|error| format!("Не удалось записать {asset_name}: {error}"))?;
        downloaded += chunk.len() as u64;
        if downloaded - last_reported >= 1024 * 1024 || total == Some(downloaded) {
            progress(downloaded, total);
            last_reported = downloaded;
        }
    }
    drop(file);

    if downloaded == 0 {
        let _ = fs::remove_file(&part_path);
        return Err("Скачанный архив llama-server пуст".to_owned());
    }
    if let Some(total) = total
        && downloaded < total
    {
        let _ = fs::remove_file(&part_path);
        return Err(format!(
            "Загрузка llama-server прервалась: скачано {downloaded} из {total} байт"
        ));
    }

    fs::rename(&part_path, &archive_path)
        .map_err(|error| format!("Не удалось сохранить архив llama-server: {error}"))?;

    let extract_dir = root.join(format!(".llama-server-extract-{}", std::process::id()));
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir)
        .map_err(|error| format!("Не удалось создать временную папку: {error}"))?;

    let result = (|| {
        extract_tar_gz(&archive_path, &extract_dir)?;
        let executable = find_file_named(&extract_dir, LLAMA_SERVER_BINARY)
            .ok_or_else(|| format!("В архиве {asset_name} не найден {LLAMA_SERVER_BINARY}"))?;
        let source_dir = executable
            .parent()
            .ok_or_else(|| "Не удалось определить папку llama-server".to_owned())?;

        replace_runtime_keep_audio(source_dir, &runtime_dir)?;

        let installed = runtime_dir.join(LLAMA_SERVER_BINARY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&installed)
                .map_err(|error| format!("Не удалось проверить llama-server: {error}"))?
                .permissions();
            permissions.set_mode(permissions.mode() | 0o111);
            fs::set_permissions(&installed, permissions)
                .map_err(|error| format!("Не удалось сделать llama-server исполняемым: {error}"))?;
        }
        let backend = if asset_name.contains("-vulkan-") {
            "vulkan"
        } else {
            "cpu"
        };
        fs::write(runtime_dir.join(".backend"), backend)
            .map_err(|error| format!("Не удалось сохранить тип сборки llama-server: {error}"))?;
        Ok::<PathBuf, String>(installed)
    })();

    let _ = fs::remove_file(&archive_path);
    if extract_dir.exists() {
        let _ = fs::remove_dir_all(&extract_dir);
    }
    result
}

/// Обновление llama-server не должно трогать отдельную установку audio.cpp:
/// у обоих свои libggml с одинаковыми именами, поэтому audio/ сохраняем.
fn replace_runtime_keep_audio(source_dir: &Path, runtime_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(runtime_dir)
        .map_err(|error| format!("Не удалось создать {}: {error}", runtime_dir.display()))?;
    for entry in fs::read_dir(runtime_dir)
        .map_err(|error| format!("Не удалось прочитать {}: {error}", runtime_dir.display()))?
    {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry.file_name() == "audio" {
            continue;
        }
        let path = entry.path();
        let result = if path.is_dir() {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        result.map_err(|error| {
            format!(
                "Не удалось заменить старую установку {}: {error}",
                runtime_dir.display()
            )
        })?;
    }
    for entry in fs::read_dir(source_dir)
        .map_err(|error| format!("Не удалось прочитать {}: {error}", source_dir.display()))?
    {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        if name == "audio" {
            continue;
        }
        fs::rename(entry.path(), runtime_dir.join(name))
            .map_err(|error| format!("Не удалось установить llama-server: {error}"))?;
    }
    Ok(())
}

fn select_linux_asset(
    releases: &Value,
    arch: &str,
    want_gpu: bool,
) -> Result<(String, String), String> {
    let suffix = if want_gpu {
        format!("-bin-ubuntu-vulkan-{arch}.tar.gz")
    } else {
        format!("-bin-ubuntu-{arch}.tar.gz")
    };
    let releases = releases
        .as_array()
        .ok_or_else(|| "GitHub вернул не список релизов".to_owned())?;
    for release in releases {
        if release.get("draft").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(assets) = release.get("assets").and_then(Value::as_array) else {
            continue;
        };
        for asset in assets {
            let Some(name) = asset.get("name").and_then(Value::as_str) else {
                continue;
            };
            if !name.starts_with("llama-") || !name.ends_with(&suffix) {
                continue;
            }
            let Some(url) = asset.get("browser_download_url").and_then(Value::as_str) else {
                continue;
            };
            return Ok((name.to_owned(), url.to_owned()));
        }
    }
    Err(format!(
        "В релизах llama.cpp не найден бинарник для Linux/{arch}"
    ))
}

fn extract_tar_gz(archive: &Path, destination: &Path) -> Result<(), String> {
    let mut last_error = None;
    for tool in ["tar", "bsdtar"] {
        match Command::new(tool)
            .arg("-xzf")
            .arg(archive)
            .arg("-C")
            .arg(destination)
            .status()
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => last_error = Some(format!("{tool} завершился с кодом {status}")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => last_error = Some(format!("{tool}: {error}")),
        }
    }
    Err(format!(
        "Не удалось распаковать архив llama-server: {}",
        last_error.unwrap_or_else(|| "tar не найден".to_owned())
    ))
}

fn find_file_named(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|value| value.to_str()) == Some(name) {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_file_named(&path, name)
        {
            return Some(found);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::select_linux_asset;
    use serde_json::json;

    #[test]
    fn selects_plain_ubuntu_asset_not_vulkan_or_cuda() {
        let releases = json!([{
            "draft": false,
            "assets": [
                {"name": "llama-b1-bin-ubuntu-vulkan-x64.tar.gz", "browser_download_url": "vulkan"},
                {"name": "llama-b1-bin-ubuntu-cuda-13.5-x64.tar.gz", "browser_download_url": "cuda"},
                {"name": "llama-b1-bin-ubuntu-x64.tar.gz", "browser_download_url": "plain"}
            ]
        }]);
        let (name, url) = select_linux_asset(&releases, "x64", false).expect("asset");
        assert_eq!(name, "llama-b1-bin-ubuntu-x64.tar.gz");
        assert_eq!(url, "plain");
    }

    #[test]
    fn selects_vulkan_asset_when_gpu_is_requested() {
        let releases = json!([{
            "draft": false,
            "assets": [
                {"name": "llama-b1-bin-ubuntu-x64.tar.gz", "browser_download_url": "cpu"},
                {"name": "llama-b1-bin-ubuntu-vulkan-x64.tar.gz", "browser_download_url": "vulkan"}
            ]
        }]);
        let (name, url) = select_linux_asset(&releases, "x64", true).expect("asset");
        assert_eq!(name, "llama-b1-bin-ubuntu-vulkan-x64.tar.gz");
        assert_eq!(url, "vulkan");
    }
}
