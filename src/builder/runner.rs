use super::*;
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;
use zoky_app::config::Settings;

type Reply = oneshot::Sender<String>;
#[derive(Default, Serialize, Clone)]
pub struct Journal {
    status: String,
    lines: Vec<String>,
    question: String,
    #[serde(skip)]
    results: Values,
    processes: Vec<u32>,
}
#[derive(Default)]
struct Session {
    log: Journal,
    answer: Option<oneshot::Sender<(String, Reply)>>,
    cancel: Option<oneshot::Sender<()>>,
    jobs: HashMap<u32, oneshot::Sender<()>>,
}
#[derive(Default, Clone)]
pub struct Engine(Arc<Mutex<Session>>);
pub(super) struct Run {
    engine: Engine,
    reply: Option<Reply>,
    book: Book,
    cat: Vec<catalog::Action>,
    pub settings: Settings,
    budget: usize,
    pub service: Option<oneshot::Receiver<Result<()>>>,
}
impl Engine {
    pub fn journal(&self) -> Journal {
        let s = self.0.lock().unwrap();
        Journal {
            status: s.log.status.clone(),
            lines: s.log.lines.clone(),
            question: s.log.question.clone(),
            processes: s.jobs.keys().copied().collect(),
            ..Default::default()
        }
    }
    pub fn results(&self) -> Values {
        self.0.lock().unwrap().log.results.clone()
    }
    pub fn stop(&self, pid: Option<u32>) {
        let mut s = self.0.lock().unwrap();
        if let Some(pid) = pid {
            if let Some(tx) = s.jobs.remove(&pid) {
                let _ = tx.send(());
            }
        } else if let Some(tx) = s.cancel.take() {
            let _ = tx.send(());
        }
    }
    pub async fn resume(&self, text: &str) -> Option<Result<String>> {
        let (tx, rx) = oneshot::channel();
        {
            let mut s = self.0.lock().unwrap();
            if text.to_lowercase() == "отмена" && s.cancel.is_some() {
                drop(s);
                self.stop(None);
                return Some(Ok("Остановлено".into()));
            }
            let answer = s.answer.take()?;
            s.log.status = "Выполняется".into();
            s.log.question.clear();
            let _ = answer.send((text.into(), tx));
        }
        Some(rx.await.map_err(|_| "Остановлено".into()))
    }
    pub async fn start(&self, book: Book, hits: Vec<Hit>, settings: Settings) -> Result<String> {
        book.validate()?;
        if hits.is_empty() {
            return Err("Команда не найдена.".into());
        }
        let (tx, rx) = oneshot::channel();
        let (cancel, stopped) = oneshot::channel();
        {
            let mut s = self.0.lock().unwrap();
            if s.cancel.is_some()
                || matches!(s.log.status.as_str(), "Выполняется" | "Ожидает ввода")
            {
                return Err("Сначала завершите текущую команду.".into());
            }
            s.log = Journal {
                status: "Выполняется".into(),
                ..Default::default()
            };
            s.cancel = Some(cancel);
        }
        let mut run = Run {
            engine: self.clone(),
            reply: Some(tx),
            book,
            cat: catalog(),
            settings,
            budget: 1000,
            service: None,
        };
        tokio::spawn(async move {
            let result = tokio::select! {biased; _=stopped=>None,v=run.execute(hits)=>Some(v)};
            let mut s = run.engine.0.lock().unwrap();
            s.cancel = None;
            s.answer = None;
            s.log.question.clear();
            let (status, msg) = match result {
                None => ("Остановлено", String::new()),
                Some(Err(e)) => ("Ошибка", e),
                Some(Ok(outputs)) => (
                    "Выполнено",
                    if outputs.is_empty() {
                        s.log.lines.last().cloned().unwrap_or_default()
                    } else {
                        format_values(&outputs)
                    },
                ),
            };
            s.log.status = status.into();
            if !msg.is_empty() && status == "Ошибка" {
                s.log.lines.push(msg.clone())
            }
            if let Some(tx) = run.reply.take() {
                let _ = tx.send(format!("{status}. {msg}"));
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
    pub fn log(&self, line: String) {
        self.engine.0.lock().unwrap().log.lines.push(line)
    }
    pub fn background(
        &mut self,
        mut child: tokio::process::Child,
        timeout: Option<std::time::Duration>,
    ) -> u32 {
        let pid = child.id().unwrap();
        let (tx, rx) = oneshot::channel();
        self.engine.0.lock().unwrap().jobs.insert(pid, tx);
        let engine = Arc::downgrade(&self.engine.0);
        let (exit, result) = oneshot::channel();
        self.service = Some(result);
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
                _=rx=>Err(format!("Процесс {pid} остановлен.")),
                _=expire=>Err(format!("Истекло время работы процесса {pid}."))
            };
            let _ = exit.send(outcome);
            drop(group);
            if let Some(e) = engine.upgrade() {
                e.lock().unwrap().jobs.remove(&pid);
            }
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
            let _ = self.reply.take().unwrap().send(q.into());
        }
        let (value, reply) = rx.await.map_err(|_| "Остановлено")?;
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
                        "path" => p.exists(),
                        _ => p.is_dir(),
                    }
            })
            .map(|p| p.display().to_string())
            .collect()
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
        self.call(&hit.id, hit.values.clone()).await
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
        let mut active = HashSet::from([c.root]);
        for id in c.order()? {
            tokio::task::yield_now().await;
            if !active.contains(&id) {
                continue;
            }
            let b = c.node(id);
            let mut route = "";
            if id != c.root {
                self.budget = self
                    .budget
                    .checked_sub(1)
                    .ok_or("Превышен предел в 1000 шагов.")?;
                let a = self.cat.iter().find(|a| a.id == b.action).unwrap().clone();
                let title = format!("{} · №{id} {}", c.name, a.title);
                self.log(format!("{title}…"));
                match self.step(b, &a, &inputs, &results).await {
                    Ok(out) => {
                        if b.action == "branch" {
                            route = if out["condition"] == "true" {
                                "yes"
                            } else {
                                "no"
                            }
                        }
                        let msg = if matches!(
                            b.action.as_str(),
                            "launch"
                                | "editor"
                                | "open"
                                | "browser"
                                | "terminal"
                                | "url"
                                | "video"
                                | "pages"
                                | "youtube"
                                | "search"
                                | "close"
                        ) {
                            "Запрос отправлен"
                        } else {
                            "Выполнено"
                        };
                        self.log(format!(
                            "{title} — {msg} {}",
                            format_values(&out).chars().take(500).collect::<String>()
                        ));
                        for (name, v) in out {
                            self.engine
                                .0
                                .lock()
                                .unwrap()
                                .log
                                .results
                                .insert(format!("{}.{id}.{name}", c.id), v.clone());
                            results.insert(format!("{id}.{name}"), v);
                        }
                    }
                    Err(e) => {
                        let error = format!("{title} — {e}");
                        if !c
                            .connections
                            .iter()
                            .any(|e| e.from == id && e.when == "error")
                        {
                            return Err(error);
                        }
                        self.log(error);
                        route = "error"
                    }
                }
            }
            for e in &c.connections {
                if e.from == id && e.when == route {
                    active.insert(e.to);
                }
            }
        }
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
        if !a.unavailable.is_empty() {
            return Err(a.unavailable.clone());
        }
        let mut args = Values::new();
        for (key, s) in &b.fields {
            let val = match s.source.as_str() {
                "input" => &inputs[&s.value],
                "output" => results.get(&s.value).ok_or("Нет результата блока.")?,
                _ => &s.value,
            };
            args.insert(key.clone(), val.clone());
        }
        if b.action == "call" {
            return Box::pin(self.call(&b.command, args)).await;
        }
        for f in &a.fields {
            let v = args.remove(&f.name).unwrap_or_default();
            let val = self.resolve(f, v, false).await?;
            args.insert(f.name.clone(), val);
        }
        if b.action == "repeat" {
            let key = self.book.get(&b.command)?.inputs[0].name.clone();
            if args["items"].lines().count() > 50 {
                return Err("Допускается до 50 повторов.".into());
            }
            for item in args["items"].lines() {
                Box::pin(self.call(&b.command, Values::from([(key.clone(), item.into())]))).await?;
            }
            return Ok(Values::new());
        }
        self.action(a, &args).await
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
