use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use zoky_app::apps::InstalledApp;
use zoky_app::brain::request_parts;

const TERMINALS: &[&str] = &[
    "x-terminal-emulator",
    "xfce4-terminal",
    "qterminal",
    "gnome-terminal",
    "konsole",
    "mate-terminal",
    "lxterminal",
    "xterm",
    "kitty",
    "alacritty",
];

pub fn is_terminal(target: &str) -> bool {
    matches!(
        target.to_lowercase().as_str(),
        "терминал" | "консоль" | "terminal" | "эмулятор терминала"
    )
}

pub(crate) fn find_executable(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    find_executable_in(name, &path)
}

pub(crate) fn find_executable_in(name: &str, path: &OsStr) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let cwd = env::current_dir().ok();
    env::split_paths(path)
        .filter_map(|dir| {
            if dir.is_absolute() {
                Some(dir.join(name))
            } else {
                Some(cwd.as_ref()?.join(dir).join(name))
            }
        })
        .find(|candidate| {
            candidate.metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
}

pub fn launch_terminal() -> Result<(), String> {
    launch_terminal_with("", find_executable, |path| {
        spawn(Command::new(path), "терминал")
    })
}

pub fn terminal_path(name: &str) -> Result<PathBuf, String> {
    terminal_path_with(name, find_executable)
}

fn terminal_path_with(
    name: &str,
    find: impl FnOnce(&str) -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    executable_path_with(name, "терминала", find)
}

pub fn launch_configured_terminal(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return launch_terminal();
    }
    spawn(Command::new(terminal_path(name)?), name)
}

fn launch_terminal_with(
    configured: &str,
    find: impl Fn(&str) -> Option<PathBuf>,
    mut launch: impl FnMut(&Path) -> Result<(), String>,
) -> Result<(), String> {
    if !configured.is_empty() {
        return launch(&executable_path_with(configured, "терминала", &find)?);
    }
    let mut error = None;
    for name in TERMINALS {
        if let Some(path) = find(name) {
            match launch(&path) {
                Ok(()) => return Ok(()),
                Err(message) => error = Some(message),
            }
        }
    }
    Err(error.unwrap_or_else(|| "В PATH не найден ни один эмулятор терминала.".to_owned()))
}

pub fn is_browser(target: &str) -> bool {
    matches!(
        target.to_lowercase().as_str(),
        "браузер" | "browser" | "веб-браузер"
    )
}

fn browser_path_with(
    name: &str,
    find: impl FnOnce(&str) -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    if name.is_empty()
        || name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
        || matches!(name, "." | "..")
    {
        return Err("Укажите имя исполняемого файла браузера без пути и аргументов.".to_owned());
    }
    find(name)
        .ok_or_else(|| format!("Браузер «{name}» не найден в PATH. Проверьте имя и установку."))
}

pub fn browser_path(name: &str) -> Result<PathBuf, String> {
    browser_path_with(name, find_executable)
}

fn executable_path_with(
    name: &str,
    kind: &str,
    find: impl FnOnce(&str) -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    if name.is_empty()
        || name.starts_with('-')
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
        || matches!(name, "." | "..")
    {
        return Err(format!(
            "Укажите имя исполняемого файла {kind} без пути и аргументов."
        ));
    }
    find(name).ok_or_else(|| {
        format!("Исполняемый файл {kind} «{name}» не найден в PATH. Проверьте имя и установку.")
    })
}

pub fn open_with_system(target: &str) -> Result<(), String> {
    spawn(system_open_command(target), "ссылку или путь")
}

fn system_open_command(target: &str) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(target);
    command
}

pub fn open_url(url: &str, browser: &str) -> Result<(), String> {
    spawn(url_command(url, browser, browser_path)?, "ссылку")
}

fn url_command(
    url: &str,
    browser: &str,
    resolve: impl FnOnce(&str) -> Result<PathBuf, String>,
) -> Result<Command, String> {
    if browser.is_empty() || !(url.starts_with("https://") || url.starts_with("http://")) {
        return Ok(system_open_command(url));
    }
    let mut command = Command::new(resolve(browser)?);
    command.arg(url);
    Ok(command)
}

pub fn open_browser(browser: &str, apps: &[InstalledApp]) -> Result<(), String> {
    if browser.is_empty() {
        return open_tabs(1, browser, apps);
    }
    spawn(Command::new(browser_path(browser)?), browser)
}

pub fn open_tabs(count: usize, browser: &str, apps: &[InstalledApp]) -> Result<(), String> {
    let command = tabs_command(count, browser, browser_path, || system_browser(apps))?;
    spawn(command, "новые вкладки")
}

fn system_browser(apps: &[InstalledApp]) -> Option<&InstalledApp> {
    let output = Command::new("xdg-settings")
        .args(["get", "default-web-browser"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&output.stdout);
    apps.iter()
        .find(|app| app.desktop_file.file_name() == Some(OsStr::new(id.trim())))
}

pub fn system_browser_name(apps: &[InstalledApp]) -> Option<String> {
    system_browser(apps).map(|app| app.name.clone())
}

pub fn system_file_manager_name(apps: &[InstalledApp]) -> Option<String> {
    let output = Command::new("xdg-mime")
        .args(["query", "default", "inode/directory"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let id = String::from_utf8_lossy(&output.stdout);
    apps.iter()
        .find(|app| app.desktop_file.file_name() == Some(OsStr::new(id.trim())))
        .map(|app| app.name.clone())
}

pub fn automatic_terminal_name(find: impl Fn(&str) -> Option<PathBuf>) -> Option<String> {
    TERMINALS
        .iter()
        .find(|name| find(name).is_some())
        .map(|name| {
            match *name {
                "konsole" => "Konsole",
                "xfce4-terminal" => "Xfce Terminal",
                "gnome-terminal" => "GNOME Terminal",
                "qterminal" => "QTerminal",
                "mate-terminal" => "MATE Terminal",
                "lxterminal" => "LXTerminal",
                "xterm" => "XTerm",
                "kitty" => "kitty",
                "alacritty" => "Alacritty",
                _ => "системный терминал",
            }
            .to_owned()
        })
}

pub fn automatic_terminal_command() -> Option<String> {
    TERMINALS
        .iter()
        .find(|name| find_executable(name).is_some())
        .map(|name| (*name).to_owned())
}

fn tabs_command<'a>(
    count: usize,
    browser: &str,
    resolve: impl FnOnce(&str) -> Result<PathBuf, String>,
    default_app: impl FnOnce() -> Option<&'a InstalledApp>,
) -> Result<Command, String> {
    if !browser.is_empty() {
        let mut command = Command::new(resolve(browser)?);
        command.args(tab_arguments(count, browser)?);
        return Ok(command);
    }

    let Some(app) = default_app() else {
        return Err("Системный браузер не найден. Укажите его имя в настройках ZoKy.".to_owned());
    };
    let Some((program, args)) = app.exec.split_first() else {
        return Err("У системного браузера отсутствует команда запуска.".to_owned());
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .args(tab_arguments(count, &app.desktop_file.to_string_lossy())?);
    Ok(command)
}

fn tab_arguments(count: usize, browser: &str) -> Result<Vec<&'static str>, String> {
    let browser = browser.to_lowercase();
    let each_tab: &[&str] = if ["firefox", "mullvad", "librewolf", "waterfox", "iceweasel"]
        .iter()
        .any(|name| browser.contains(name))
    {
        &["--new-tab", "about:blank"]
    } else {
        &["about:blank"]
    };
    // argv ограничен ядром. Отсекаем запросы, которые заведомо не поместятся.
    // sysconf читает ограничение текущего процесса и не использует указатели.
    let arg_max = usize::try_from(unsafe { libc::sysconf(libc::_SC_ARG_MAX) }).map_err(|_| {
        "Не удалось определить ограничение на аргументы запуска браузера.".to_owned()
    })?;
    let bytes_per_tab: usize = each_tab
        .iter()
        .map(|arg| arg.len() + 1 + std::mem::size_of::<*const libc::c_char>())
        .sum();
    if count > arg_max / bytes_per_tab {
        return Err("Слишком много вкладок для одного запуска браузера.".to_owned());
    }
    Ok(each_tab.repeat(count))
}

pub fn tab_request(
    text: &str,
    number_word: impl Fn(&str) -> Option<u64>,
) -> Option<Result<usize, String>> {
    let (verb, rest) = request_parts(text);
    if !matches!(verb.as_str(), "открой" | "открыть" | "откройте" | "open") {
        return None;
    }
    let lower = rest.to_lowercase();
    let rest = lower.strip_prefix("в браузере ").unwrap_or(&lower);
    let mut words = rest
        .split_whitespace()
        .map(|word| word.trim_end_matches(','))
        .peekable();
    let parse_count = |word| match word {
        "одна" | "one" => Some(1),
        "сто" => Some(100),
        _ => number_word(word),
    };
    let mut count = Vec::new();
    while let Some(word) = words.next_if(|word| {
        parse_count(word).is_some()
            || *word == "несколько"
            || word
                .trim_start_matches(['-', '+'])
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
    }) {
        count.push(word);
    }
    words.next_if(|word| matches!(*word, "новую" | "новые" | "новых" | "new"));
    let object = words.next()?;
    if !matches!(object, "вкладку" | "вкладки" | "вкладок" | "tab" | "tabs") {
        return None;
    }
    if !matches!(
        words.collect::<Vec<_>>().as_slice(),
        [] | ["пожалуйста"]
            | ["в", "браузере"]
            | ["в", "моём" | "моем", "браузере"]
            | ["in", "the", "browser"]
    ) {
        return None;
    }
    let count = match count.as_slice() {
        [] if matches!(object, "вкладку" | "tab") => Some(1),
        [word] => word.parse::<u64>().ok().or_else(|| parse_count(word)),
        [tens, units] => match (parse_count(tens), parse_count(units)) {
            (Some(tens @ (20 | 30 | 40 | 50 | 60 | 70 | 80 | 90)), Some(units @ 1..=9)) => {
                Some(tens + units)
            }
            _ => None,
        },
        _ => None,
    };
    Some(
        count
            .and_then(|count| usize::try_from(count).ok())
            .filter(|count| *count > 0)
            .ok_or_else(|| "Укажите положительное целое число вкладок.".to_owned()),
    )
}

fn spawn(mut command: Command, label: &str) -> Result<(), String> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("Не удалось открыть «{label}»: {error}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn opens_kali_terminal_directly_and_falls_back() {
        let find = |name: &str| match name {
            "x-terminal-emulator" | "xfce4-terminal" => Some(PathBuf::from("/mock").join(name)),
            _ => None,
        };
        let mut tried = Vec::new();
        launch_terminal_with("", find, |path| {
            tried.push(path.to_path_buf());
            if path.ends_with("x-terminal-emulator") {
                Err("broken alternative".to_owned())
            } else {
                Ok(())
            }
        })
        .unwrap();
        assert_eq!(
            tried,
            [
                Path::new("/mock/x-terminal-emulator"),
                Path::new("/mock/xfce4-terminal")
            ]
        );
        assert!(launch_terminal_with("", |_| None, |_| panic!("unexpected launch")).is_err());
    }

    #[test]
    fn opens_the_requested_number_of_tabs_with_literal_arguments() {
        let parse = |text| {
            tab_request(text, |word| match word {
                "три" => Some(3),
                "двадцать" => Some(20),
                _ => None,
            })
        };
        let count = parse("Открой три новых вкладки в браузере.")
            .unwrap()
            .unwrap();
        let chromium = tabs_command(
            count,
            "chromium",
            |name| Ok(Path::new("/mock").join(name)),
            || panic!("configured browser should take precedence"),
        )
        .unwrap();
        assert_eq!(chromium.get_program(), "/mock/chromium");
        assert_eq!(chromium.get_args().collect::<Vec<_>>(), ["about:blank"; 3]);
        let firefox = tabs_command(
            count,
            "mullvad-browser",
            |name| Ok(Path::new("/mock").join(name)),
            || None,
        )
        .unwrap();
        assert_eq!(firefox.get_program(), "/mock/mullvad-browser");
        assert_eq!(
            firefox.get_args().collect::<Vec<_>>(),
            ["--new-tab", "about:blank"].repeat(3)
        );

        assert_eq!(parse("Открой двадцать три вкладки").unwrap().unwrap(), 23);
        assert!(parse("Открой 0 вкладок").unwrap().is_err());
        assert!(parse("Открой 1,5 вкладки").unwrap().is_err());
        assert!(parse("Найди способ открыть три вкладки").is_none());
        assert!(parse("Открой менеджер вкладок").is_none());
    }

    #[test]
    fn new_tabs_use_the_system_browser_when_the_setting_is_empty() {
        let app = InstalledApp {
            name: "Firefox".to_owned(),
            command: "firefox".to_owned(),
            aliases: Vec::new(),
            description: None,
            keywords: Vec::new(),
            exec: vec![
                "/mock/firefox".to_owned(),
                "--profile".to_owned(),
                "/mock/profile".to_owned(),
            ],
            desktop_file: PathBuf::from("firefox.desktop"),
        };
        let command =
            tabs_command(2, "", |_| panic!("unexpected override"), || Some(&app)).unwrap();
        assert_eq!(command.get_program(), "/mock/firefox");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                "--profile",
                "/mock/profile",
                "--new-tab",
                "about:blank",
                "--new-tab",
                "about:blank",
            ]
        );
    }

    #[test]
    fn search_url_is_passed_unchanged_to_configured_browser() {
        let url = "https://www.google.com/search?q=ZOKY%20Linux";
        let command = url_command(url, "firefox", |_| Ok(PathBuf::from("/mock/firefox"))).unwrap();
        assert_eq!(command.get_program(), "/mock/firefox");
        assert_eq!(command.get_args().collect::<Vec<_>>(), [url]);
        let command = url_command(url, "", |_| panic!("unexpected browser override")).unwrap();
        assert_eq!(command.get_program(), "xdg-open");
        assert_eq!(command.get_args().collect::<Vec<_>>(), [url]);
    }

    #[test]
    fn browser_setting_requires_an_executable_name_in_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::tests::scratch_dir();
        let browser = dir.join("mullvad-browser");
        fs::write(&browser, b"stub").unwrap();
        let resolve =
            |name| browser_path_with(name, |name| find_executable_in(name, dir.as_os_str()));
        assert!(
            resolve("mullvad-browser")
                .unwrap_err()
                .contains("не найден в PATH")
        );
        fs::set_permissions(&browser, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve("mullvad-browser").unwrap(), browser);
        assert!(
            resolve("missing-browser")
                .unwrap_err()
                .contains("не найден в PATH")
        );
        for input in ["firefox --new-window", "firefox;true", "/usr/bin/firefox"] {
            assert!(
                browser_path_with(input, |_| panic!("invalid name reached PATH lookup")).is_err()
            );
        }
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn terminal_setting_requires_an_executable_name_in_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::tests::scratch_dir();
        let terminal = dir.join("konsole");
        fs::write(&terminal, b"stub").unwrap();
        let resolve =
            |name| terminal_path_with(name, |name| find_executable_in(name, dir.as_os_str()));
        assert!(resolve("konsole").unwrap_err().contains("не найден в PATH"));
        fs::set_permissions(&terminal, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(resolve("konsole").unwrap(), terminal);
        for input in ["konsole --new-tab", "konsole;true", "/usr/bin/konsole"] {
            assert!(
                terminal_path_with(input, |_| panic!("invalid name reached PATH lookup")).is_err()
            );
        }
        let _ = fs::remove_dir_all(dir);
    }
}
