use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Установленное GUI-приложение, найденное по .desktop-файлу.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledApp {
    pub name: String,
    pub aliases: Vec<String>,
    /// Короткая команда/идентификатор для выбора агентом.
    pub command: String,
    /// Описание из .desktop (Comment), используется только для поиска/подсказки.
    pub description: Option<String>,
    /// Ключевые слова и комментарии из .desktop для общего поиска.
    pub keywords: Vec<String>,
    /// Доверенные аргументы запуска из .desktop-файла (без field codes).
    pub exec: Vec<String>,
    pub desktop_file: PathBuf,
}

impl InstalledApp {
    pub fn label(&self) -> String {
        if self.command.is_empty() || self.command.eq_ignore_ascii_case(&self.name) {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.command)
        }
    }
}

/// Результат поиска приложения с оценкой надёжности совпадения.
#[derive(Debug, Clone)]
pub struct AppMatch {
    pub app: InstalledApp,
    /// Название или команда полностью совпали с запросом.
    pub exact_name: bool,
    /// Совпадение найдено по названию/команде, а не только по описанию.
    pub name_match: bool,
}

/// Сканирует стандартные каталоги .desktop и возвращает приложения без дублей.
pub fn list_installed_apps() -> Vec<InstalledApp> {
    let mut files = Vec::new();
    for dir in application_dirs() {
        collect_desktop_files(&dir, 0, &mut files);
    }

    let mut apps: Vec<InstalledApp> = Vec::new();
    for path in files {
        let Some(app) = parse_desktop_file(&path) else {
            continue;
        };
        let key = app.name.to_lowercase();
        if let Some(existing) = apps.iter_mut().find(|item| item.name.to_lowercase() == key) {
            // Для одинаковых имён flatpak/snap обычно надёжнее системной сборки,
            // которая может зависеть от отсутствующих библиотек.
            if is_packaged_app(&app) && !is_packaged_app(existing) {
                *existing = app;
            }
        } else {
            apps.push(app);
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    apps
}

/// Ищет наиболее подходящее приложение по названию, описанию или команде.
pub fn find_best_app(query: &str, apps: &[InstalledApp]) -> Option<InstalledApp> {
    let query = query_terms(query);
    if query.is_empty() {
        return None;
    }

    apps.iter()
        .map(|app| (score_app(app, &query), app))
        .filter(|(score, _)| *score > 0)
        .max_by_key(|(score, _)| *score)
        .map(|(_, app)| app.clone())
}

/// Точное совпадение с командой или одним из имён приложения.
pub fn find_exact_app(query: &str, apps: &[InstalledApp]) -> Option<InstalledApp> {
    let normalized = normalize(query);
    if normalized.is_empty() {
        return None;
    }
    apps.iter()
        .find(|app| {
            normalize(&app.command) == normalized
                || app
                    .aliases
                    .iter()
                    .any(|alias| normalize(alias) == normalized)
        })
        .cloned()
}

/// Возвращает несколько наиболее подходящих приложений для поиска агентом.
/// Это общий поиск по метаданным .desktop, без заранее заданного словаря приложений.
pub fn find_matching_apps(query: &str, apps: &[InstalledApp]) -> Vec<InstalledApp> {
    find_matching_apps_with_confidence(query, apps)
        .into_iter()
        .map(|item| item.app)
        .collect()
}

/// То же, что [find_matching_apps], но с признаками точного и именного совпадения.
/// Нужно агенту, чтобы отличить надёжный выбор от догадки по описанию.
pub fn find_matching_apps_with_confidence(query: &str, apps: &[InstalledApp]) -> Vec<AppMatch> {
    let terms = query_terms(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let normalized_query = normalize(query);

    let mut scored: Vec<(u32, AppMatch)> = apps
        .iter()
        .map(|app| {
            let (score, name_match) = score_app_with_confidence(app, &terms);
            let exact_name = app
                .aliases
                .iter()
                .map(|alias| normalize(alias))
                .chain(std::iter::once(normalize(&app.command)))
                .any(|alias| !normalized_query.is_empty() && alias == normalized_query);
            (
                score,
                AppMatch {
                    app: app.clone(),
                    exact_name,
                    name_match,
                },
            )
        })
        .filter(|(score, _)| *score > 0)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.app.name.cmp(&b.1.app.name)));
    scored.into_iter().take(5).map(|(_, item)| item).collect()
}

/// Достаёт название приложения из фразы «запусти ...», «открой ...», «launch ...».
pub fn extract_launch_query(text: &str) -> Option<String> {
    let mut value = text.trim().trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '«' | '»' | '"' | '\'' | '!' | '.' | ',' | '?')
    });
    value = value
        .trim_start_matches("пожалуйста")
        .trim_start_matches(',')
        .trim();

    let lower = value.to_lowercase();
    let prefixes = [
        "запусти",
        "запустить",
        "открой",
        "открыть",
        "включи",
        "стартуй",
        "run",
        "launch",
        "start",
        "open",
    ];
    let mut matched = false;
    for prefix in prefixes {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let rest = rest.trim_start();
            if rest.len() == lower.len() || !rest.is_empty() {
                let offset = value.len() - rest.len();
                value = value[offset..].trim();
                matched = true;
                break;
            }
        }
    }
    if !matched {
        return None;
    }

    for prefix in ["приложение", "программу", "app", "application"] {
        if let Some(rest) = value.to_lowercase().strip_prefix(prefix) {
            let rest = rest.trim_start_matches([' ', ':', '-']);
            if !rest.is_empty() {
                let offset = value.len() - rest.len();
                value = value[offset..].trim();
            }
            break;
        }
    }

    let value = value.trim_matches(|c: char| {
        c.is_whitespace() || matches!(c, '«' | '»' | '"' | '\'' | '!' | '.' | ',' | '?')
    });
    (!value.is_empty()).then(|| value.to_owned())
}

/// Запускает приложение через shell-команду, собранную из доверенного Exec.
pub fn launch_installed_app(app: &InstalledApp) -> Result<(), String> {
    if app.exec.is_empty() {
        return Err(format!("у приложения «{}» нет команды запуска", app.name));
    }
    let program = &app.exec[0];
    if !program_exists(program) {
        return Err(format!("исполняемый файл «{program}» не найден"));
    }

    // Запуск через терминальный shell; аргументы экранируются, чтобы исключить инъекции.
    let line = app
        .exec
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    Command::new("sh")
        .arg("-c")
        .arg(line)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("не удалось запустить «{}»: {error}", app.name))?;
    Ok(())
}

fn is_packaged_app(app: &InstalledApp) -> bool {
    let desktop = app.desktop_file.to_string_lossy();
    desktop.starts_with("/var/lib/flatpak/")
        || desktop.starts_with("/var/lib/snapd/")
        || desktop.contains("/flatpak/exports/")
}

fn application_dirs() -> Vec<PathBuf> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
        PathBuf::from("/var/lib/snapd/desktop/applications"),
    ];
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    dirs
}

fn collect_desktop_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 2 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_desktop_files(&path, depth + 1, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("desktop") {
            out.push(path);
        }
    }
}

fn parse_desktop_file(path: &Path) -> Option<InstalledApp> {
    let content = fs::read_to_string(path).ok()?;
    let mut in_entry = false;
    let mut type_is_application = false;
    let mut hidden = false;
    let mut no_display = false;
    let mut name: Option<String> = None;
    let mut aliases: Vec<String> = Vec::new();
    let mut description: Option<String> = None;
    let mut keywords: Vec<String> = Vec::new();
    let mut exec: Option<Vec<String>> = None;
    let allowed_locales = allowed_locales();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        }
        if trimmed.starts_with('[') {
            in_entry = trimmed == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        match key {
            "Type" => type_is_application = value == "Application",
            "Name" => {
                if name.is_none() {
                    name = Some(value.to_owned());
                }
                aliases.push(value.to_owned());
            }
            "GenericName" => aliases.push(value.to_owned()),
            "Keywords" => keywords.extend(split_keywords(value)),
            "Comment" => {
                keywords.push(value.to_owned());
                if description.is_none() {
                    description = Some(value.to_owned());
                }
            }
            "Exec" if exec.is_none() => exec = Some(parse_exec(value)),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            _ => {
                if let Some((field, locale)) = localized_key(key) {
                    if allowed_locales
                        .iter()
                        .any(|allowed| locale_matches(locale, allowed))
                    {
                        match field {
                            "Name" | "GenericName" => aliases.push(value.to_owned()),
                            "Keywords" => keywords.extend(split_keywords(value)),
                            "Comment" => {
                                keywords.push(value.to_owned());
                                if locale.eq_ignore_ascii_case("ru") {
                                    description = Some(value.to_owned());
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    if !type_is_application || hidden || no_display {
        return None;
    }
    let name = name?;
    let mut exec = exec?;
    if exec.is_empty() {
        return None;
    }
    if exec[0] == "env" {
        exec.remove(0);
        while exec
            .first()
            .is_some_and(|arg| arg.contains('=') && !arg.contains('/'))
        {
            exec.remove(0);
        }
        if exec.is_empty() {
            return None;
        }
    }

    let program = &exec[0];
    let basename = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program)
        .to_owned();

    let desktop_stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::to_owned);

    // flatpak/snap: для выбора агентом используем идентификатор приложения.
    // Универсальные launcher-команды вроде xdg-open не уникальны, поэтому
    // берём имя desktop-файла: иначе агент может запустить не то приложение.
    let command = if basename == "flatpak" {
        exec.iter()
            .find_map(|arg| arg.strip_prefix("--command=").map(str::to_owned))
            .or_else(|| {
                exec.iter()
                    .skip(1)
                    .find(|arg| !arg.starts_with('-') && arg.as_str() != "run")
                    .cloned()
            })
            .unwrap_or_else(|| basename.clone())
    } else if basename == "snap" && exec.get(1).is_some() {
        exec[1].clone()
    } else if matches!(
        basename.as_str(),
        "xdg-open" | "gio" | "kde-open" | "kioclient" | "kioclient5" | "sh" | "bash"
    ) {
        desktop_stem.clone().unwrap_or_else(|| basename.clone())
    } else {
        basename
    };

    let mut all_aliases = aliases;
    all_aliases.push(name.clone());
    all_aliases.push(command.clone());
    if let Some(stem) = desktop_stem {
        all_aliases.push(stem);
    }
    let aliases = dedupe_aliases(all_aliases);

    Some(InstalledApp {
        name,
        aliases,
        command,
        description,
        keywords,
        exec,
        desktop_file: path.to_path_buf(),
    })
}

fn allowed_locales() -> Vec<String> {
    let mut locales = vec!["ru".to_owned(), "en".to_owned()];
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(value) = env::var(key) {
            let base = value
                .split(['_', '.', '@'])
                .next()
                .unwrap_or_default()
                .trim()
                .to_owned();
            if !base.is_empty() && !locales.iter().any(|item| item == &base) {
                locales.push(base);
            }
        }
    }
    locales
}

fn localized_key(key: &str) -> Option<(&str, &str)> {
    let open = key.find('[')?;
    let locale = key.get(open + 1..key.len().checked_sub(1)?)?.trim();
    if !key.ends_with(']') || locale.is_empty() {
        return None;
    }
    Some((&key[..open], locale))
}

fn locale_matches(locale: &str, allowed: &str) -> bool {
    locale.eq_ignore_ascii_case(allowed)
        || locale
            .split(['_', '.', '@'])
            .next()
            .is_some_and(|base| base.eq_ignore_ascii_case(allowed))
}

fn split_keywords(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Удаляет field codes (%f, %u, ...) и разбивает Exec на аргументы с учётом кавычек.
fn parse_exec(value: &str) -> Vec<String> {
    let cleaned = strip_field_codes(value);
    split_command_line(&cleaned)
}

fn strip_field_codes(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '%' {
            match chars.peek().copied() {
                Some('%') => {
                    chars.next();
                    out.push('%');
                }
                Some(next)
                    if matches!(
                        next,
                        'f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'c' | 'k' | 'v' | 'm'
                    ) =>
                {
                    chars.next();
                }
                _ => out.push(ch),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_command_line(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in line.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

fn program_exists(program: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).any(|dir| dir.join(program).is_file()))
        .unwrap_or(false)
}

fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_./:=@%+,".contains(ch))
    {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

fn dedupe_aliases(values: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for value in values {
        let normalized = normalize(&value);
        if !normalized.is_empty() && seen.insert(normalized) {
            result.push(value);
        }
    }
    result
}

fn query_variants(query: &str) -> Vec<String> {
    let normalized = normalize(query);
    if normalized.is_empty() {
        return Vec::new();
    }

    let mut variants = vec![normalized.clone()];
    let transliterated = normalize(&transliterate(&normalized));
    if !transliterated.is_empty() {
        variants.push(transliterated.clone());
    }
    variants.push(stem_normalize(&normalized));
    if !transliterated.is_empty() {
        variants.push(stem_normalize(&transliterated));
    }
    variants.sort();
    variants.dedup();
    variants
}

/// Разбивает строку на нормализованные слова с учётом транслитерации и грубых основ.
/// Нужен для общего поиска по метаданным приложений, а не для словаря конкретных названий.
fn query_terms(value: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for variant in query_variants(value) {
        for word in variant.split_whitespace() {
            if word.chars().count() < 2 {
                continue;
            }
            terms.push(word.to_owned());
            let stemmed = stem_normalize(word);
            if !stemmed.is_empty() {
                terms.push(stemmed);
            }
            let transliterated = normalize(&transliterate(word));
            if !transliterated.is_empty() {
                terms.push(transliterated.clone());
                let translit_stem = stem_normalize(&transliterated);
                if !translit_stem.is_empty() {
                    terms.push(translit_stem);
                }
            }
        }
    }
    terms.sort();
    terms.dedup();
    terms
}

fn terms_from_text(value: &str) -> Vec<String> {
    let mut result = Vec::new();
    let normalized = normalize(value);
    for word in normalized.split_whitespace() {
        if word.chars().count() < 2 {
            continue;
        }
        result.push(word.to_owned());
        let stemmed = stem_normalize(word);
        if !stemmed.is_empty() {
            result.push(stemmed);
        }
        let transliterated = normalize(&transliterate(word));
        if !transliterated.is_empty() {
            result.push(transliterated.clone());
            let translit_stem = stem_normalize(&transliterated);
            if !translit_stem.is_empty() {
                result.push(translit_stem);
            }
        }
    }
    result
}

fn name_terms(app: &InstalledApp) -> Vec<String> {
    let mut terms = Vec::new();
    for source in app.aliases.iter().chain(std::iter::once(&app.command)) {
        terms.extend(terms_from_text(source));
    }
    terms.sort();
    terms.dedup();
    terms
}

fn extra_terms(app: &InstalledApp) -> Vec<String> {
    let mut terms = Vec::new();
    for source in app.keywords.iter().chain(app.description.iter()) {
        terms.extend(terms_from_text(source));
    }
    terms.sort();
    terms.dedup();
    terms
}

fn score_app(app: &InstalledApp, query_terms: &[String]) -> u32 {
    score_app_with_confidence(app, query_terms).0
}

fn score_app_with_confidence(app: &InstalledApp, query_terms: &[String]) -> (u32, bool) {
    let mut best = 0u32;
    let mut alias_best = 0u32;
    let app_aliases: Vec<String> = app
        .aliases
        .iter()
        .map(|alias| normalize(alias))
        .chain(std::iter::once(normalize(&app.command)))
        .filter(|value| !value.is_empty())
        .collect();
    let stemmed_aliases: Vec<String> = app_aliases
        .iter()
        .map(|value| stem_normalize(value))
        .collect();

    // Совпадения по имени/команде всегда важнее совпадений по описанию.
    for variant in query_terms {
        if app_aliases.iter().any(|alias| alias == variant) {
            alias_best = alias_best.max(100);
        }
        if stemmed_aliases.iter().any(|alias| alias == variant) {
            alias_best = alias_best.max(90);
        }
        for alias in &app_aliases {
            if !variant.is_empty() && alias.contains(variant) {
                alias_best = alias_best.max(60 + variant.chars().count() as u32);
            } else if !alias.is_empty() && variant.contains(alias) && alias.chars().count() >= 3 {
                alias_best = alias_best.max(50 + alias.chars().count() as u32);
            } else if fuzzy_term_match(variant, alias) {
                alias_best = alias_best.max(45 + variant.chars().count() as u32);
            }
        }
    }

    let command = normalize(&app.command);
    if query_terms.iter().any(|term| term == &command) {
        alias_best = alias_best.max(120);
    }
    best = best.max(alias_best);

    let names = name_terms(app);
    let extras = extra_terms(app);
    let mut name_matches = 0u32;
    let mut extra_matches = 0u32;
    for term in query_terms {
        if names
            .iter()
            .any(|name| name == term || fuzzy_term_match(term, name))
        {
            name_matches += 1;
        } else if extras.iter().any(|extra| extra == term) {
            extra_matches += 1;
        }
    }
    best = best.max(name_matches * 20 + extra_matches * 6);

    (best, alias_best > 0 || name_matches > 0)
}

/// Допускает одну опечатку/разницу транслитерации в длинных словах:
/// «дискорд» → diskord ≈ discord.
fn fuzzy_term_match(left: &str, right: &str) -> bool {
    let left_chars: Vec<char> = left.chars().collect();
    let right_chars: Vec<char> = right.chars().collect();
    if left_chars.len() < 5 || right_chars.len() < 5 {
        return false;
    }
    if left_chars.len().abs_diff(right_chars.len()) > 1 {
        return false;
    }
    let (shorter, longer) = if left_chars.len() <= right_chars.len() {
        (&left_chars, &right_chars)
    } else {
        (&right_chars, &left_chars)
    };
    let mut i = 0;
    let mut j = 0;
    let mut edits = 0;
    while i < shorter.len() && j < longer.len() {
        if shorter[i] == longer[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        if shorter.len() == longer.len() {
            i += 1;
            j += 1;
        } else {
            j += 1;
        }
    }
    edits + (longer.len() - j) + (shorter.len() - i) <= 1
}

fn normalize(value: &str) -> String {
    value
        .to_lowercase()
        .replace('ё', "е")
        .chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Грубая основа слова: убирает русские падежные окончания, чтобы
/// «Яндекс Музыку» и «Яндекс Музыка» считались одним названием.
fn stem_normalize(value: &str) -> String {
    value
        .split_whitespace()
        .map(|word| {
            let mut chars: Vec<char> = word.chars().collect();
            while chars.len() > 3
                && matches!(
                    chars.last().copied(),
                    Some('а' | 'я' | 'у' | 'ю' | 'е' | 'и' | 'ы' | 'о' | 'ь' | 'й')
                )
            {
                chars.pop();
            }
            chars.into_iter().collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn transliterate(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.to_lowercase().chars() {
        let mapped = match ch {
            'а' => "a",
            'б' => "b",
            'в' => "v",
            'г' => "g",
            'д' => "d",
            'е' => "e",
            'ё' => "e",
            'ж' => "zh",
            'з' => "z",
            'и' => "i",
            'й' => "y",
            'к' => "k",
            'л' => "l",
            'м' => "m",
            'н' => "n",
            'о' => "o",
            'п' => "p",
            'р' => "r",
            'с' => "s",
            'т' => "t",
            'у' => "u",
            'ф' => "f",
            'х' => "kh",
            'ц' => "ts",
            'ч' => "ch",
            'ш' => "sh",
            'щ' => "shch",
            'ъ' => "",
            'ы' => "y",
            'ь' => "",
            'э' => "e",
            'ю' => "yu",
            'я' => "ya",
            other => {
                out.push(other);
                continue;
            }
        };
        out.push_str(mapped);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_exec_and_localized_name() {
        let dir = std::env::temp_dir().join(format!("zoky-apps-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("musicplayer.desktop");
        fs::write(
            &file,
            "[Desktop Entry]\nType=Application\nName=Music Player\nName[ru]=Музыкальный плеер\nExec=\"/opt/music-player/musicplayer\" --gtk-version=3 %U\n",
        )
        .unwrap();

        let app = parse_desktop_file(&file).unwrap();
        assert_eq!(app.name, "Music Player");
        assert_eq!(app.command, "musicplayer");
        assert_eq!(
            app.exec,
            vec!["/opt/music-player/musicplayer", "--gtk-version=3"]
        );
        assert!(app.aliases.iter().any(|alias| alias == "Музыкальный плеер"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn finds_app_by_russian_alias() {
        let apps = vec![
            InstalledApp {
                name: "Firefox".into(),
                aliases: vec!["Firefox".into(), "firefox".into()],
                command: "firefox".into(),
                description: None,
                keywords: Vec::new(),
                exec: vec!["firefox".into()],
                desktop_file: PathBuf::from("firefox.desktop"),
            },
            InstalledApp {
                name: "Music Player".into(),
                aliases: vec![
                    "Music Player".into(),
                    "Музыкальный плеер".into(),
                    "musicplayer".into(),
                ],
                command: "musicplayer".into(),
                description: None,
                keywords: Vec::new(),
                exec: vec!["musicplayer".into()],
                desktop_file: PathBuf::from("musicplayer.desktop"),
            },
        ];
        assert_eq!(
            find_best_app("музыкальный плеер", &apps).unwrap().command,
            "musicplayer"
        );
        assert_eq!(
            find_best_app("музыкальный плеер", &apps).unwrap().command,
            "musicplayer"
        );
        assert_eq!(
            extract_launch_query("Запусти приложение Музыкальный плеер").unwrap(),
            "Музыкальный плеер"
        );
    }

    #[test]
    fn finds_discord_by_russian_transliteration() {
        let apps = vec![InstalledApp {
            name: "Discord".into(),
            aliases: vec!["Discord".into(), "discord".into()],
            command: "discord".into(),
            description: None,
            keywords: Vec::new(),
            exec: vec!["discord".into()],
            desktop_file: PathBuf::from("discord.desktop"),
        }];
        assert_eq!(find_matching_apps("дискорд", &apps)[0].command, "discord");
    }

    #[test]
    fn finds_kde_settings_by_conversational_name() {
        let apps = vec![InstalledApp {
            name: "KDE System Settings".into(),
            aliases: vec![
                "KDE System Settings".into(),
                "Параметры системы KDE".into(),
                "systemsettings".into(),
            ],
            command: "systemsettings".into(),
            description: Some("Параметры поведения системы и оформления".into()),
            keywords: vec!["Settings".into(), "Preferences".into()],
            exec: vec!["systemsettings".into()],
            desktop_file: PathBuf::from("kdesystemsettings.desktop"),
        }];

        // Поиск общий: «кде» транслитерируется в kde и находит KDE-приложение.
        let matches = find_matching_apps("настройки кде", &apps);
        assert_eq!(matches[0].command, "systemsettings");
        // Английский запрос модели также находит приложение по метаданным.
        let matches = find_matching_apps("settings", &apps);
        assert_eq!(matches[0].command, "systemsettings");
        assert!(find_matching_apps("настройки", &apps).is_empty());
    }

    #[test]
    fn reports_app_match_confidence_and_unique_generic_commands() {
        let dir = std::env::temp_dir().join(format!("zoky-apps-conf-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("gedit.desktop");
        fs::write(
            &file,
            "[Desktop Entry]\nType=Application\nName=Текстовый редактор\nName[ru]=Текстовый редактор\nComment[ru]=Редактирование текста\nExec=xdg-open http://localhost:631/\n",
        )
        .unwrap();
        let app = parse_desktop_file(&file).unwrap();
        assert_eq!(app.command, "gedit");

        let apps = vec![app];
        assert!(find_matching_apps_with_confidence("редактор", &apps)[0].name_match);
        let weak = find_matching_apps_with_confidence("текст", &apps);
        assert!(!weak.is_empty());

        let _ = fs::remove_dir_all(dir);
    }
}
