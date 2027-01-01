use super::*;
use std::sync::{Arc, Mutex};
use tokio::sync::{oneshot, watch};
use zoky_app::config::Settings;

#[derive(Clone)]
pub(super) struct Cancellation {
    signal: watch::Sender<bool>,
    parent: Option<Arc<Cancellation>>,
}
impl Default for Cancellation {
    fn default() -> Self {
        Self {
            signal: watch::channel(false).0,
            parent: None,
        }
    }
}
impl Cancellation {
    fn child(&self) -> Self {
        Self {
            parent: Some(Arc::new(self.clone())),
            ..Self::default()
        }
    }
    fn stop(&self) {
        self.signal.send_replace(true);
    }
    fn stopped(&self) -> bool {
        *self.signal.borrow() || self.parent.as_ref().is_some_and(|p| p.stopped())
    }
    pub fn check(&self) -> std::io::Result<()> {
        self.commit(|| Ok(()))
    }
    pub fn commit<T>(&self, work: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
        fn guarded<T>(
            token: &Cancellation,
            work: &mut dyn FnMut() -> std::io::Result<T>,
        ) -> std::io::Result<T> {
            let stopped = token.signal.borrow();
            if *stopped {
                return Err(std::io::Error::other("Остановлено."));
            }
            if let Some(parent) = &token.parent {
                guarded(parent, work)
            } else {
                work()
            }
        }
        let mut work = Some(work);
        guarded(self, &mut || work.take().unwrap()())
    }
    async fn wait(&self) {
        let own = async {
            let _ = self.signal.subscribe().wait_for(|stopped| *stopped).await;
        };
        if let Some(parent) = &self.parent {
            tokio::select! { _ = own => {}, _ = Box::pin(parent.wait()) => {} }
        } else {
            own.await;
        }
    }
}

#[derive(Clone, Serialize)]
struct BlockState {
    task: u64,
    command: String,
    block: u32,
    action: String,
    state: &'static str,
    error: String,
    outputs: Vec<String>,
    #[serde(skip)]
    safe_results: Values,
}

#[derive(Clone, Deserialize)]
pub struct Breakpoint {
    command: String,
    block: u32,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum DebugMode {
    Running,
    Pause,
    Paused,
    Step,
    Continue,
}

struct Debugger {
    points: Vec<Breakpoint>,
    mode: DebugMode,
    wake: watch::Sender<u64>,
}
type Reply = oneshot::Sender<String>;
#[derive(Default, Serialize, Clone)]
pub struct Journal {
    status: String,
    lines: Vec<String>,
    question: String,
    #[serde(skip)]
    results: Values,
    processes: Vec<u32>,
    blocks: Vec<BlockState>,
    debugging: bool,
}
#[derive(Clone)]
struct Active {
    cancel: Cancellation,
    done: Cancellation,
}
impl Active {
    fn new(cancel: Cancellation) -> Self {
        Self {
            cancel,
            done: Cancellation::default(),
        }
    }
}
#[derive(Default)]
struct Session {
    log: Journal,
    answer: Option<oneshot::Sender<(String, Reply)>>,
    cancel: Option<Cancellation>,
    completion: Option<Cancellation>,
    jobs: HashMap<u32, Active>,
    tasks: HashMap<u64, Active>,
    next_task: u64,
    debugger: Option<Debugger>,
}
#[derive(Default, Clone)]
pub struct Engine(Arc<Mutex<Session>>, Option<Arc<PathBuf>>);
pub(super) struct Run {
    engine: Engine,
    reply: Option<Reply>,
    book: Arc<Book>,
    cat: Arc<Vec<catalog::Action>>,
    pub settings: Settings,
    budget: usize,
    cancel: Cancellation,
    pub service: Option<(u32, oneshot::Receiver<Result<()>>)>,
    pub undo: Vec<actions::Undo>,
    irreversible: Arc<Mutex<Vec<String>>>,
    spawned: Vec<u32>,
    selected: Option<String>,
}
impl Engine {
    pub fn with_history(path: &Path) -> Self {
        Self(
            Arc::default(),
            Some(Arc::new(path.with_file_name("command-history"))),
        )
    }

    pub async fn history(&self) -> Result<Vec<history::Record>> {
        let Some(path) = self.1.clone() else {
            return Ok(Vec::new());
        };
        tokio::task::spawn_blocking(move || history::read(&path))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("Не удалось прочитать историю запусков. {e}"))
    }

    pub async fn stop_and_wait(&self) {
        let completion = self.request_stop();
        if let Some(done) = completion {
            done.wait().await;
        }
    }

    fn request_stop(&self) -> Option<Cancellation> {
        let s = self.0.lock().unwrap();
        if let Some(cancel) = &s.cancel {
            cancel.stop();
        }
        s.completion.clone()
    }

    pub fn journal(&self) -> Journal {
        let s = self.0.lock().unwrap();
        Journal {
            status: s.log.status.clone(),
            lines: s.log.lines.clone(),
            question: s.log.question.clone(),
            processes: s.jobs.keys().copied().collect(),
            blocks: s.log.blocks.clone(),
            debugging: s.debugger.is_some(),
            ..Default::default()
        }
    }
    pub fn results(&self) -> Values {
        self.0.lock().unwrap().log.results.clone()
    }
    pub fn stop(&self, pid: Option<u32>) {
        let s = self.0.lock().unwrap();
        if let Some(pid) = pid {
            if let Some(job) = s.jobs.get(&pid) {
                job.cancel.stop();
            }
        } else if let Some(cancel) = &s.cancel {
            cancel.stop();
        }
    }

    pub async fn stop_job(&self, pid: u32) {
        let job = self.0.lock().unwrap().jobs.get(&pid).cloned();
        if let Some(job) = job {
            job.cancel.stop();
            job.done.wait().await;
        }
    }

    pub async fn shutdown(&self) {
        self.stop_and_wait().await;
        let jobs: Vec<_> = self.0.lock().unwrap().jobs.values().cloned().collect();
        for job in &jobs {
            job.cancel.stop();
        }
        for job in jobs {
            job.done.wait().await;
        }
    }

    pub async fn stop_block(&self, task: u64) -> Result<()> {
        let task = {
            let session = self.0.lock().unwrap();
            let task = session.tasks.get(&task).ok_or("Блок уже завершён.")?;
            task.cancel.stop();
            task.clone()
        };
        task.done.wait().await;
        Ok(())
    }
    pub fn set_breakpoints(&self, points: Vec<Breakpoint>) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        s.debugger.as_mut().ok_or("Нет сеанса отладки.")?.points = points;
        Ok(())
    }

    pub fn debug(&self, action: &str) -> Result<()> {
        let mut s = self.0.lock().unwrap();
        let dbg = s.debugger.as_mut().ok_or("Нет сеанса отладки.")?;
        dbg.mode = match (action, dbg.mode) {
            ("pause", DebugMode::Running) => DebugMode::Pause,
            ("step", DebugMode::Paused) => DebugMode::Step,
            ("continue", DebugMode::Paused) => DebugMode::Continue,
            _ => return Err("Действие недоступно в текущем состоянии отладки.".into()),
        };
        dbg.wake.send_modify(|signal| *signal += 1);
        Ok(())
    }
    pub async fn resume(&self, text: &str) -> Option<Result<String>> {
        let (tx, rx) = oneshot::channel();
        if text.to_lowercase() == "отмена"
            && let Some(done) = self.request_stop()
        {
            done.wait().await;
            return Some(Ok("Остановлено".into()));
        }
        {
            let mut s = self.0.lock().unwrap();
            let answer = s.answer.take()?;
            s.log.status = "Выполняется".into();
            s.log.question.clear();
            let _ = answer.send((text.into(), tx));
        }
        Some(rx.await.map_err(|_| "Остановлено".into()))
    }
    pub async fn start(&self, book: Book, hits: Vec<Hit>, settings: Settings) -> Result<String> {
        self.start_with_debug(book, hits, settings, None).await
    }
    pub async fn start_with_debug(
        &self,
        book: Book,
        hits: Vec<Hit>,
        settings: Settings,
        debug: Option<Vec<Breakpoint>>,
    ) -> Result<String> {
        book.validate()?;
        if hits.is_empty() {
            return Err("Команда не найдена.".into());
        }
        let (tx, rx) = oneshot::channel();
        let cancel = Cancellation::default();
        let completion = Cancellation::default();
        {
            let mut s = self.0.lock().unwrap();
            if s.completion.is_some() {
                return Err("Сначала завершите текущую команду.".into());
            }
            s.log = Journal {
                status: "Выполняется".into(),
                ..Default::default()
            };
            s.cancel = Some(cancel.clone());
            s.completion = Some(completion.clone());
            s.debugger = debug.map(|points| Debugger {
                points,
                mode: DebugMode::Pause,
                wake: watch::channel(0).0,
            });
        }
        let mut run = Run {
            engine: self.clone(),
            reply: Some(tx),
            book: Arc::new(book),
            cat: Arc::new(catalog()),
            settings,
            budget: 1000,
            cancel,
            service: None,
            undo: Vec::new(),
            irreversible: Arc::default(),
            spawned: Vec::new(),
            selected: None,
        };
        tokio::spawn(async move {
            let opened = if let Some(path) = run.engine.1.clone() {
                tokio::task::spawn_blocking(move || history::Entry::start(&path))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|entry| entry.map(Some).map_err(|e| e.to_string()))
            } else {
                Ok(None)
            };
            let (mut entry, result) = match opened {
                Ok(entry) => (entry, run.execute(hits).await),
                Err(e) => (
                    None,
                    Err(format!("Не удалось сохранить начало запуска. {e}")),
                ),
            };
            let stopped = {
                let mut s = run.engine.0.lock().unwrap();
                s.cancel = None;
                run.cancel.stopped()
            };
            if result.is_err() || stopped {
                run.rollback(0, 0).await;
                let irreversible = run.irreversible.lock().unwrap().join(", ");
                if !irreversible.is_empty() {
                    run.log(format!(
                        "Действия без автоматического отката: {irreversible}"
                    ));
                }
            }
            let (status, code, message) = {
                let mut s = run.engine.0.lock().unwrap();
                s.debugger = None;
                for (_, task) in s.tasks.drain() {
                    task.done.stop();
                }
                s.answer = None;
                s.log.question.clear();
                let (status, code, message) = match result {
                    _ if stopped => ("Остановлено", "cancelled", String::new()),
                    Err(e) => ("Ошибка", "error", e),
                    Ok(outputs) => (
                        "Выполнено",
                        "done",
                        if outputs.is_empty() {
                            s.log.lines.last().cloned().unwrap_or_default()
                        } else {
                            format_values(&outputs)
                        },
                    ),
                };
                if code == "error" {
                    s.log.lines.push(message.clone());
                }
                if let Some(entry) = &mut entry {
                    entry.record.command = run.selected.take();
                    entry.record.status = code.into();
                    entry.record.finished = Some(history::now());
                    entry.record.error =
                        (code == "error").then(|| "Не удалось выполнить команду.".into());
                    // Dynamic text stays in memory. Persist catalog output names,
                    // allowlisted status values and fixed diagnostics.
                    entry.record.blocks = s
                        .log
                        .blocks
                        .iter()
                        .map(|b| history::Block {
                            command: b.command.clone(),
                            block: b.block,
                            status: b.state.into(),
                            outputs: b.outputs.clone(),
                            results: b.safe_results.clone(),
                            action: b.action.clone(),
                            error: (b.state == "error")
                                .then(|| history::diagnostic(&b.error).into()),
                        })
                        .collect();
                }
                (status, code, message)
            };
            let persistence_error = if let Some(entry) = entry {
                match tokio::task::spawn_blocking(move || entry.persist()).await {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(e) => Some(e.to_string()),
                }
            } else {
                None
            };
            let mut s = run.engine.0.lock().unwrap();
            s.log.status = status.into();
            if let Some(error) = persistence_error {
                s.log
                    .lines
                    .push(format!("Не удалось сохранить итог запуска. {error}"));
            }
            s.completion = None;
            completion.stop();
            if let Some(tx) = run.reply.take() {
                let _ = tx.send(if code == "cancelled" {
                    status.into()
                } else {
                    format!("{status}. {message}")
                });
            }
        });
        rx.await.map_err(|_| "Выполнение прервано.".into())
    }
}
fn format_values(v: &Values) -> String {
    v.iter()
        .map(|(k, v)| format!("{k} = {v}"))
        .collect::<Vec<_>>()
        .join("\n")
}
impl Run {
    pub fn stop_token(&self) -> Cancellation {
        self.cancel.clone()
    }
    pub fn mark_irreversible(&self, title: &str) {
        self.irreversible.lock().unwrap().push(title.into());
    }
    pub fn log(&self, line: String) {
        self.engine.0.lock().unwrap().log.lines.push(line)
    }
    pub fn background(
        &mut self,
        mut child: tokio::process::Child,
        timeout: Option<std::time::Duration>,
    ) -> u32 {
        let pid = child.id().unwrap();
        let job = Active::new(Cancellation::default());
        self.engine.0.lock().unwrap().jobs.insert(pid, job.clone());
        let engine = Arc::downgrade(&self.engine.0);
        let (exit, result) = oneshot::channel();
        self.service = Some((pid, result));
        self.spawned.push(pid);
        tokio::spawn(async move {
            let expire = async {
                if let Some(t) = timeout {
                    tokio::time::sleep(t).await
                } else {
                    std::future::pending().await
                }
            };
            let mut group = actions::Group(Some(pid));
            let outcome = tokio::select! {
                status=child.wait()=>{
                    group.0=None;
                    match status {
                        Ok(s) if s.success()=>Ok(()),
                        Ok(s)=>Err(format!("Фоновый процесс {pid} завершился с кодом {}.",s.code().unwrap_or(-1))),
                        Err(e)=>Err(format!("Не удалось дождаться процесса {pid}. {e}"))
                    }
                },
                _=job.cancel.wait()=>Err(format!("Процесс {pid} остановлен.")),
                _=expire=>Err(format!("Истекло время работы процесса {pid}."))
            };
            drop(group);
            let _ = child.wait().await;
            let _ = exit.send(outcome);
            if let Some(e) = engine.upgrade() {
                e.lock().unwrap().jobs.remove(&pid);
            }
            job.done.stop();
        });
        pid
    }
    // Hand the current reply back to the caller, then suspend this exact stack
    // until the next turn supplies both an answer and its own reply channel.
    pub async fn ask(&mut self, q: &str) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.engine.0.lock().unwrap();
            s.log.status = "Ожидает ввода".into();
            s.log.question = q.into();
            s.answer = Some(tx);
            if let Some(reply) = self.reply.take() {
                let _ = reply.send(q.into());
            }
        }
        let (value, reply) = tokio::select! {
            biased;
            _ = self.cancel.wait() => {
                let mut s = self.engine.0.lock().unwrap();
                s.answer = None;
                s.log.question.clear();
                s.log.status = "Выполняется".into();
                return Err("Остановлено.".into());
            },
            answer = rx => answer.map_err(|_| "Остановлено")?,
        };
        self.reply = Some(reply);
        Ok(value)
    }
    pub async fn choose(&mut self, q: &str, options: &[String]) -> Result<usize> {
        if options.is_empty() {
            return Err("Нет доступных вариантов.".into());
        }
        let menu = options
            .iter()
            .enumerate()
            .map(|(i, v)| format!("{}. {v}", i + 1))
            .collect::<Vec<_>>()
            .join("\n");
        loop {
            let a = self.ask(&format!("{q}\n{menu}")).await?;
            if let Ok(i) = a.trim().parse::<usize>()
                && i > 0
                && i <= options.len()
            {
                return Ok(i - 1);
            }
            if let Some(i) = options.iter().position(|v| v == &a) {
                return Ok(i);
            }
        }
    }
    async fn resolve(&mut self, f: &Field, mut v: String, interactive: bool) -> Result<String> {
        loop {
            if v.is_empty() && f.optional {
                return Ok(v);
            }
            let mut error = format!("Укажите «{}».", f.label);
            if !v.is_empty() && check_value(f, &v).is_ok() {
                match f.kind.as_str() {
                    "project" | "dir" | "path" | "file" | "app" => {
                        let candidates = self.candidates(&f.kind, &v);
                        if candidates.len() == 1 {
                            return Ok(candidates[0].clone());
                        }
                        if !candidates.is_empty() {
                            let labels = if f.kind == "app" {
                                let installed = apps::list_installed_apps();
                                candidates
                                    .iter()
                                    .map(|path| {
                                        installed
                                            .iter()
                                            .find(|a| a.desktop_file == Path::new(path))
                                            .map_or_else(|| path.clone(), |a| a.label())
                                    })
                                    .collect()
                            } else {
                                candidates.clone()
                            };
                            let i = self
                                .choose(
                                    &format!("Несколько совпадений для «{v}». Выберите номер."),
                                    &labels,
                                )
                                .await?;
                            return Ok(candidates[i].clone());
                        }
                        error = format!("Не найдено «{v}». Уточните «{}».", f.label)
                    }
                    _ => return Ok(v),
                }
            }
            if !interactive {
                return Err(error);
            }
            if f.kind == "project" && self.book.projects.is_empty() {
                return Err("Сохраните проект в разделе «Команды» → «Примеры».".into());
            }
            let options = match f.kind.as_str() {
                "project" => self
                    .book
                    .projects
                    .iter()
                    .filter(|(_, path)| Path::new(path).is_dir())
                    .map(|(name, _)| name.clone())
                    .collect(),
                "choice" => f.choices.clone(),
                _ => vec![],
            };
            if f.kind == "project" && options.is_empty() {
                return Err("Проверьте пути сохранённых проектов.".into());
            }
            v = if options.is_empty() {
                self.ask(&error).await?
            } else {
                options[self.choose(&error, &options).await?].clone()
            };
        }
    }
    fn candidates(&self, kind: &str, v: &str) -> Vec<String> {
        let lower = v.to_lowercase();
        if kind == "app" {
            let apps = apps::list_installed_apps();
            let q = if lower == "дискорд" {
                "discord"
            } else {
                v
            };
            let mut found: Vec<_> = apps
                .iter()
                .filter(|a| {
                    a.desktop_file == Path::new(v)
                        || a.name.to_lowercase() == q.to_lowercase()
                        || a.command.eq_ignore_ascii_case(q)
                })
                .cloned()
                .collect();
            if found.is_empty() && !Path::new(q).is_absolute() {
                found = apps::find_matching_apps_with_confidence(q, &apps)
                    .into_iter()
                    .filter(|a| a.name_match)
                    .map(|a| a.app)
                    .collect()
            }
            return found
                .into_iter()
                .map(|a| a.desktop_file.display().to_string())
                .collect();
        }
        let mut paths = vec![];
        if kind == "project" {
            for (name, path) in &self.book.projects {
                if name.to_lowercase() == lower || path == v {
                    paths.push(PathBuf::from(path))
                }
            }
        } else if Path::new(v).is_absolute() {
            paths.push(PathBuf::from(v))
        } else if let Some(home) = directories::BaseDirs::new() {
            let home = home.home_dir();
            if lower == "домашняя папка" || v == "~" {
                paths.push(home.to_owned())
            } else if let Some(rest) = v.strip_prefix("~/") {
                paths.push(home.join(rest))
            } else {
                if let Some(user) = directories::UserDirs::new() {
                    let alias = match lower.as_str() {
                        "загрузки" | "загрузках" => user.download_dir(),
                        "документы" | "документах" => user.document_dir(),
                        "рабочий стол" | "рабочем столе" => {
                            user.desktop_dir()
                        }
                        _ => None,
                    };
                    if let Some(p) = alias
                        && p != home
                    {
                        paths.push(p.to_owned())
                    }
                }
                for d in std::iter::once(home.to_owned())
                    .chain(self.book.projects.values().map(PathBuf::from))
                {
                    let mut budget = 3000;
                    collect_paths(
                        &d,
                        &lower,
                        if kind == "dir" { 3 } else { 1 },
                        &mut budget,
                        &mut paths,
                    );
                }
            }
        }
        paths.sort();
        paths.dedup();
        paths
            .into_iter()
            .filter(|p| {
                p.is_absolute()
                    && match kind {
                        "file" => p.is_file(),
                        "path" => p.symlink_metadata().is_ok(),
                        _ => p.is_dir(),
                    }
            })
            .map(|p| p.display().to_string())
            .collect()
    }
    async fn rollback(&mut self, mark: usize, job_mark: usize) {
        let jobs = self.spawned.split_off(job_mark);
        if self
            .service
            .as_ref()
            .is_some_and(|(pid, _)| jobs.contains(pid))
        {
            self.service = None;
        }
        for pid in &jobs {
            self.engine.stop(Some(*pid));
        }
        for pid in jobs {
            self.engine.stop_job(pid).await;
        }
        // Wait for each inverse operation before undoing the preceding action.
        for undo in self.undo.split_off(mark).into_iter().rev() {
            match tokio::task::spawn_blocking(move || undo.apply()).await {
                Ok(Ok(())) => self.log("Изменение отменено.".into()),
                Ok(Err(e)) => self.log(format!("Не удалось отменить изменение. {e}")),
                Err(e) => self.log(format!("Откат прерван. {e}")),
            }
        }
    }

    async fn debug_gate(&self, command: &str, block: u32, task: u64) -> Result<()> {
        loop {
            let mut wake = {
                let mut s = self.engine.0.lock().unwrap();
                let Some(dbg) = s.debugger.as_mut() else {
                    return Ok(());
                };
                let should_pause = dbg.mode == DebugMode::Pause
                    || dbg.mode == DebugMode::Running
                        && dbg
                            .points
                            .iter()
                            .any(|p| p.command == command && p.block == block);
                if should_pause {
                    dbg.mode = DebugMode::Paused;
                }
                match dbg.mode {
                    DebugMode::Running => return Ok(()),
                    DebugMode::Continue | DebugMode::Step => {
                        dbg.mode = if dbg.mode == DebugMode::Step {
                            DebugMode::Pause
                        } else {
                            DebugMode::Running
                        };
                        s.log.status = "Выполняется".into();
                        s.log
                            .blocks
                            .iter_mut()
                            .find(|block| block.task == task)
                            .unwrap()
                            .state = "running";
                        return Ok(());
                    }
                    _ => {}
                }
                let wake = dbg.wake.subscribe();
                s.log.status = "Пауза".into();
                s.log
                    .blocks
                    .iter_mut()
                    .find(|block| block.task == task)
                    .unwrap()
                    .state = "paused";
                wake
            };
            tokio::select! {
                biased;
                _ = self.cancel.wait() => {
                    self.engine.0.lock().unwrap().log.status = "Выполняется".into();
                    return Err("Остановлено.".into());
                },
                _ = wake.changed() => {},
            }
        }
    }

    fn register_block(&mut self, command: &Command, block: u32) -> Result<(u64, Cancellation)> {
        self.budget = self
            .budget
            .checked_sub(1)
            .ok_or("Превышен предел в 1000 шагов.")?;
        let token = self.cancel.child();
        let mut s = self.engine.0.lock().unwrap();
        s.next_task += 1;
        let task = s.next_task;
        s.log.blocks.push(BlockState {
            task,
            command: command.id.clone(),
            block,
            action: command.node(block).action.clone(),
            state: "running",
            error: String::new(),
            outputs: Vec::new(),
            safe_results: Values::new(),
        });
        s.tasks.insert(task, Active::new(token.clone()));
        Ok((task, token))
    }

    fn finish_block(
        &self,
        task: u64,
        c: &Command,
        a: &catalog::Action,
        token: &Cancellation,
        outcome: Result<Values>,
        results: &mut Values,
    ) -> Result<&'static str> {
        let mut s = self.engine.0.lock().unwrap();
        let state = &mut s
            .log
            .blocks
            .iter_mut()
            .find(|block| block.task == task)
            .unwrap();
        let id = state.block;
        let title = format!("{} · №{id} {}", c.name, a.title);
        match outcome {
            Ok(out) => {
                state.state = "done";
                state.safe_results = history::safe_results(&a.id, &out);
                state.outputs = a
                    .outputs
                    .iter()
                    .filter(|f| out.contains_key(&f.name))
                    .map(|f| f.name.clone())
                    .collect();
                let route = match out.get("condition").map(String::as_str) {
                    Some("true") if a.id == "branch" => "yes",
                    Some("false") if a.id == "branch" => "no",
                    _ => "",
                };
                let msg = if a.external_request() {
                    "Запрос отправлен"
                } else {
                    "Выполнено"
                };
                s.log.lines.push(format!(
                    "{title} — {msg} {}",
                    format_values(&out).chars().take(500).collect::<String>()
                ));
                for (name, value) in out {
                    s.log
                        .results
                        .insert(format!("{}.{id}.{name}", c.id), value.clone());
                    results.insert(format!("{id}.{name}"), value);
                }
                Ok(route)
            }
            Err(error) => {
                state.state = if token.stopped() {
                    "cancelled"
                } else {
                    "error"
                };
                state.error = error.clone();
                let error = format!("{title} — {error}");
                if self.cancel.stopped()
                    || c.connections
                        .iter()
                        .any(|e| e.from == id && e.when == "error")
                {
                    s.log.lines.push(error);
                    Ok("error")
                } else if token.stopped() {
                    // Individual cancellation skips this branch and leaves other branches active.
                    s.log.lines.push(error);
                    Ok("cancelled")
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn execute(&mut self, hits: Vec<Hit>) -> Result<Values> {
        let i = if hits.len() == 1 {
            0
        } else {
            self.choose(
                "Выберите команду",
                &hits
                    .iter()
                    .map(|h| format!("{} ({})", h.name, h.id))
                    .collect::<Vec<_>>(),
            )
            .await?
        };
        let hit = &hits[i];
        self.selected = Some(hit.id.clone());
        self.call(&hit.id, hit.values.clone()).await
    }
    fn preflight_command(
        &mut self,
        command: &Command,
        inputs: &Values,
        order: &[u32],
    ) -> Result<()> {
        let mut expected = HashSet::from([command.root]);
        for id in order.iter().copied() {
            if !expected.contains(&id) {
                continue;
            }
            self.cancel.check().map_err(|e| e.to_string())?;
            if command
                .connections
                .iter()
                .any(|e| e.from == id && e.when == "error")
            {
                continue;
            }
            if id != command.root {
                let b = command.node(id);
                let a = self.cat.iter().find(|a| a.id == b.action).unwrap().clone();
                let known = b
                    .fields
                    .iter()
                    .filter_map(|(key, source)| {
                        let value = match source.source.as_str() {
                            "input" => inputs.get(&source.value)?,
                            "output" => return None,
                            _ => &source.value,
                        };
                        Some((key.clone(), value.clone()))
                    })
                    .collect();
                let result = if a.unavailable.is_empty() {
                    a.check_static(&known)
                } else {
                    Err(a.unavailable.clone())
                };
                if let Err(e) = result {
                    let (task, token) = self.register_block(command, id)?;
                    let running = self.engine.0.lock().unwrap().tasks.remove(&task).unwrap();
                    let outcome =
                        self.finish_block(task, command, &a, &token, Err(e), &mut Values::new());
                    running.done.stop();
                    return outcome.map(|_| ());
                }
            }
            expected.extend(
                command
                    .connections
                    .iter()
                    .filter(|e| e.from == id && e.when.is_empty())
                    .map(|e| e.to),
            );
        }
        Ok(())
    }

    async fn call(&mut self, id: &str, mut inputs: Values) -> Result<Values> {
        let c = self.book.get(id)?.clone();
        if inputs
            .keys()
            .any(|key| !c.inputs.iter().any(|f| &f.name == key))
        {
            return Err("Проверьте входные параметры.".into());
        }
        if c.blocks.iter().any(|b| b.action == "unresolved") {
            return Err("Нужно настроить действие в разделе «Команды».".into());
        }
        for f in &c.inputs {
            let value = inputs.remove(&f.name).unwrap_or_else(|| f.default.clone());
            let v = self.resolve(f, value, true).await?;
            inputs.insert(f.name.clone(), v);
        }
        let mut results = Values::new();
        let mut pending = c.order()?;
        self.preflight_command(&c, &inputs, &pending)?;
        pending.retain(|id| *id != c.root);
        let mut settled = HashSet::from([c.root]);
        let mut active = HashSet::from([c.root]);
        let activate = |id, route: &str, active: &mut HashSet<u32>| {
            active.extend(
                c.connections
                    .iter()
                    .filter(|e| e.from == id && e.when == route)
                    .map(|e| e.to),
            );
        };
        activate(c.root, "", &mut active);
        let mut running = tokio::task::JoinSet::new();
        let debug = self.engine.0.lock().unwrap().debugger.is_some();
        let limit = std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
        let execution = async {
            while !pending.is_empty() || !running.is_empty() {
                self.cancel.check().map_err(|e| e.to_string())?;
                let ready = pending.iter().position(|id| {
                    let available = c.connections.iter().filter(|e| e.to == *id)
                        .all(|e| settled.contains(&e.from));
                    available && (!active.contains(id) || running.is_empty()
                        || running.len() < limit && !debug && self.cat.iter()
                            .any(|a| a.id == c.node(*id).action && a.parallel_safe()))
                });
                if let Some(index) = ready {
                    let id = pending[index];
                    if !active.contains(&id) {
                        pending.remove(index);
                        settled.insert(id);
                        self.engine.0.lock().unwrap().log.blocks.push(BlockState {
                            task: 0, command: c.id.clone(), block: id, action: c.node(id).action.clone(), state: "skipped",
                            error: String::new(), outputs: Vec::new(), safe_results: Values::new(),
                        });
                        continue;
                    }
                    let node = c.node(id);
                    let a = self.cat.iter().find(|a| a.id == node.action).unwrap().clone();
                    let parallel = !debug && a.parallel_safe();
                    if running.is_empty() || parallel && running.len() < limit {
                        pending.remove(index);
                        let (task, token) = self.register_block(&c, id)?;
                        self.log(format!("{} · №{id} {}…", c.name, a.title));
                        if parallel {
                            let mut worker = Run {
                                engine: self.engine.clone(), reply: None, book: self.book.clone(), cat: self.cat.clone(),
                                settings: self.settings.clone(), budget: 0, cancel: token.clone(), service: None,
                                undo: Vec::new(), irreversible: self.irreversible.clone(), spawned: Vec::new(),
                                selected: None,
                            };
                            let args = Self::arguments(node, &inputs, &results);
                            running.spawn(async move {
                                let outcome = match args {
                                    Ok(args) => worker.perform(&a, args).await,
                                    Err(e) => Err(e),
                                };
                                (id, task, a, token, outcome)
                            });
                            continue;
                        }
                        let previous = std::mem::replace(&mut self.cancel, token.clone());
                        let mark = self.undo.len();
                        let job_mark = self.spawned.len();
                        let outcome = match self.debug_gate(&c.id, id, task).await {
                            Ok(()) => self.step(node, &a, &inputs, &results).await,
                            Err(e) => Err(e),
                        };
                        self.cancel = previous;
                        let active_task = self.engine.0.lock().unwrap().tasks.remove(&task).unwrap();
                        let outcome = if token.stopped() { Err("Остановлено.".into()) } else { outcome };
                        if outcome.is_err() || token.stopped() {
                            self.rollback(mark, job_mark).await;
                        }
                        let route = self.finish_block(task, &c, &a, &token, outcome, &mut results);
                        active_task.done.stop();
                        let route = route?;
                        settled.insert(id);
                        activate(id, route, &mut active);
                        continue;
                    }
                }
                let (id, task, a, token, outcome) = tokio::select! {
                    biased;
                    _ = self.cancel.wait() => return Err("Остановлено.".into()),
                    finished = running.join_next() => finished.ok_or("Нет доступного блока.")?.map_err(|e| e.to_string())?,
                };
                let active_task = self.engine.0.lock().unwrap().tasks.remove(&task).unwrap();
                let outcome = if token.stopped() { Err("Остановлено.".into()) } else { outcome };
                let route = self.finish_block(task, &c, &a, &token, outcome, &mut results);
                active_task.done.stop();
                let route = route?;
                settled.insert(id);
                activate(id, route, &mut active);
            }
            Ok::<(), String>(())
        }.await;
        if execution.is_err() {
            running.shutdown().await;
            let mut s = self.engine.0.lock().unwrap();
            let tasks: Vec<_> = s
                .log
                .blocks
                .iter()
                .filter(|b| b.command == c.id && b.state == "running")
                .map(|b| b.task)
                .collect();
            for task in tasks {
                if let Some(active) = s.tasks.remove(&task) {
                    active.done.stop();
                }
                s.log
                    .blocks
                    .iter_mut()
                    .find(|block| block.task == task)
                    .unwrap()
                    .state = "cancelled";
            }
        }
        execution?;
        c.outputs
            .iter()
            .map(|(k, v)| Ok((k.clone(), results.get(v).ok_or("Нет результата.")?.clone())))
            .collect()
    }
    async fn step(
        &mut self,
        b: &Node,
        a: &catalog::Action,
        inputs: &Values,
        results: &Values,
    ) -> Result<Values> {
        let args = Self::arguments(b, inputs, results)?;
        if b.action == "call" {
            return Box::pin(self.call(&b.command, args)).await;
        }
        if b.action == "repeat" {
            let args = self.resolve_arguments(a, args).await?;
            let key = self.book.get(&b.command)?.inputs[0].name.clone();
            if args["items"].lines().count() > 50 {
                return Err("Допускается до 50 повторов.".into());
            }
            for item in args["items"].lines() {
                Box::pin(self.call(&b.command, Values::from([(key.clone(), item.into())]))).await?;
            }
            return Ok(Values::new());
        }
        self.perform(a, args).await
    }

    fn arguments(b: &Node, inputs: &Values, results: &Values) -> Result<Values> {
        b.fields
            .iter()
            .map(|(key, s)| {
                let value = match s.source.as_str() {
                    "input" => inputs.get(&s.value).ok_or("Нет входного параметра.")?,
                    "output" => results.get(&s.value).ok_or("Нет результата блока.")?,
                    _ => &s.value,
                };
                Ok((key.clone(), value.clone()))
            })
            .collect()
    }

    async fn resolve_arguments(&mut self, a: &catalog::Action, mut args: Values) -> Result<Values> {
        self.cancel.check().map_err(|e| e.to_string())?;
        if !a.unavailable.is_empty() {
            return Err(a.unavailable.clone());
        }
        for f in &a.fields {
            let v = args.remove(&f.name).unwrap_or_default();
            let val = self.resolve(f, v, false).await?;
            args.insert(f.name.clone(), val);
        }
        Ok(args)
    }

    async fn perform(&mut self, a: &catalog::Action, args: Values) -> Result<Values> {
        let args = self.resolve_arguments(a, args).await?;
        a.preflight(&args)?;
        if a.reversible() {
            return self.action(a, &args).await;
        }
        if a.irreversible() && !matches!(a.id.as_str(), "timer" | "notify") {
            self.mark_irreversible(&a.title);
        }
        let cancel = self.cancel.clone();
        tokio::select! {
            biased;
            _ = cancel.wait() => Err("Остановлено.".into()),
            result = self.action(a, &args) => result,
        }
    }
}

fn collect_paths(
    dir: &Path,
    name: &str,
    depth: usize,
    budget: &mut usize,
    found: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children = vec![];
    for entry in entries.flatten() {
        if *budget == 0 {
            return;
        }
        *budget -= 1;
        let file = entry.file_name();
        if file.to_string_lossy().to_lowercase() == name {
            found.push(entry.path())
        }
        if depth > 1
            && !file.to_string_lossy().starts_with('.')
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            children.push(entry.path())
        }
    }
    for child in children {
        if *budget == 0 {
            break;
        }
        collect_paths(&child, name, depth - 1, budget, found)
    }
}
