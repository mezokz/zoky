use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Runs `git pull --ff-only` in the directory with ZoKy sources.
pub fn git_pull() -> Result<String, String> {
    let dir = project_dir()?;
    let output = run(Command::new("git")
        .arg("-C")
        .arg(&dir)
        .args(["pull", "--ff-only"]))?;
    if output.contains("Already up to date") {
        Ok("Обновлений нет — репозиторий актуален.".to_owned())
    } else {
        Ok("Обновление скачано.".to_owned())
    }
}

/// Installs the application using the repository's `install.sh`.
pub fn install_binary() -> Result<String, String> {
    let dir = project_dir()?;
    let mut command = Command::new("bash");
    command.arg("install.sh").current_dir(&dir);
    run(&mut command)?;
    Ok("Установлено: ~/.local/bin/zoky".to_owned())
}

/// Finds the checkout containing the ZoKy sources. The installed binary lives
/// in `~/.local/bin`, so the repository is looked up near the current
/// directory, near the executable and in the usual `~/zoky` locations.
fn project_dir() -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    if let Ok(cwd) = env::current_dir() {
        collect_ancestors(&cwd, &mut candidates);
    }
    if let Ok(exe) = env::current_exe() {
        collect_ancestors(&exe, &mut candidates);
    }
    if let Some(home) = home_dir() {
        candidates.push(home.join("zoky"));
        candidates.push(home.join("zoky").join("zoky"));
    }
    candidates
        .into_iter()
        .find(|dir| is_zoky_repo(dir))
        .ok_or_else(|| "Не удалось найти папку с исходниками ZoKy (Cargo.toml и .git).".to_owned())
}

fn collect_ancestors(path: &Path, out: &mut Vec<PathBuf>) {
    let start = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };
    for dir in start.into_iter().flat_map(Path::ancestors) {
        out.push(dir.to_path_buf());
    }
}

fn is_zoky_repo(dir: &Path) -> bool {
    if !dir.join(".git").exists() {
        return false;
    }
    fs::read_to_string(dir.join("Cargo.toml"))
        .map(|manifest| manifest.contains("name = \"zoky-app\""))
        .unwrap_or(false)
}

fn home_dir() -> Option<PathBuf> {
    env::var_os("HOME").map(PathBuf::from)
}

fn run(command: &mut Command) -> Result<String, String> {
    prepend_cargo_path(command);
    let output = command
        .output()
        .map_err(|error| format!("Не удалось запустить команду: {error}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");
    if output.status.success() {
        Ok(combined)
    } else {
        Err(format!(
            "Команда завершилась с ошибкой:\n{}",
            tail(combined.trim(), 1500)
        ))
    }
}

fn prepend_cargo_path(command: &mut Command) {
    let Some(home) = home_dir() else {
        return;
    };
    let cargo_bin = home.join(".cargo").join("bin");
    if !cargo_bin.is_dir() {
        return;
    }
    let mut paths = vec![cargo_bin];
    if let Some(existing) = env::var_os("PATH") {
        paths.extend(env::split_paths(&existing));
    }
    if let Ok(joined) = env::join_paths(paths) {
        command.env("PATH", joined);
    }
}

fn tail(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let skip = text.chars().count() - limit;
    text.chars().skip(skip).collect()
}
