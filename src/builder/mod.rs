mod actions;
pub mod assistant;
mod catalog;
mod history;
mod runner;
use crate::{desktop, scenarios};
pub use catalog::catalog;
pub use history::Record as RunRecord;
use regex::Regex;
pub use runner::{Breakpoint, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap as Map, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};
use zoky_app::apps;
type Values = Map<String, String>;
type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Default, Serialize, Deserialize, Debug, PartialEq)]
#[serde(default)]
pub struct Field {
    name: String,
    label: String,
    kind: String,
    optional: bool,
    default: String,
    choices: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Source {
    source: String,
    value: String,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Node {
    id: u32,
    x: f64,
    y: f64,
    text: String,
    action: String,
    #[serde(default)]
    fields: Map<String, Source>,
    #[serde(default)]
    command: String,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Edge {
    from: u32,
    to: u32,
    #[serde(default)]
    when: String,
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct Command {
    id: String,
    name: String,
    phrases: Vec<String>,
    inputs: Vec<Field>,
    outputs: Map<String, String>,
    root: u32,
    blocks: Vec<Node>,
    connections: Vec<Edge>,
}
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct Book {
    version: u32,
    commands: Vec<Command>,
    projects: Values,
}

fn literal(v: &str) -> Source {
    Source {
        source: "literal".into(),
        value: v.into(),
    }
}
fn convert(text: &str) -> (&'static str, Map<String, Source>) {
    let mut fields = Map::new();
    let s = scenarios::normalize_trigger(text);
    let id = match s.as_str() {
        "открой терминал" | "запусти терминал" => "terminal",
        "открой браузер" | "запусти браузер" => "browser",
        "пауза" | "поставь на паузу" => "pause",
        "продолжи воспроизведение" => "play",
        "следующий трек" => "next",
        "предыдущий трек" => "previous",
        "который час" | "сколько времени" => "time",
        _ => {
            if s.starts_with("перемотай ")
                && !s.contains(" и ")
                && let Some(seconds) = crate::state::detect_seek_request(text)
            {
                fields.insert("seconds".into(), literal(&seconds));
                return ("seek", fields);
            }
            if let Some(q) = apps::extract_launch_query(text) {
                if reqwest::Url::parse(&q).is_ok_and(|u| matches!(u.scheme(), "http" | "https")) {
                    fields.insert("url".into(), literal(&q));
                    return ("url", fields);
                }
                let lower = q.to_lowercase();
                let dir = match lower.as_str() {
                    "домашнюю папку" | "домашняя папка" => {
                        "Домашняя папка"
                    }
                    "загрузки" | "документы" | "рабочий стол" => &q,
                    _ => "",
                };
                if !dir.is_empty() {
                    fields.insert("path".into(), literal(dir));
                    return ("open", fields);
                }
                let query = if lower == "дискорд" {
                    "discord"
                } else {
                    &q
                };
                let exact: Vec<_> =
                    apps::find_matching_apps_with_confidence(query, &apps::list_installed_apps())
                        .into_iter()
                        .filter(|a| a.exact_name)
                        .map(|a| a.app)
                        .collect();
                if let [a] = exact.as_slice() {
                    fields.insert("app".into(), literal(&a.desktop_file.to_string_lossy()));
                    return ("launch", fields);
                }
                if exact.is_empty()
                    && let Some((_, url)) =
                        crate::state::SITES.iter().find(|(name, _)| *name == lower)
                {
                    fields.insert("url".into(), literal(&format!("https://{url}")));
                    return ("url", fields);
                }
            }
            "unresolved"
        }
    };
    (id, fields)
}
pub fn load(path: &Path) -> Result<Book> {
    let file = path.with_file_name("commands.json");
    if file.try_exists().map_err(|e| e.to_string())? {
        let book: Book = serde_json::from_slice(&fs::read(file).map_err(|e| e.to_string())?)
            .map_err(|e| format!("Ошибка чтения команд. {e}"))?;
        if book.version != 1 {
            return Err("Версия команд не поддерживается.".into());
        }
        return Ok(book);
    }
    let old = scenarios::load(path)?;
    old.workflows()?;
    let mut book = Book {
        version: 1,
        commands: vec![],
        projects: Values::new(),
    };
    let mut graph = HashMap::<_, Vec<_>>::new();
    for e in &old.connections {
        graph.entry(e.from).or_default().push(e.to)
    }
    for root in old.trigger_block_ids {
        let ids = scenarios::visit(root, &graph)?;
        let mut blocks = vec![];
        let mut phrase = String::new();
        for b in old.blocks.iter().filter(|b| ids.contains(&b.id)) {
            let (action, fields) = if root == b.id {
                phrase = b.text.clone();
                ("trigger", Map::new())
            } else {
                convert(&b.text)
            };
            blocks.push(Node {
                id: b.id,
                text: b.text.clone(),
                x: b.x,
                y: b.y,
                action: action.into(),
                fields,
                command: String::new(),
            });
        }
        let connections = old
            .connections
            .iter()
            .filter(|e| ids.contains(&e.from))
            .map(|e| Edge {
                from: e.from,
                to: e.to,
                when: String::new(),
            })
            .collect();
        book.commands.push(Command {
            id: format!("legacy-{root}"),
            name: old
                .names
                .get(&root)
                .filter(|s| !s.is_empty())
                .unwrap_or(&phrase)
                .clone(),
            phrases: vec![phrase],
            inputs: vec![],
            outputs: Map::new(),
            root,
            blocks,
            connections,
        });
    }
    Ok(book)
}
#[derive(Serialize)]
pub struct SaveReport {
    pub book: Book,
    pub errors: Values,
}

pub fn save(path: &Path, book: &Book) -> Result<()> {
    let report = save_partial(path, book)?;
    if report.errors.is_empty() {
        Ok(())
    } else {
        Err(report.errors.into_values().collect::<Vec<_>>().join("\n"))
    }
}

pub fn save_partial(path: &Path, desired: &Book) -> Result<SaveReport> {
    save_against(path, desired, None)
}

pub fn save_against(path: &Path, desired: &Book, base: Option<&Book>) -> Result<SaveReport> {
    use std::{
        io::Write,
        os::unix::fs::OpenOptionsExt,
        sync::atomic::{AtomicU64, Ordering},
    };
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    if desired.version != 1 {
        return Err("Неизвестная версия команд.".into());
    }
    let file = path.with_file_name("commands.json");
    fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
    let lock = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(file.with_extension("lock"))
        .map_err(|e| e.to_string())?;
    lock.lock().map_err(|e| e.to_string())?;

    let mut errors = Values::new();
    let updated = if let Some(base) = base {
        let latest = load(path)?;
        Some(rebase_book(base, desired, &latest, &mut errors))
    } else {
        None
    };
    let desired = updated.as_ref().unwrap_or(desired);
    let mut report = SaveReport {
        book: desired.clone(),
        errors,
    };
    if desired.validate().is_err() {
        let previous = load(path)?;
        let mut projects = desired.projects.clone();
        projects.retain(|name, dir| {
            if !name.trim().is_empty() && Path::new(dir).is_absolute() {
                return true;
            }
            report.errors.insert(
                format!("project:{name}"),
                format!("Для проекта «{name}» нужны имя и полный путь."),
            );
            false
        });
        for (name, dir) in previous.projects {
            if report.errors.contains_key(&format!("project:{name}")) {
                projects.insert(name, dir);
            }
        }
        let mut book = Book {
            version: 1,
            commands: previous.commands,
            projects,
        };
        let mut pending = Vec::new();
        let mut counts = HashMap::new();
        for c in &desired.commands {
            *counts.entry(&c.id).or_insert(0) += 1;
        }
        for c in &desired.commands {
            if counts[&c.id] > 1 {
                report.errors.insert(
                    c.id.clone(),
                    format!("«{}» — повторяется идентификатор.", c.name),
                );
            } else if book.get(&c.id).ok() != Some(c) {
                pending.push((c.id.clone(), Some(c)));
            }
        }
        for c in &book.commands {
            if !counts.contains_key(&c.id) {
                pending.push((c.id.clone(), None));
            }
        }

        // Callee signature changes may require updating several callers together.
        // If a related edit fails, try its directed dependencies and then the edit alone.
        while !pending.is_empty() {
            let all = patch_book(&book, &pending);
            if all.validate().is_ok() {
                book = all;
                for (id, _) in &pending {
                    report.errors.remove(id);
                }
                break;
            }
            let mut applied = Vec::new();
            for (id, command) in &pending {
                let attempts = [
                    related_changes(&book, &pending, id, true),
                    related_changes(&book, &pending, id, false),
                    vec![(id.clone(), *command)],
                ];
                let mut last_error = String::new();
                let mut tried = HashSet::new();
                for changes in attempts {
                    if !tried.insert(
                        changes
                            .iter()
                            .map(|(key, _)| key.clone())
                            .collect::<Vec<_>>(),
                    ) {
                        continue;
                    }
                    let candidate = patch_book(&book, &changes);
                    match candidate.validate() {
                        Ok(()) => {
                            book = candidate;
                            for (key, _) in &changes {
                                report.errors.remove(key);
                            }
                            applied = changes;
                            break;
                        }
                        Err(e) => last_error = e,
                    }
                }
                if !applied.is_empty() {
                    break;
                }
                let name = command.map(|c| c.name.as_str()).unwrap_or(id);
                report
                    .errors
                    .insert(id.clone(), format!("«{name}» — {last_error}"));
            }
            if applied.is_empty() {
                break;
            }
            pending.retain(|(key, _)| !applied.iter().any(|(id, _)| id == key));
        }
        book.validate()?;
        report.book = book;
    }

    let (temp, mut out) = loop {
        let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = file.with_extension(format!("{}-{serial}.tmp", std::process::id()));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
        {
            Ok(out) => break (temp, out),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Не удалось сохранить команды. {e}")),
        }
    };
    let mut write = || -> std::io::Result<()> {
        out.write_all(&serde_json::to_vec_pretty(&report.book)?)?;
        out.sync_all()?;
        fs::rename(&temp, &file)?;
        fs::File::open(file.parent().unwrap())?.sync_all()
    };
    if let Err(e) = write() {
        let _ = fs::remove_file(temp);
        return Err(format!("Не удалось сохранить команды. {e}"));
    }
    Ok(report)
}

fn rebase_book(base: &Book, draft: &Book, latest: &Book, errors: &mut Values) -> Book {
    let pick = |before, edited, actual| {
        if actual == before || actual == edited {
            Some(edited)
        } else if edited == before {
            Some(actual)
        } else {
            None
        }
    };
    let mut result = draft.clone();
    let mut seen = HashSet::new();
    let ids = draft
        .commands
        .iter()
        .chain(&latest.commands)
        .chain(&base.commands)
        .filter_map(|c| seen.insert(&c.id).then_some(&c.id))
        .collect::<Vec<_>>();
    result.commands.clear();
    for id in ids {
        let edits = draft
            .commands
            .iter()
            .filter(|c| &c.id == id)
            .collect::<Vec<_>>();
        let edited = edits.first().copied();
        let actual = latest.get(id).ok();
        if edits.len() > 1 {
            result.commands.extend(edits.into_iter().cloned());
            continue;
        }
        let before = base.get(id).ok();
        if let Some(selected) = pick(before, edited, actual) {
            result.commands.extend(selected.cloned());
        } else {
            errors.insert(
                id.clone(),
                format!(
                    "«{}» — сохранённая версия изменилась.",
                    edited.or(actual).or(before).unwrap().name
                ),
            );
            result.commands.extend(actual.cloned());
        }
    }
    let names = draft
        .projects
        .keys()
        .chain(latest.projects.keys())
        .chain(base.projects.keys())
        .cloned()
        .collect::<HashSet<_>>();
    for name in names {
        let before = base.projects.get(&name);
        let edited = draft.projects.get(&name);
        let actual = latest.projects.get(&name);
        let selected = if actual == before || actual == edited {
            edited
        } else if edited == before {
            actual
        } else {
            errors.insert(
                format!("project:{name}"),
                format!("«{name}» — сохранённый путь проекта изменился."),
            );
            actual
        };
        if let Some(value) = selected {
            result.projects.insert(name, value.clone());
        } else {
            result.projects.remove(&name);
        }
    }
    result
}

fn related_changes<'a>(
    book: &Book,
    pending: &[(String, Option<&'a Command>)],
    first: &str,
    include_callers: bool,
) -> Vec<(String, Option<&'a Command>)> {
    let calls = |from: &Command, to: &str| {
        from.blocks
            .iter()
            .any(|b| matches!(b.action.as_str(), "call" | "repeat") && b.command == to)
    };
    let mut found = HashSet::from([first]);
    let mut todo = vec![first];
    while let Some(id) = todo.pop() {
        let new = pending
            .iter()
            .find(|(key, _)| key == id)
            .and_then(|(_, c)| *c);
        let old = book.get(id).ok();
        for (key, other) in pending {
            let callee = new.is_some_and(|c| calls(c, key));
            let related = include_callers
                && (old.is_some_and(|c| calls(c, key))
                    || other.is_some_and(|c| calls(c, id))
                    || book.get(key).is_ok_and(|c| calls(c, id)));
            if (callee || related) && found.insert(key) {
                todo.push(key);
            }
        }
    }
    pending
        .iter()
        .filter(|(id, _)| found.contains(id.as_str()))
        .cloned()
        .collect()
}

fn patch_book(book: &Book, changes: &[(String, Option<&Command>)]) -> Book {
    let mut book = book.clone();
    for (id, desired) in changes {
        let index = book.commands.iter().position(|c| &c.id == id);
        match (index, desired) {
            (Some(i), Some(c)) => book.commands[i] = (*c).clone(),
            (Some(i), None) => {
                book.commands.remove(i);
            }
            (None, Some(c)) => book.commands.push((*c).clone()),
            (None, None) => {}
        }
    }
    book
}

fn pattern(c: &Command, phrase: &str) -> Result<Regex> {
    if (c.inputs.is_empty() && c.id.starts_with("legacy-")) || !phrase.contains('{') {
        let exact = phrase
            .split_whitespace()
            .map(|s| regex::escape(&s.to_lowercase().replace('ё', "е")).replace('е', "[её]"))
            .collect::<Vec<_>>()
            .join(r"\s+");
        if exact.is_empty() {
            return Err("Пустая фраза.".into());
        }
        return Regex::new(&format!("(?i)^{exact}$")).map_err(|_| "Слишком длинная фраза.".into());
    }
    let mut out = String::from("(?i)^");
    let mut optional = false;
    let mut chars = phrase.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '[' if !optional => {
                out.push_str("(?:");
                optional = true
            }
            ']' if optional => {
                out.push_str(")?");
                optional = false
            }
            '{' => {
                let key: String = chars.by_ref().take_while(|c| *c != '}').collect();
                if !c.inputs.iter().any(|f| f.name == key)
                    || !phrase.contains(&format!("{{{key}}}"))
                {
                    return Err(format!("Неизвестный параметр «{key}»."));
                }
                out.push_str(&format!("(?P<{key}>.+?)"))
            }
            '[' | ']' | '}' => return Err("Проверьте скобки в шаблоне.".into()),
            ch if ch.is_whitespace() => {
                while chars.peek().is_some_and(|c| c.is_whitespace()) {
                    chars.next();
                }
                if chars.peek() == Some(&'[') && !optional {
                    chars.next();
                    out.push_str("(?:");
                    optional = true
                }
                out.push_str(r"\s+");
            }
            'е' | 'ё' | 'Е' | 'Ё' => out.push_str("[её]"),
            _ => out.push_str(&regex::escape(&ch.to_string())),
        }
    }
    if optional || phrase.trim().is_empty() {
        return Err("Проверьте фразу запуска.".into());
    }
    Regex::new(&format!("{out}$")).map_err(|_| "Проверьте имена и повторения параметров.".into())
}
#[derive(Serialize, Debug, Clone)]
pub struct Hit {
    pub id: String,
    pub name: String,
    pub values: Values,
}
impl Book {
    pub fn matches(&self, text: &str) -> Result<Vec<Hit>> {
        let mut hits = vec![];
        let mut partial = vec![];
        for c in &self.commands {
            for phrase in &c.phrases {
                let re = pattern(c, phrase)?;
                let s = text.trim();
                if let Some(m) = re
                    .captures(s)
                    .or_else(|| re.captures(s.trim_end_matches(['.', '!', '?', '…'])))
                {
                    let values = c
                        .inputs
                        .iter()
                        .filter_map(|f| {
                            m.name(&f.name)
                                .map(|v| (f.name.clone(), v.as_str().trim().into()))
                        })
                        .collect();
                    hits.push(Hit {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        values,
                    });
                    break;
                } else if !c.inputs.is_empty()
                    && let Some((prefix, _)) = phrase.split_once('{')
                    && !prefix.trim().is_empty()
                    && scenarios::normalize_trigger(prefix) == scenarios::normalize_trigger(text)
                {
                    partial.push(Hit {
                        id: c.id.clone(),
                        name: c.name.clone(),
                        values: Values::new(),
                    });
                    break;
                }
            }
        }
        Ok(if hits.is_empty() { partial } else { hits })
    }
    fn get(&self, id: &str) -> Result<&Command> {
        self.commands
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| "Выберите сохранённую команду.".into())
    }
    fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err("Неизвестная версия команд.".into());
        }
        for (name, path) in &self.projects {
            if name.trim().is_empty() || !Path::new(path).is_absolute() {
                return Err("Для проекта нужны имя и полный путь.".into());
            }
        }
        let catalog = catalog();
        let mut ids = HashSet::new();
        let mut calls = HashMap::new();
        for (i, c) in self.commands.iter().enumerate() {
            if c.id.is_empty() || !ids.insert(&c.id) || c.name.trim().is_empty() {
                return Err("Проверьте название и идентификатор команды.".into());
            }
            for b in &c.blocks {
                if matches!(b.action.as_str(), "call" | "repeat") {
                    let index = self
                        .commands
                        .iter()
                        .position(|v| v.id == b.command)
                        .ok_or("Выберите вызываемую команду.")?;
                    calls
                        .entry(i as u32)
                        .or_insert_with(Vec::new)
                        .push(index as u32)
                }
            }
        }
        let mut done = HashMap::new();
        let mut depths = HashMap::new();
        for i in 0..self.commands.len() as u32 {
            let order = scenarios::visit(i, &calls).map_err(|_| "Рекурсивный вызов команды.")?;
            for j in order {
                if !done.contains_key(&j) {
                    let depth = 1 + calls
                        .get(&j)
                        .into_iter()
                        .flatten()
                        .map(|k| depths[k])
                        .max()
                        .unwrap_or(0);
                    if depth > 16 {
                        return Err("Слишком много вложенных команд (больше 16).".into());
                    }
                    depths.insert(j, depth);
                    let c = &self.commands[j as usize];
                    let outputs = c
                        .check(self, &catalog, &done)
                        .map_err(|e| format!("«{}» — {e}", c.name))?;
                    done.insert(j, outputs);
                }
            }
        }
        Ok(())
    }
}
fn compatible(from: &str, to: &str) -> bool {
    from == to
        || to == "text"
        || to == "path" && matches!(from, "dir" | "file" | "project")
        || from == "project" && to == "dir"
}
impl Command {
    fn node(&self, id: u32) -> &Node {
        self.blocks.iter().find(|b| b.id == id).unwrap()
    }
    fn order(&self) -> Result<Vec<u32>> {
        let mut graph = HashMap::new();
        let mut edges = HashSet::new();
        let ids: HashSet<_> = self.blocks.iter().map(|b| b.id).collect();
        if ids.len() != self.blocks.len() || !ids.contains(&self.root) || self.blocks.len() < 2 {
            return Err("Добавьте блок запуска и действие.".into());
        }
        for e in &self.connections {
            if !ids.contains(&e.from) || !ids.contains(&e.to) || !edges.insert((e.from, e.to)) {
                return Err("Проверьте связи.".into());
            }
            match e.when.as_str() {
                "" if self.node(e.from).action != "branch" => {}
                "yes" | "no" if self.node(e.from).action == "branch" => {}
                "error" if e.from != self.root => {}
                _ => return Err(format!("Выберите условие связи от блока №{}.", e.from)),
            }
            graph.entry(e.from).or_insert_with(Vec::new).push(e.to)
        }
        let mut order = scenarios::visit(self.root, &graph)?;
        if order.len() != ids.len() {
            return Err("Свяжите все действия с командой.".into());
        }
        order.reverse();
        Ok(order)
    }
    fn check(
        &self,
        book: &Book,
        cat: &[catalog::Action],
        done: &HashMap<u32, Values>,
    ) -> Result<Values> {
        let mut inputs = Values::new();
        let valid = Regex::new("^[a-zA-Z_][a-zA-Z_0-9]*$").unwrap();
        for f in &self.inputs {
            if !valid.is_match(&f.name)
                || inputs.insert(f.name.clone(), f.kind.clone()).is_some()
                || !matches!(
                    f.kind.as_str(),
                    "text"
                        | "name"
                        | "bool"
                        | "number"
                        | "dir"
                        | "project"
                        | "file"
                        | "path"
                        | "url"
                        | "app"
                        | "choice"
                        | "list"
                )
                || f.kind == "choice" && f.choices.is_empty()
            {
                return Err("Проверьте тип и уникальное имя параметра латиницей.".into());
            }
            if !f.default.is_empty() {
                check_value(f, &f.default)?;
            }
        }
        for p in &self.phrases {
            pattern(self, p)?;
        }
        let mut after = HashMap::new();
        let mut before = HashMap::new();
        let mut exports = Values::new();
        for id in self.order()? {
            let b = self.node(id);
            if id == self.root {
                if b.action != "trigger" {
                    return Err("Нет блока запуска.".into());
                }
                after.insert(id, Values::new());
                continue;
            }
            // Only successful predecessors contribute their own outputs. At a join,
            // retain just the references present on every possible incoming path.
            let mut paths = self.connections.iter().filter(|e| e.to == id).map(|e| {
                if e.when == "error" {
                    &before[&e.from]
                } else {
                    &after[&e.from]
                }
            });
            let mut available = paths.next().unwrap().clone();
            for path in paths {
                available.retain(|k, _| path.contains_key(k))
            }
            before.insert(id, available.clone());
            if b.action != "unresolved" {
                let a = cat
                    .iter()
                    .find(|a| a.id == b.action)
                    .ok_or("Неизвестное действие.")?;
                let mut fields = a.fields.clone();
                let mut outputs: Values = a
                    .outputs
                    .iter()
                    .map(|f| (f.name.clone(), f.kind.clone()))
                    .collect();
                if matches!(b.action.as_str(), "program" | "script") {
                    let bg = b.fields.get("background");
                    if bg.is_some_and(|s| s.source != "literal") {
                        return Err("Выберите режим запуска заранее.".into());
                    }
                    if bg.is_some_and(|s| s.value == "true") {
                        outputs.retain(|k, _| k == "pid")
                    }
                }
                if matches!(b.action.as_str(), "call" | "repeat") {
                    let sub = book.get(&b.command)?;
                    if b.action == "repeat" {
                        if sub.inputs.len() != 1 || sub.inputs[0].kind != "text" {
                            return Err(
                                "Для повтора нужна команда с одним текстовым параметром.".into()
                            );
                        }
                    } else {
                        fields = sub.inputs.clone();
                        outputs = done
                            [&(book.commands.iter().position(|v| v.id == sub.id).unwrap() as u32)]
                            .clone();
                    }
                }
                for f in &fields {
                    let err = format!(
                        "Блок №{id}. Проверьте поле «{}» и доступность результата на всех путях.",
                        f.label
                    );
                    let Some(s) = b.fields.get(&f.name) else {
                        if f.optional || !f.default.is_empty() {
                            continue;
                        }
                        return Err(err);
                    };
                    if f.name == "exe"
                        && matches!(b.action.as_str(), "program" | "script")
                        && (s.source != "literal" || !Path::new(&s.value).is_absolute())
                    {
                        return Err("Выберите исполняемый файл вручную.".into());
                    }
                    match s.source.as_str() {
                        "catalog"
                            if !matches!(f.kind.as_str(), "app" | "dir" | "path" | "project") =>
                        {
                            return Err(err);
                        }
                        "catalog"
                            if f.kind == "project" && !book.projects.contains_key(&s.value) =>
                        {
                            return Err(err);
                        }
                        "catalog"
                            if matches!(f.kind.as_str(), "dir" | "path")
                                && !book.projects.values().any(|v| v == &s.value) =>
                        {
                            return Err(err);
                        }
                        "literal" | "catalog" => {
                            if !f.optional || !s.value.is_empty() {
                                check_value(f, &s.value).map_err(|e| format!("{err} {e}"))?;
                            }
                        }
                        "input" if inputs.get(&s.value).is_some_and(|k| compatible(k, &f.kind)) => {
                        }
                        "output"
                            if available
                                .get(&s.value)
                                .is_some_and(|k| compatible(k, &f.kind)) => {}
                        _ => return Err(err),
                    }
                }
                if b.fields
                    .keys()
                    .any(|k| !fields.iter().any(|f| &f.name == k))
                {
                    return Err(format!("Лишнее поле блока №{id}."));
                }
                for (name, kind) in outputs {
                    available.insert(format!("{id}.{name}"), kind);
                }
            }
            if !self
                .connections
                .iter()
                .any(|e| e.from == id && e.when != "error")
                || b.action == "branch"
                    && ["yes", "no"].iter().any(|w| {
                        !self
                            .connections
                            .iter()
                            .any(|e| e.from == id && e.when == *w)
                    })
            {
                for (name, key) in &self.outputs {
                    if !valid.is_match(name) {
                        return Err("Назовите результат латиницей.".into());
                    }
                    exports.insert(
                        name.clone(),
                        available
                            .get(key)
                            .ok_or("Результат недоступен на всех выходах команды.")?
                            .clone(),
                    );
                }
            }
            after.insert(id, available);
        }
        Ok(exports)
    }
}
fn check_value(f: &Field, s: &str) -> Result<()> {
    let ok = match f.kind.as_str() {
        "number" => s.parse::<f64>().is_ok_and(f64::is_finite),
        "bool" => matches!(s, "true" | "false"),
        "choice" => f.choices.iter().any(|v| v == s),
        "name" => !s.contains('/') && !matches!(s, "." | ".."),
        "url" => reqwest::Url::parse(s)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host()),
        _ => true,
    };
    if !ok || s.contains('\0') || s.trim().is_empty() && !f.optional {
        return Err(format!("Уточните значение «{}».", f.label));
    }
    Ok(())
}

pub fn system(text: &str) -> Option<(Book, Vec<Hit>)> {
    let (mut action, mut fields) = convert(text);
    if action == "seek" {
        return None;
    }
    if action == "unresolved" {
        if let Some(q) = apps::extract_launch_query(text)
            && apps::find_matching_apps_with_confidence(&q, &apps::list_installed_apps())
                .iter()
                .any(|a| a.name_match)
        {
            fields.insert("app".into(), literal(&q));
            action = "launch";
        }
        let s = text.trim();
        for (prefix, id, key) in [
            ("найди видео ", "youtube", "text"),
            ("найди в интернете ", "search", "text"),
            ("громкость ", "volume", "level"),
        ] {
            if s.to_lowercase().starts_with(prefix) {
                action = id;
                fields.insert(key.into(), literal(s.get(prefix.len()..)?.trim()));
                break;
            }
        }
    }
    if action == "unresolved" {
        return None;
    }
    let node = |id, action: &str, fields| Node {
        id,
        x: 0.,
        y: 0.,
        action: action.into(),
        text: String::new(),
        fields,
        command: String::new(),
    };
    let c = Command {
        id: "system".into(),
        name: "Система".into(),
        root: 0,
        phrases: vec![],
        inputs: vec![],
        outputs: Values::new(),
        blocks: vec![node(0, "trigger", Map::new()), node(1, action, fields)],
        connections: vec![Edge {
            from: 0,
            to: 1,
            when: String::new(),
        }],
    };
    Some((
        Book {
            version: 1,
            commands: vec![c],
            projects: Values::new(),
        },
        vec![Hit {
            id: "system".into(),
            name: "Система".into(),
            values: Values::new(),
        }],
    ))
}
#[cfg(test)]
mod tests;
