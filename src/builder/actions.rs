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
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

#[derive(PartialEq, Eq, Clone)]
struct Stamp {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    fn new(m: &fs::Metadata) -> Self {
        Self {
            dev: m.dev(),
            ino: m.ino(),
            mode: m.mode(),
            size: m.size(),
            modified: (m.mtime(), m.mtime_nsec()),
            changed: (m.ctime(), m.ctime_nsec()),
        }
    }

    fn same_inode(&self, m: &fs::Metadata) -> bool {
        self.dev == m.dev() && self.ino == m.ino()
    }

    fn matches(&self, m: &fs::Metadata, renamed: bool) -> bool {
        let current = Self::new(m);
        self.same_inode(m)
            && self.mode == current.mode
            && self.size == current.size
            && self.modified == current.modified
            && (renamed || self.changed == current.changed)
    }
}

fn copy_new(
    src: &Path,
    dst: &Path,
    stop: &runner::Cancellation,
    dirs: &mut Vec<PathBuf>,
    tree: &mut Map<PathBuf, Stamp>,
    root: &Path,
) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    stop.check()?;
    let metadata = src.symlink_metadata()?;
    if metadata.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)?;
    } else {
        if !metadata.is_dir() && !metadata.is_file() {
            return Err(std::io::Error::other(
                "Нужен обычный файл, папка или символическая ссылка.",
            ));
        }
        let mut source = fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                libc::O_NOFOLLOW
                    | libc::O_NONBLOCK
                    | if metadata.is_dir() {
                        libc::O_DIRECTORY
                    } else {
                        0
                    },
            )
            .open(src)?;
        let metadata = source.metadata()?;
        let initial = Stamp::new(&metadata);
        if metadata.is_dir() {
            if dst != root {
                fs::create_dir(dst)?;
            }
            dirs.push(dst.to_owned());
            let pinned = PathBuf::from(format!("/proc/self/fd/{}", source.as_raw_fd()));
            for e in fs::read_dir(pinned)? {
                let e = e?;
                copy_new(&e.path(), &dst.join(e.file_name()), stop, dirs, tree, root)?;
            }
            fs::set_permissions(dst, metadata.permissions())?;
        } else if metadata.is_file() {
            let mut target = fs::File::create_new(dst)?;
            let mut buffer = vec![0; 256 * 1024];
            loop {
                stop.check()?;
                let n = source.read(&mut buffer)?;
                if n == 0 {
                    break;
                }
                target.write_all(&buffer[..n])?;
            }
            target.set_permissions(metadata.permissions())?;
            target.sync_all()?;
        } else {
            return Err(std::io::Error::other("Источник изменился."));
        }
        if !initial.matches(&source.metadata()?, false) {
            return Err(std::io::Error::other(
                "Источник изменился во время копирования.",
            ));
        }
        if dst.symlink_metadata()?.mode() != metadata.mode() {
            return Err(std::io::Error::other("Не удалось сохранить права доступа."));
        }
    }
    tree.insert(
        dst.strip_prefix(root).unwrap().to_owned(),
        Stamp::new(&dst.symlink_metadata()?),
    );
    Ok(())
}

fn stage_path(parent: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let serial = NEXT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".zoky-stage-{}-{serial}", std::process::id()))
}
fn private_dir(parent: &Path, reserved: &Path) -> std::io::Result<PathBuf> {
    loop {
        let stage = stage_path(parent);
        if stage == reserved {
            continue;
        }
        match fs::DirBuilder::new().mode(0o700).create(&stage) {
            Ok(()) => return Ok(stage),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

struct PinnedDir(fs::File);
impl PinnedDir {
    fn open(path: &Path) -> std::io::Result<Self> {
        Ok(Self(
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_DIRECTORY)
                .open(path)?,
        ))
    }

    fn path(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.0.as_raw_fd()))
    }

    fn entry(&self, path: &Path) -> PathBuf {
        self.path().join(path.file_name().unwrap())
    }
}

enum Inverse {
    EmptyDirectory,
    Tree(Map<PathBuf, Stamp>),
    Move {
        parent: PinnedDir,
        original: PathBuf,
    },
}

pub(super) struct Undo {
    parent: PinnedDir,
    dest: PathBuf,
    stamp: Stamp,
    inverse: Inverse,
    cleanup_warning: Option<std::io::Error>,
}

impl Undo {
    pub fn apply(self) -> std::io::Result<()> {
        let dest = self.parent.entry(&self.dest);
        let changed = || {
            std::io::Error::other(format!(
                "«{}» изменился после выполнения.",
                self.dest.display()
            ))
        };
        let metadata = dest.symlink_metadata()?;
        if !self.stamp.same_inode(&metadata) {
            return Err(changed());
        }
        let stage = if metadata.is_dir() {
            None
        } else {
            Some(private_dir(&self.parent.path(), &dest)?)
        };
        let entry = stage
            .as_ref()
            .map_or_else(|| stage_path(&self.parent.path()), |p| p.join("entry"));
        if let Err(e) = rename_new(&dest, &entry) {
            if let Some(stage) = stage {
                let _ = fs::remove_dir(stage);
            }
            return Err(e);
        }
        let reverse = || {
            if !self.stamp.same_inode(&entry.symlink_metadata()?) {
                return Err(changed());
            }
            match &self.inverse {
                Inverse::Move { parent, original } => rename_new(&entry, &parent.entry(original)),
                Inverse::EmptyDirectory => fs::remove_dir(&entry),
                Inverse::Tree(tree) => {
                    let mut dirs = Vec::new();
                    let mut count = 0;
                    if !verify_tree(&entry, &entry, tree, &mut dirs, &mut count)?
                        || count != tree.len()
                    {
                        return Err(changed());
                    }
                    let result = (|| {
                        for (dir, mode) in &dirs {
                            fs::set_permissions(dir, fs::Permissions::from_mode(*mode | 0o700))?;
                        }
                        if entry.symlink_metadata()?.is_dir() {
                            fs::remove_dir_all(&entry)
                        } else {
                            fs::remove_file(&entry)
                        }
                    })();
                    if result.is_err() {
                        for (dir, mode) in dirs.into_iter().rev() {
                            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
                        }
                    }
                    result
                }
            }
        };
        let result = reverse();
        if result.is_err()
            && let Err(e) = rename_new(&entry, &dest)
        {
            return Err(std::io::Error::other(format!(
                "Не удалось восстановить «{}». Данные оставлены в «{}». {e}",
                self.dest.display(),
                stage
                    .as_ref()
                    .map_or_else(
                        || self.dest.with_file_name(entry.file_name().unwrap()),
                        |stage| self
                            .dest
                            .with_file_name(stage.file_name().unwrap())
                            .join("entry")
                    )
                    .display()
            )));
        }
        if let Some(stage) = stage {
            fs::remove_dir(stage)?;
        }
        result
    }
}

fn verify_tree(
    entry: &Path,
    root: &Path,
    tree: &Map<PathBuf, Stamp>,
    dirs: &mut Vec<(PathBuf, u32)>,
    count: &mut usize,
) -> std::io::Result<bool> {
    let relative = entry.strip_prefix(root).unwrap();
    let metadata = entry.symlink_metadata()?;
    if !tree
        .get(relative)
        .is_some_and(|stamp| stamp.matches(&metadata, entry == root))
    {
        return Ok(false);
    }
    *count += 1;
    if metadata.is_dir() {
        dirs.push((entry.to_owned(), metadata.mode()));
        for e in fs::read_dir(entry)? {
            if !verify_tree(&e?.path(), root, tree, dirs, count)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn filesystem_action(
    id: &str,
    values: &Values,
    stop: &runner::Cancellation,
) -> std::io::Result<Undo> {
    let dest = Path::new(&values["dir"]).join(&values["name"]);
    let parent = PinnedDir::open(dest.parent().unwrap())?;
    let target = parent.entry(&dest);
    let inverse;
    let stamp;
    let cleanup_warning;
    if matches!(id, "copy" | "move") {
        let original = PathBuf::from(&values["path"]);
        let source_parent =
            PinnedDir::open(original.parent().ok_or_else(|| {
                std::io::Error::other("Нельзя переместить или скопировать корень.")
            })?)?;
        let src = source_parent.entry(&original);
        let metadata = src.symlink_metadata()?;
        if metadata.is_dir()
            && parent.path().canonicalize()?.ancestors().any(|ancestor| {
                ancestor
                    .metadata()
                    .is_ok_and(|m| m.dev() == metadata.dev() && m.ino() == metadata.ino())
            })
        {
            return Err(std::io::Error::other("Нельзя поместить папку внутрь себя."));
        }
        if id == "move" {
            stamp = Stamp::new(&metadata);
            cleanup_warning = None;
            stop.commit(|| rename_new(&src, &target))?;
            inverse = Inverse::Move {
                parent: source_parent,
                original,
            };
        } else {
            (stamp, inverse, cleanup_warning) = stage_creation(
                &target,
                stop,
                |entry, dirs, tree| copy_new(&src, entry, stop, dirs, tree, entry),
                false,
                metadata.is_dir(),
            )?;
        }
    } else {
        (stamp, inverse, cleanup_warning) = stage_creation(
            &target,
            stop,
            |entry, _, _| {
                if id == "mkdir" {
                    fs::create_dir(entry)
                } else {
                    let mut file = fs::File::create_new(entry)?;
                    for chunk in values["text"].as_bytes().chunks(256 * 1024) {
                        stop.check()?;
                        file.write_all(chunk)?;
                    }
                    file.sync_all()
                }
            },
            id == "mkdir",
            false,
        )?;
    }
    Ok(Undo {
        parent,
        dest,
        stamp,
        inverse,
        cleanup_warning,
    })
}

fn stage_creation(
    dest: &Path,
    stop: &runner::Cancellation,
    create: impl FnOnce(&Path, &mut Vec<PathBuf>, &mut Map<PathBuf, Stamp>) -> std::io::Result<()>,
    mkdir: bool,
    copy_directory: bool,
) -> std::io::Result<(Stamp, Inverse, Option<std::io::Error>)> {
    stop.check()?;
    let stage = private_dir(dest.parent().unwrap(), dest)?;
    let entry = if copy_directory {
        stage.clone()
    } else {
        stage.join("entry")
    };
    let mut dirs = Vec::new();
    let mut tree = Map::new();
    let result = (|| {
        create(&entry, &mut dirs, &mut tree)?;
        let stamp = Stamp::new(&entry.symlink_metadata()?);
        tree.entry(PathBuf::new()).or_insert_with(|| stamp.clone());
        stop.commit(|| rename_new(&entry, dest))?;
        Ok((
            stamp,
            if mkdir {
                Inverse::EmptyDirectory
            } else {
                Inverse::Tree(tree)
            },
        ))
    })();
    if result.is_err() {
        for dir in dirs {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        if let Err(cleanup) = fs::remove_dir_all(&stage) {
            return Err(std::io::Error::other(format!(
                "Не удалось убрать временные данные. {cleanup}"
            )));
        }
    }
    result.map(|(stamp, inverse)| {
        let warning = if copy_directory {
            None
        } else {
            fs::remove_dir(stage).err()
        };
        (stamp, inverse, warning)
    })
}

pub(super) fn access(path: &Path, mode: libc::c_int) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let raw = std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: raw points to a NUL-terminated path for the duration of the call.
    if unsafe { libc::faccessat(libc::AT_FDCWD, raw.as_ptr(), mode, libc::AT_EACCESS) } != 0 {
        return Err(format!(
            "Нет доступа к «{}». {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

impl catalog::Action {
    pub fn check_static(&self, values: &Values) -> Result<()> {
        let duration = match self.id.as_str() {
            "wait" | "timer" => values.get("seconds"),
            "ready" | "program" | "script" => values.get("timeout"),
            _ => None,
        };
        if let Some(duration) = duration.filter(|v| !v.is_empty()) {
            seconds(duration)?;
        }
        Ok(())
    }

    pub fn preflight(&self, v: &Values) -> Result<()> {
        self.check_static(v)?;
        match self.id.as_str() {
            "program" | "script" => {
                let exe = Path::new(&v["exe"]);
                let executable = exe.metadata().map_err(io)?.permissions().mode() & 0o111 != 0;
                if self.id == "script" && !executable {
                    access(exe, libc::R_OK)?;
                    access(Path::new("/bin/sh"), libc::X_OK)?;
                } else {
                    access(exe, libc::X_OK)?;
                }
                if !v["dir"].is_empty() {
                    access(Path::new(&v["dir"]), libc::X_OK)?;
                }
                if v["args"].contains('\0') || v["arg"].contains('\0') {
                    return Err("Аргументы содержат нулевой байт.".into());
                }
            }
            "mkdir" | "write" | "copy" | "move" => {
                let parent = Path::new(&v["dir"]);
                access(parent, libc::W_OK | libc::X_OK)?;
                let dest = parent.join(&v["name"]);
                match dest.symlink_metadata() {
                    Ok(_) => return Err(format!("«{}» уже существует.", dest.display())),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io(e)),
                }
                if matches!(self.id.as_str(), "copy" | "move") {
                    let path = Path::new(&v["path"]);
                    let parent = path
                        .parent()
                        .ok_or("Нельзя переместить или скопировать корень.")?;
                    if self.id == "move" {
                        access(parent, libc::W_OK | libc::X_OK)?;
                    } else {
                        let metadata = path.symlink_metadata().map_err(io)?;
                        if metadata.is_dir() {
                            access(path, libc::R_OK | libc::X_OK)?;
                        } else if metadata.is_file() {
                            access(path, libc::R_OK)?;
                        } else if !metadata.is_symlink() {
                            return Err(
                                "Нужен обычный файл, папка или символическая ссылка.".into()
                            );
                        }
                    }
                }
            }
            "read" => access(Path::new(&v["path"]), libc::R_OK)?,
            "find" => access(Path::new(&v["dir"]), libc::R_OK | libc::X_OK)?,
            "trash" => access(
                Path::new(&v["path"])
                    .parent()
                    .ok_or("Нельзя удалить корень.")?,
                libc::W_OK | libc::X_OK,
            )?,
            _ => {}
        }
        Ok(())
    }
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
                            if let Some((_, rx)) = &mut self.service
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
                let (id, values, stop) = (id.to_owned(), v.clone(), self.stop_token());
                let undo =
                    tokio::task::spawn_blocking(move || filesystem_action(&id, &values, &stop))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(io)?;
                out = one("path", undo.dest.display());
                if let Some(error) = &undo.cleanup_warning {
                    self.log(format!("Не удалось убрать пустую временную папку. {error}"));
                }
                self.undo.push(undo);
            }
            "read" => {
                let mut buf = String::new();
                let file = fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&v["path"])
                    .map_err(io)?;
                if !file.metadata().map_err(io)?.is_file() {
                    return Err("Нужен обычный файл.".into());
                }
                file.take(1048577).read_to_string(&mut buf).map_err(io)?;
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
                    self.mark_irreversible(&a.title);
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
