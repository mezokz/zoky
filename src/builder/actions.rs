use super::*;
use runner::Run;
use std::{
    io::{Read, Write},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command as Process,
    time::{sleep, timeout},
};

fn one(key: &str, v: impl ToString) -> Values {
    Values::from([(key.into(), v.to_string())])
}
fn seconds(s: &str) -> Result<Duration> {
    let t = s.parse::<f64>().map_err(|_| "Укажите время в секундах.")?;
    if !(0.01..=86400.).contains(&t) {
        return Err("Укажите от 0,01 до 86400 секунд.".into());
    }
    Ok(Duration::from_secs_f64(t))
}
async fn drain(mut stream: impl AsyncRead + Unpin) -> Result<String> {
    let mut buf = [0; 8192];
    let mut bytes = vec![];
    loop {
        let n = stream.read(&mut buf).await.map_err(io)?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&buf[..n.min(65536 - bytes.len())]);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
fn io(e: std::io::Error) -> String {
    format!("Ошибка ввода-вывода. {e}")
}
async fn cli(tool: &str, args: &[&str], input: Option<&str>) -> Result<String> {
    let mut child = Process::new(tool)
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить {tool}. {e}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    timeout(Duration::from_secs(30), async {
        if let Some(s) = input {
            stdin.write_all(s.as_bytes()).await.map_err(io)?
        }
        drop(stdin);
        let (status, out, err) = tokio::join!(child.wait(), drain(out), drain(err));
        if !status.map_err(io)?.success() {
            return Err(format!("Ошибка {tool}. {}", err?));
        }
        Ok(out?.trim_end().into())
    })
    .await
    .map_err(|_| format!("{tool} не ответил за 30 секунд."))?
}
fn copy_new(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_symlink() {
        return std::os::unix::fs::symlink(fs::read_link(src)?, dst);
    }
    if src.is_dir() {
        fs::create_dir(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_new(&e.path(), &dst.join(e.file_name()))?;
        }
    } else if src.is_file() {
        let mut f = fs::File::create_new(dst)?;
        std::io::copy(&mut fs::File::open(src)?, &mut f)?;
    } else {
        return Err(std::io::Error::other("Нужен обычный файл."));
    }
    Ok(())
}
// Every managed process starts a fresh process group. If a timeout or
// cancellation drops its future, stop shell children as well as the leader.
pub(super) struct Group(pub Option<u32>);
impl Drop for Group {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: the group ID comes from a successfully spawned child, never user input.
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
    }
}
impl Run {
    async fn process(&mut self, v: &Values, script: bool) -> Result<Values> {
        use std::os::unix::fs::PermissionsExt;
        let exe = &v["exe"];
        let mut p = if script && fs::metadata(exe).map_err(io)?.permissions().mode() & 0o111 == 0 {
            let mut shell = Process::new("/bin/sh");
            shell.arg(exe);
            shell
        } else {
            Process::new(exe)
        };
        p.args(v["args"].lines());
        if !v["arg"].is_empty() {
            p.arg(&v["arg"]);
        }
        if !v["dir"].is_empty() {
            p.current_dir(&v["dir"]);
        }
        let bg = v["background"] == "true";
        let limit = if v["timeout"].is_empty() {
            None
        } else {
            Some(seconds(&v["timeout"])?)
        };
        let output = || if bg { Stdio::null() } else { Stdio::piped() };
        let mut child = p
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(output())
            .stderr(output())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("Проверьте путь и право на запуск. {e}"))?;
        if bg {
            return Ok(one("pid", self.background(child, limit)));
        }
        let pid = child.id().unwrap();
        let mut group = Group(Some(pid));
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let (status, out, err) = timeout(limit.unwrap_or(Duration::from_secs(60)), async {
            tokio::join!(child.wait(), drain(out), drain(err))
        })
        .await
        .map_err(|_| "Время ожидания процесса истекло.")?;
        group.0 = None;
        let status = status.map_err(io)?;
        let code = status.code().ok_or("Процесс прерван сигналом.")?;
        let mut result = one("code", code);
        result.extend(one("stdout", out?));
        result.extend(one("stderr", err?));
        result.extend(one("pid", pid));
        if !status.success() {
            self.log(format!(
                "Код выхода {code}\n{}\n{}",
                result["stdout"], result["stderr"]
            ));
            let label = if script {
                "Скрипт завершился"
            } else {
                "Программа завершилась"
            };
            return Err(format!("{label} с кодом {code}. {}", result["stderr"]));
        }
        Ok(result)
    }
    pub async fn action(&mut self, a: &catalog::Action, v: &Values) -> Result<Values> {
        let id = a.id.as_str();
        let tool = a.requires.as_str();
        let mut out = Values::new();
        match id {
            "tab" | "activate_tab" | "selection" | "navigate" | "element" | "fill" => {
                let request = serde_json::json!({"version":1,"action":id,"fields":v}).to_string();
                let data = cli("zoky-browser-bridge", &[], Some(&request))
                    .await
                    .map_err(|e| format!("Проверьте связь с расширением браузера. {e}"))?;
                out = serde_json::from_str(&data)
                    .map_err(|_| "Расширение браузера не вернуло результат.")?;
                if out.len() != a.outputs.len() {
                    return Err("Проверьте ответ расширения браузера.".into());
                }
                for f in &a.outputs {
                    check_value(f, out.get(&f.name).ok_or("Нет результата расширения.")?)?;
                }
            }
            "terminal" => desktop::launch_configured_terminal(&self.settings.terminal)?,
            "browser" => {
                desktop::open_browser(&self.settings.browser, &apps::list_installed_apps())?
            }
            "launch" | "editor" | "running" | "close" => {
                let app = apps::list_installed_apps()
                    .into_iter()
                    .find(|app| app.desktop_file == Path::new(&v["app"]))
                    .ok_or("Приложение не установлено.")?;
                match id {
                    "launch" => apps::launch_installed_app(&app)?,
                    "editor" => {
                        cli("gio", &["launch", &v["app"], &v["path"]], None).await?;
                    }
                    "running" => out = one("yes", crate::state::application_running(&app, false)?),
                    _ => {
                        crate::state::application_running(&app, true)?;
                    }
                }
            }
            "url" | "video" | "search" | "youtube" | "pages" => {
                let urls = match id {
                    "pages" => v["items"].lines().map(String::from).collect(),
                    "search" | "youtube" => {
                        let mut u = reqwest::Url::parse(if id == "search" {
                            "https://www.google.com/search"
                        } else {
                            "https://www.youtube.com/results"
                        })
                        .unwrap();
                        u.query_pairs_mut().append_pair(
                            if id == "search" { "q" } else { "search_query" },
                            &v["text"],
                        );
                        vec![u.to_string()]
                    }
                    _ => vec![v["url"].clone()],
                };
                if urls.len() > 30 {
                    return Err("Открывайте не более 30 страниц.".into());
                }
                for url in &urls {
                    check_value(
                        &Field {
                            kind: "url".into(),
                            label: "Адрес".into(),
                            ..Default::default()
                        },
                        url,
                    )?
                }
                for url in urls {
                    let parsed = reqwest::Url::parse(&url).map_err(|_| "Проверьте адрес.")?;
                    if !matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")) {
                        self.log("Для загрузки страницы нужно подключение к сети.".into())
                    }
                    desktop::open_url(parsed.as_str(), &self.settings.browser)?;
                }
            }
            "program" | "script" => return self.process(v, id == "script").await,
            "ready" | "http" => {
                let mut builder = reqwest::Client::builder();
                let url = &v["url"];
                if reqwest::Url::parse(url).is_ok_and(|u| {
                    matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                }) {
                    builder = builder.no_proxy();
                }
                let client = builder
                    .timeout(Duration::from_secs(15))
                    .build()
                    .map_err(|e| e.to_string())?;
                if id == "ready" {
                    timeout(seconds(&v["timeout"])?, async {
                        loop {
                            if let Some(rx) = &mut self.service
                                && let Ok(outcome) = rx.try_recv()
                            {
                                self.service = None;
                                outcome?;
                            }
                            if client
                                .get(url)
                                .send()
                                .await
                                .is_ok_and(|r| r.status().is_success())
                            {
                                break Ok::<(), String>(());
                            }
                            sleep(Duration::from_millis(300)).await;
                        }
                    })
                    .await
                    .map_err(|_| {
                        format!(
                            "Сервис {url} не ответил вовремя. Проверьте адрес и запуск программы."
                        )
                    })??;
                    out = one("url", url)
                } else {
                    let mut response = client
                        .get(url)
                        .send()
                        .await
                        .map_err(|e| format!("Проверьте подключение к сети и адрес. {e}"))?;
                    out = one("status", response.status().as_u16());
                    let mut bytes = vec![];
                    while let Some(chunk) =
                        response.chunk().await.map_err(|_| "Соединение прервано.")?
                    {
                        if bytes.len() + chunk.len() > 1048576 {
                            return Err("Ответ больше 1 МБ.".into());
                        }
                        bytes.extend(chunk);
                    }
                    out.extend(one("text", String::from_utf8_lossy(&bytes)))
                }
            }
            "extract" => {
                let json: serde_json::Value =
                    serde_json::from_str(&v["text"]).map_err(|_| "Ожидался JSON.")?;
                let val = json.pointer(&v["key"]).ok_or("Поле не найдено.")?;
                out = one(
                    "text",
                    val.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| val.to_string()),
                )
            }
            "mkdir" | "write" | "copy" | "move" => {
                let dest = Path::new(&v["dir"]).join(&v["name"]);
                self.log(format!("Назначение — {}", dest.display()));
                if dest.symlink_metadata().is_ok() {
                    return Err(format!("«{}» уже существует.", dest.display()));
                }
                match id {
                    "mkdir" => fs::create_dir(&dest).map_err(io)?,
                    "write" => fs::File::create_new(&dest)
                        .and_then(|mut f| f.write_all(v["text"].as_bytes()))
                        .map_err(io)?,
                    _ => {
                        let src = PathBuf::from(&v["path"]);
                        if dest
                            .parent()
                            .unwrap()
                            .canonicalize()
                            .map_err(io)?
                            .starts_with(src.canonicalize().map_err(io)?)
                        {
                            return Err("Нельзя поместить папку внутрь себя.".into());
                        }
                        if id == "move" {
                            rename_new(&src, &dest).map_err(io)?;
                        } else {
                            let d = dest.clone();
                            tokio::task::spawn_blocking(move || copy_new(&src, &d))
                                .await
                                .map_err(|e| e.to_string())?
                                .map_err(io)?;
                        }
                    }
                }
                out = one("path", dest.display())
            }
            "read" => {
                let mut buf = String::new();
                fs::File::open(&v["path"])
                    .map_err(io)?
                    .take(1048577)
                    .read_to_string(&mut buf)
                    .map_err(io)?;
                if buf.len() > 1048576 {
                    return Err("Файл больше 1 МБ.".into());
                }
                out = one("text", buf)
            }
            "find" => {
                let mut found: Vec<_> = fs::read_dir(&v["dir"])
                    .map_err(io)?
                    .flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&v["text"].to_lowercase())
                    })
                    .take(1000)
                    .map(|e| e.path().display().to_string())
                    .collect();
                found.sort();
                out = one("items", found.join("\n"))
            }
            "open" if Path::new(&v["path"]).is_dir() => {
                crate::state::open_folder(v["path"].clone(), &self.settings.file_manager)?;
            }
            "open" => desktop::open_with_system(&v["path"])?,
            "trash" => {
                let p = Path::new(&v["path"]);
                let target = p
                    .parent()
                    .ok_or("Нельзя удалить корень.")?
                    .canonicalize()
                    .map_err(io)?
                    .join(p.file_name().ok_or("Некорректное имя.")?);
                let target = target.to_str().ok_or("Некорректный путь.")?;
                if self
                    .ask(&format!(
                        "Переместить «{target}» в корзину? Введите «да» для подтверждения."
                    ))
                    .await?
                    .trim()
                    .to_lowercase()
                    != "да"
                {
                    return Err("Удаление отменено.".into());
                }
                cli("gio", &["trash", "--", target], None).await?;
            }
            "play" | "pause" | "previous" | "next" | "seek" => {
                let players: Vec<String> = cli(tool, &["-l"], None)
                    .await?
                    .lines()
                    .map(String::from)
                    .collect();
                let mut p = v["player"].clone();
                if p.is_empty() && players.len() == 1 {
                    p = players[0].clone()
                }
                if !players.contains(&p) {
                    p = players[self.choose("Выберите плеер", &players).await?].clone()
                }
                if id == "seek" {
                    let n = v["seconds"].parse::<f64>().unwrap();
                    cli(
                        tool,
                        &[
                            "-p",
                            &p,
                            "position",
                            &format!("{}{}", n.abs(), if n < 0. { "-" } else { "+" }),
                        ],
                        None,
                    )
                    .await?;
                } else {
                    cli(tool, &["-p", &p, id], None).await?;
                }
            }
            "volume" => {
                let [cmd, value] = crate::state::pactl_volume_args(&v["level"])?;
                cli(tool, &[&cmd, "@DEFAULT_SINK@", &value], None).await?;
            }
            "device" => {
                let devices: Vec<_> = cli(tool, &["list", "short", "sinks"], None)
                    .await?
                    .lines()
                    .filter_map(|s| s.split_whitespace().nth(1).map(String::from))
                    .collect();
                let i = self.choose("Выберите аудиовыход", &devices).await?;
                cli(tool, &["set-default-sink", &devices[i]], None).await?;
            }
            "battery" => {
                let level = fs::read_dir("/sys/class/power_supply")
                    .map_err(io)?
                    .flatten()
                    .find_map(|e| fs::read_to_string(e.path().join("capacity")).ok())
                    .ok_or("Батарея не найдена.")?;
                out = one("level", level.trim())
            }
            "time" => out = one("text", cli(tool, &["+%H:%M:%S"], None).await?),
            "network" => {
                out = one(
                    "text",
                    cli(tool, &["-t", "-f", "STATE", "general"], None).await?,
                )
            }
            "brightness" => {
                let n = v["level"]
                    .parse::<u8>()
                    .map_err(|_| "Укажите целое число.")?
                    .clamp(1, 100);
                cli(tool, &["set", &format!("{n}%")], None).await?;
            }
            "lock" => {
                cli(tool, &["lock-session"], None).await?;
            }
            "paste" => {
                out = one(
                    "text",
                    cli(
                        tool,
                        if tool == "xclip" {
                            &["-selection", "clipboard", "-o"]
                        } else {
                            &["-n"]
                        },
                        None,
                    )
                    .await?,
                )
            }
            "clipboard" => {
                cli(
                    tool,
                    if tool == "xclip" {
                        &["-selection", "clipboard"]
                    } else {
                        &[]
                    },
                    Some(&v["text"]),
                )
                .await?;
            }
            "activate" | "place" | "workspace" | "keys" => {
                let w = &v["window"];
                if !Regex::new("^(0x[0-9a-fA-F]+|[0-9]+)$").unwrap().is_match(w) {
                    return Err("Нужен идентификатор окна X11.".into());
                }
                match id {
                    "keys" => {
                        cli("xdotool", &["key", "--window", w, "--", &v["keys"]], None).await?
                    }
                    "activate" => cli("wmctrl", &["-i", "-a", w], None).await?,
                    "place" => {
                        cli(
                            "wmctrl",
                            &["-i", "-r", w, "-e", &format!("0,{}", v["geometry"])],
                            None,
                        )
                        .await?
                    }
                    _ => cli("wmctrl", &["-i", "-r", w, "-t", &v["index"]], None).await?,
                };
            }
            "timer" | "notify" | "wait" => {
                if id != "notify" {
                    sleep(seconds(&v["seconds"])?).await
                }
                if id != "wait" {
                    cli(tool, &["--", "ZoKy", &v["text"]], None).await?;
                }
            }
            "ask" => {
                let items: Vec<_> = v["items"].lines().map(String::from).collect();
                out = one(
                    "text",
                    if items.is_empty() {
                        self.ask(&v["prompt"]).await?
                    } else {
                        items[self.choose(&v["prompt"], &items).await?].clone()
                    },
                )
            }
            "format" => out = one("text", v["text"].replacen("{}", &v["value"], 1)),
            "filter" => {
                out = one(
                    "items",
                    v["items"]
                        .lines()
                        .filter(|s| s.contains(&v["text"]))
                        .collect::<Vec<_>>()
                        .join("\n"),
                )
            }
            "equals" => out = one("yes", v["text"] == v["value"]),
            "branch" => out = one("condition", &v["condition"]),
            _ => return Err("Действие недоступно.".into()),
        }
        Ok(out)
    }
}

fn rename_new(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let src = std::ffi::CString::new(src.as_os_str().as_bytes())?;
    let dst = std::ffi::CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both paths are live, NUL-terminated strings for this syscall.
    if unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src.as_ptr(),
            libc::AT_FDCWD,
            dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    } == 0
    {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
