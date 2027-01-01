use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::core::{ChatMessage, Role};
use crate::llm::{LlmClient, LlmError};

const SYSTEM_PROMPT: &str = r#"Ты ZoKy, голосовой помощник на Linux. Выбери ОДНО действие и ответь одним JSON.

open (target) - открыть приложение, сайт или папку
close_app (query) - закрыть приложение
search_google, search_youtube (query) - найти, включить что-то по названию
volume (query) - громкость: "30", "+10", "-10"
media (query) - только управление плеером: "pause", "play", "next", "previous", "+10", "-10" (секунды)
time - время и дата
terminal (command) - выполнить явно запрошенную shell-команду или операцию с файлами/процессами
ask (text) - переспросить, если непонятно
final (text) - разговор и всё остальное

На обычные вопросы отвечай сам через final. Для неоднозначного запроса используй ask.
Не подменяй открытие приложения выполнением команды в shell.
"2+2=?" -> {"action":"final","text":"4"}

"запусти яндекс музыку" -> {"action":"open","target":"яндекс музыка"}
"включи на ютубе лофи" -> {"action":"search_youtube","query":"лофи"}
"ютуб про еду" -> {"action":"search_youtube","query":"еда"}
"открыть загрузки" -> {"action":"open","target":"загрузки"}
"сделай музыку потише" -> {"action":"volume","query":"-10"}
"выключи музыку" -> {"action":"media","query":"pause"}
"промотай трек на 20 секунд" -> {"action":"media","query":"+20"}
"трек назад" -> {"action":"media","query":"previous"}
"назад на 30 секунд" -> {"action":"media","query":"-30"}
"какую музыку ты любишь?" -> {"action":"final","text":"Люблю спокойную. А ты?"}
"выключи звук" -> {"action":"final","text":"Это я пока не умею."}
"#;

/// Выделяет первое слово действия, сохраняя исходный регистр аргументов.
pub fn request_parts(request: &str) -> (String, &str) {
    let mut request = request.trim().trim_end_matches(['.', '!', '?']).trim_end();
    loop {
        let mut parts = request.splitn(2, char::is_whitespace);
        let verb = parts
            .next()
            .unwrap_or_default()
            .trim_end_matches(',')
            .to_lowercase();
        let rest = parts.next().unwrap_or_default().trim_start();
        if matches!(verb.as_str(), "пожалуйста" | "please" | "можешь" | "можете")
            && !rest.is_empty()
        {
            request = rest;
        } else {
            return (verb, rest);
        }
    }
}

pub fn has_unspecified_target(target: &str) -> bool {
    let target = target
        .trim_matches(|c: char| c.is_whitespace() || matches!(c, '«' | '»' | '"' | ',' | ':'));
    matches!(
        target.to_lowercase().as_str(),
        "" | "приложение"
            | "программу"
            | "команду"
            | "что-нибудь"
            | "что-то"
            | "это"
            | "его"
            | "её"
            | "ее"
            | "их"
            | "пожалуйста"
    )
}

pub fn allows_media(request: &str) -> bool {
    allowed_actions(request).contains(&"media")
}

fn allowed_actions(request: &str) -> &'static [&'static str] {
    const REPLY: &[&str] = &["ask", "final"];
    let (verb, rest) = request_parts(request);
    let target = rest.to_lowercase();
    let system_target = target.split(|c: char| !c.is_alphanumeric()).any(|word| {
        [
            "файл",
            "папк",
            "директори",
            "каталог",
            "процесс",
            "служб",
            "диск",
        ]
        .iter()
        .any(|stem| word.starts_with(stem))
    }) || rest.starts_with(['/', '~']);
    let shell_request = target.starts_with("команду ")
        || target.starts_with("команду:")
        || target.starts_with("command ")
        || target.contains("в терминале");
    if matches!(verb.as_str(), "сколько" | "который")
        && matches!(
            rest.to_lowercase().as_str(),
            "времени" | "сейчас времени" | "час"
        )
    {
        return &["time", "ask", "final"];
    }
    if has_unspecified_target(rest)
        && !matches!(
            verb.as_str(),
            "пауза"
                | "продолжи"
                | "следующий"
                | "предыдущий"
                | "дальше"
                | "стоп"
                | "тише"
                | "громче"
        )
    {
        return REPLY;
    }
    match verb.as_str() {
        "ютуб" | "youtube" => &["search_youtube", "ask", "final"],
        "открой" | "открыть" | "откройте" | "зайди" | "перейди" | "open" => {
            &["open", "search_google", "search_youtube", "ask", "final"]
        }
        "запусти" | "запустить" | "запустите" | "включи" | "run" | "launch" | "start" => {
            if rest.split_whitespace().next().is_some_and(|word| {
                matches!(
                    word.to_lowercase().trim_end_matches(':'),
                    "команду" | "команда" | "скрипт" | "command"
                )
            }) {
                &["terminal", "ask", "final"]
            } else {
                &[
                    "open",
                    "search_google",
                    "search_youtube",
                    "media",
                    "ask",
                    "final",
                ]
            }
        }
        "закрой" | "закрыть" | "quit" | "close" => &["close_app", "ask", "final"],
        "выключи" | "выключить" | "останови" | "заверши" | "terminate" => {
            if system_target {
                &["close_app", "terminal", "ask", "final"]
            } else {
                &["close_app", "media", "ask", "final"]
            }
        }
        "найди" | "найти" | "поищи" | "загугли" | "search" => {
            &["open", "search_google", "search_youtube", "ask", "final"]
        }
        "покажи" if system_target => &["open", "terminal", "ask", "final"],
        "покажи" => &[
            "open",
            "search_google",
            "search_youtube",
            "time",
            "ask",
            "final",
        ],
        "выполни" | "выполнить" | "execute" if shell_request => {
            &["terminal", "ask", "final"]
        }
        "создай" | "удали" | "переименуй" | "перемести" | "скопируй" | "проверь"
            if system_target =>
        {
            &["terminal", "ask", "final"]
        }
        "сделай" | "установи" | "поставь" | "убавь" | "прибавь" | "увеличь" | "уменьши"
        | "убери" | "тише" | "громче" => &["volume", "media", "ask", "final"],
        "пауза"
        | "продолжи"
        | "играй"
        | "воспроизведи"
        | "переключи"
        | "следующий"
        | "предыдущий"
        | "трек"
        | "дальше"
        | "стоп"
        | "промотай"
        | "перемотай"
        | "мотни"
        | "мотай"
        | "отмотай"
        | "назад"
        | "вперёд"
        | "вперед"
        | "верни"
        | "вернись" => &["media", "ask", "final"],
        _ => REPLY,
    }
}

fn turn_actions(request: &str, history: &[ChatMessage]) -> &'static [&'static str] {
    let actions = allowed_actions(request);
    if actions.len() > 2 {
        return actions;
    }
    // Ответ на уточнение может выбрать один из уже предложенных вариантов.
    let answer = request.trim().trim_end_matches(['.', '!']).to_lowercase();
    let Some(question) = history
        .last()
        .filter(|message| message.role == Role::Assistant)
    else {
        return actions;
    };
    let choices: Vec<_> = question
        .content
        .split('«')
        .skip(1)
        .filter_map(|rest| {
            rest.split_once('»')
                .map(|(choice, _)| choice.to_lowercase())
        })
        .collect();
    let choice = choices.contains(&answer)
        || (choices.len() >= 2
            && matches!(
                answer.as_str(),
                "первое" | "первый" | "второе" | "второй" | "1" | "2"
            ));
    if !choice {
        return actions;
    }
    let previous = history
        .iter()
        .find(|message| message.role == Role::User)
        .map_or(actions, |message| allowed_actions(&message.content));
    if previous.contains(&"terminal") {
        actions
    } else {
        previous
    }
}

const NOT_UNDERSTOOD: &str = "Не понял, повтори, пожалуйста.";

/// Основы слов, без которых действие media не выполняется.
const MEDIA_WORDS: &[&str] = &[
    "пауз",
    "плеер",
    "трек",
    "песн",
    "музык",
    "видео",
    "ролик",
    "фильм",
    "сери",
    "подкаст",
    "играй",
    "воспроизв",
    "продолж",
    "останов",
    "стоп",
    "следующ",
    "предыдущ",
    "прошл",
    "дальше",
    "переключ",
    "перемот",
    "мотни",
    "назад",
    "вперед",
    "вперёд",
    "секунд",
    "минут",
];

fn mentions_media(request: &str, history: &[ChatMessage]) -> bool {
    history
        .iter()
        .filter(|message| message.role == Role::User)
        .map(|message| message.content.as_str())
        .chain([request])
        .any(|text| {
            let lower = text.to_lowercase();
            MEDIA_WORDS.iter().any(|word| lower.contains(word))
        })
}

/// Схема ответа: llama-server не даст модели придумать несуществующее действие.
fn action_schema(actions: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "action": { "type": "string", "enum": actions },
            "target": { "type": "string" },
            "query": { "type": "string" },
            "command": { "type": "string" },
            "text": { "type": "string" }
        },
        "required": ["action"],
        "additionalProperties": false
    })
}

pub struct Brain {
    client: LlmClient,
}

impl Brain {
    pub fn new(client: LlmClient) -> Self {
        Self { client }
    }

    /// Один запрос — не больше одного инструмента. Модель выбирает действие,
    /// бэкенд выполняет его, и на этом всё: цикла нет, поэтому лишний второй
    /// инструмент вызвать невозможно.
    pub async fn handle<F>(
        &self,
        request: &str,
        history: &[ChatMessage],
        context: Option<&str>,
        execute_action: F,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<TurnResult, BrainError>
    where
        F: FnMut(&AgentAction) -> Result<ActionSummary, String>,
    {
        // Обычно история пуста. Она передаётся только как короткий фрагмент
        // уточняющего диалога и очищается после разрешения неоднозначности.
        let allowed = turn_actions(request, history);
        let mut messages = Vec::with_capacity(2 + history.len());
        // System-сообщение всегда должно быть первым.
        let prompt = if allowed.len() == 2 {
            concat!(
                "Ты ZoKy. Отвечай на вопросы по-русски через ",
                "{\"action\":\"final\",\"text\":\"ответ\"}. ",
                "Если намерение неоднозначно, задай уточняющий вопрос через ",
                "{\"action\":\"ask\",\"text\":\"вопрос\"}."
            )
            .to_owned()
                + context.unwrap_or_default()
        } else {
            Self::system_prompt(context)
        };
        messages.push(ChatMessage::system(prompt));
        messages.extend(history.iter().cloned());
        messages.push(ChatMessage::user(request));

        let (raw, tokens_per_second) = self
            .complete_and_rate(&messages, &action_schema(allowed), on_text)
            .await?;
        Ok(self
            .handle_response(
                request,
                history,
                allowed,
                &raw,
                tokens_per_second,
                execute_action,
            )
            .await)
    }

    async fn handle_response(
        &self,
        request: &str,
        history: &[ChatMessage],
        allowed: &[&str],
        raw: &str,
        tokens_per_second: Option<f64>,
        mut execute_action: impl FnMut(&AgentAction) -> Result<ActionSummary, String>,
    ) -> TurnResult {
        let done = |reply: String, actions: Vec<ActionSummary>| TurnResult {
            reply,
            tokens_per_second,
            actions,
        };

        // Ответ не является действием — воспринимаем как обычный текст.
        let Ok(action) = Self::extract_agent_action(raw) else {
            return done(Self::clean_final_text(raw), Vec::new());
        };
        let kind = action.normalized_kind();

        if kind.is_empty() || kind == "final" || kind == "ask" {
            let mut reply = Self::clean_final_text(
                action
                    .text
                    .as_deref()
                    .or_else(|| action.query())
                    .unwrap_or_default(),
            );
            if reply.is_empty() {
                reply = NOT_UNDERSTOOD.to_owned();
            }
            // Уточнение сохраняем, чтобы ответ пользователя попал в историю.
            let asked = kind == "ask"
                || (allowed.len() > 2 && Self::looks_like_clarifying_question(&reply));
            let actions = if asked {
                vec![ActionSummary::ask(reply.clone())]
            } else {
                Vec::new()
            };
            return done(reply, actions);
        }

        // Сервер иногда отвечает без схемы. Проверка обязательна и для этого пути.
        if !allowed.contains(&kind.as_str()) {
            let question = "Уточните, пожалуйста, что вы хотите сделать.".to_owned();
            return done(question.clone(), vec![ActionSummary::ask(question)]);
        }

        // Страховка от слабой модели: плеер трогаем, только если о нём просили.
        if kind == "media" && !mentions_media(request, history) {
            tracing::warn!(request, "модель выбрала media без просьбы о плеере");
            return done(NOT_UNDERSTOOD.to_owned(), Vec::new());
        }

        match execute_action(&action) {
            Ok(summary) => {
                let reply = if summary.pending_confirmation {
                    "Подтвердите выполнение команды на экране.".to_owned()
                } else if kind == "terminal" {
                    self.describe_output(request, &summary).await
                } else if matches!(kind.as_str(), "time" | "volume" | "media") {
                    format!("{}.", summary.title.trim_end_matches('.'))
                } else {
                    Self::summary_fallback(&summary)
                };
                done(reply, vec![summary])
            }
            Err(error) => {
                let title = action
                    .command()
                    .or_else(|| action.query())
                    .or_else(|| action.url())
                    .unwrap_or(&kind)
                    .to_owned();
                let detail = Self::public_error_detail(&error);
                let summary = ActionSummary::failed(kind.clone(), title, detail);
                done(Self::summary_fallback(&summary), vec![summary])
            }
        }
    }

    /// Пересказывает вывод терминала. Схема разрешает только final, а ответ
    /// не исполняется, так что второго инструмента здесь быть не может.
    async fn describe_output(&self, request: &str, summary: &ActionSummary) -> String {
        let output: String = summary
            .detail
            .as_deref()
            .unwrap_or(&summary.title)
            .chars()
            .take(1400)
            .collect();
        let messages = [
            ChatMessage::system(
                "Коротко ответь по-русски на запрос по выводу команды. \
                 JSON: {\"action\":\"final\",\"text\":\"...\"}"
                    .to_owned(),
            ),
            ChatMessage::user(format!("Запрос: {request}\nВывод:\n{output}")),
        ];
        let text = match self
            .client
            .complete(&messages, &action_schema(&["final"]))
            .await
        {
            Ok(raw) => Self::extract_agent_action(&raw)
                .ok()
                .and_then(|action| action.text)
                .map(|text| Self::clean_final_text(&text))
                .unwrap_or_default(),
            Err(error) => {
                tracing::warn!(error = %error, "не удалось пересказать вывод команды");
                String::new()
            }
        };
        if text.is_empty() { output } else { text }
    }

    async fn complete_and_rate(
        &self,
        messages: &[ChatMessage],
        schema: &Value,
        on_text: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(String, Option<f64>), LlmError> {
        let start = Instant::now();
        let mut visible = VisibleTextStream::default();
        let reply = self
            .client
            .complete_stream(messages, schema, |delta| {
                if let Some(text) = visible.push(delta) {
                    on_text(&text);
                }
            })
            .await?;
        let elapsed_secs = start.elapsed().as_secs_f64();

        let tokens_per_second = if elapsed_secs > 0.0 {
            match self.client.count_tokens(&reply).await {
                Ok(tokens) => Some(tokens as f64 / elapsed_secs),
                Err(error) => {
                    tracing::warn!(error = %error, "не удалось посчитать токены ответа");
                    None
                }
            }
        } else {
            None
        };
        Ok((reply, tokens_per_second))
    }

    /// Компактный системный промпт для небольшой локальной модели.
    fn system_prompt(context: Option<&str>) -> String {
        let mut prompt = SYSTEM_PROMPT.to_owned();
        if let Some(context) = context {
            prompt.push_str(context);
        }
        prompt
    }

    fn looks_like_clarifying_question(text: &str) -> bool {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return false;
        }
        if trimmed.ends_with('?') {
            return true;
        }
        let lower = trimmed.to_lowercase();
        [
            "уточни",
            "какой ",
            "какое ",
            "какая ",
            "какие ",
            "что именно",
            "как именно",
            "вы имели в виду",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    }

    /// Извлекает AgentAction из ответа модели. Понимает чистый JSON,
    /// ```json ... ```, JSON в тексте, HTML-сущности и двойную JSON-кодировку.
    pub(crate) fn extract_agent_action(reply: &str) -> Result<AgentAction, serde_json::Error> {
        let cleaned = decode_html_entities(reply.trim());
        if let Ok(action) = Self::parse_action_value(&cleaned) {
            return Ok(action);
        }

        for block in Self::code_blocks(&cleaned) {
            if let Ok(action) = Self::parse_action_value(block.trim()) {
                return Ok(action);
            }
        }

        for object in Self::brace_objects(&cleaned) {
            if let Ok(action) = Self::parse_action_value(object) {
                return Ok(action);
            }
        }

        serde_json::from_str::<AgentAction>(&cleaned)
    }

    fn parse_action_value(text: &str) -> Result<AgentAction, serde_json::Error> {
        let value: serde_json::Value = serde_json::from_str(text)?;
        match value {
            serde_json::Value::String(inner) => {
                let inner = decode_html_entities(inner.trim());
                let action = Self::parse_action_value(&inner)?;
                Ok(action)
            }
            other => serde_json::from_value::<AgentAction>(other),
        }
    }

    /// Модель иногда отдаёт HTML-сущности или заворачивает final-JSON внутрь text.
    /// Возвращаем чистый текст для интерфейса.
    fn clean_final_text(raw: &str) -> String {
        let mut text = decode_html_entities(raw.trim());
        for _ in 0..3 {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                break;
            }
            let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                break;
            };
            match value {
                serde_json::Value::String(inner) => {
                    text = decode_html_entities(inner.trim());
                }
                serde_json::Value::Object(_) => {
                    let Ok(action) = serde_json::from_value::<AgentAction>(value) else {
                        break;
                    };
                    if action.normalized_kind() != "final" {
                        break;
                    }
                    match action.text {
                        Some(inner) if !inner.trim().is_empty() => {
                            text = decode_html_entities(inner.trim());
                        }
                        _ => break,
                    }
                }
                _ => break,
            }
        }
        if let Some(unwrapped) = strip_malformed_final_wrapper(&text) {
            text = decode_html_entities(unwrapped.trim());
        }
        let mut text = text.trim().to_owned();
        for prefix in ["Конечный ответ:", "Ответ:", "Итог:"] {
            if let Some(rest) = text.strip_prefix(prefix) {
                text = rest.trim().to_owned();
            }
        }
        text
    }

    fn code_blocks(text: &str) -> Vec<&str> {
        let mut blocks = Vec::new();
        let mut rest = text;
        while let Some(open) = rest.find("```") {
            let after_open = &rest[open + 3..];
            let content_start = after_open
                .find('\n')
                .map(|index| open + 3 + index + 1)
                .unwrap_or(open + 3);
            let from_content = &rest[content_start..];
            let Some(close) = from_content.find("```") else {
                break;
            };
            blocks.push(&from_content[..close]);
            rest = &from_content[close + 3..];
        }
        blocks
    }

    /// Находит все сбалансированные объекты { ... } с учётом строк и экранирования.
    fn brace_objects(text: &str) -> Vec<&str> {
        let mut objects = Vec::new();
        let mut start: Option<usize> = None;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;

        for (i, ch) in text.char_indices() {
            if in_string {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_string = false;
                }
                continue;
            }

            match ch {
                '"' => in_string = true,
                '{' => {
                    if depth == 0 {
                        start = Some(i);
                    }
                    depth += 1;
                }
                '}' if depth > 0 => {
                    depth -= 1;
                    if depth == 0
                        && let Some(s) = start.take()
                    {
                        objects.push(&text[s..i + 1]);
                    }
                }
                _ => {}
            }
        }
        objects
    }

    /// Оставляем пользователю только понятную часть ошибки, без внутренних
    /// инструкций, адресованных модели.
    fn public_error_detail(error: &str) -> String {
        let mut text = error.trim();
        for marker in [
            " Не используй",
            " Попробуй",
            " Если это",
            " Для запуска",
            " Для shell",
            " Вызови",
            " Сначала",
            " Посмотри",
            " Не объединяй",
        ] {
            if let Some(index) = text.find(marker) {
                text = &text[..index];
            }
        }
        let text = text.trim().trim_end_matches('.');
        if text.is_empty() {
            "Действие не выполнено".to_owned()
        } else {
            format!("{text}.")
        }
    }

    fn summary_fallback(summary: &ActionSummary) -> String {
        if !summary.ok {
            if summary.type_ == "find_apps" {
                return format!("Приложение «{}» не найдено.", summary.title);
            }
            return format!(
                "Не удалось выполнить действие: {}",
                summary.detail.as_deref().unwrap_or(&summary.title)
            );
        }
        match summary.type_.as_str() {
            "ask" => summary.title.clone(),
            "list_apps" => "Установленные приложения можно найти по названию.".to_owned(),
            "find_apps" => "Не удалось выбрать приложение. Уточните название.".to_owned(),
            "terminal" => "Команда выполнена.".to_owned(),
            "run_command" | "app" => format!("Готово: {} запущено.", summary.title),
            "close_app" => format!("Закрыто: {}.", summary.title),
            "search_youtube" | "search_google" | "search" => {
                format!("Открыл поиск: {}", summary.title)
            }
            "open_path" => format!("Открыл: {}", summary.title),
            "open_url" => format!("Открыл ссылку: {}", summary.title),
            _ => summary.title.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ActionSummary {
    #[serde(rename = "type")]
    pub type_: String,
    pub title: String,
    pub ok: bool,
    pub detail: Option<String>,
    /// Инструмент нашёл варианты, но не уверен в выборе — нужен вопрос пользователю.
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_choice: bool,
    /// Команда терминала из голосового режима ждёт подтверждения кнопкой.
    #[serde(default, skip_serializing_if = "is_false")]
    pub pending_confirmation: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl ActionSummary {
    pub fn run_command(title: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            type_: "run_command".to_owned(),
            title: title.into(),
            ok: true,
            detail,
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn terminal(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "terminal".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn search(
        type_: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            type_: type_.into(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn open_path(path: impl Into<String>) -> Self {
        Self {
            type_: "open_path".to_owned(),
            title: path.into(),
            ok: true,
            detail: None,
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn open_url(url: impl Into<String>) -> Self {
        Self {
            type_: "open_url".to_owned(),
            title: url.into(),
            ok: true,
            detail: None,
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn list_apps(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "list_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn find_apps(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "find_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn find_apps_choices(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "find_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: true,
            pending_confirmation: false,
        }
    }

    pub fn close_app(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "close_app".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn ask(text: impl Into<String>) -> Self {
        Self {
            type_: "ask".to_owned(),
            title: text.into(),
            ok: true,
            detail: None,
            needs_choice: false,
            pending_confirmation: false,
        }
    }

    pub fn pending_terminal(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "terminal".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: true,
        }
    }

    pub fn failed(
        type_: impl Into<String>,
        title: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            type_: type_.into(),
            title: title.into(),
            ok: false,
            detail: Some(detail.into()),
            needs_choice: false,
            pending_confirmation: false,
        }
    }
}

/// Модель может прислать 30 вместо "30".
fn string_or_number<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Option::<serde_json::Value>::deserialize(input)? {
        Some(serde_json::Value::String(text)) => Some(text),
        Some(serde_json::Value::Number(number)) => Some(number.to_string()),
        _ => None,
    })
}

/// Действие, которое модель просит выполнить. Распознаётся из JSON-ответа модели.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AgentAction {
    #[serde(default)]
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "string_or_number"
    )]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl AgentAction {
    /// Приводит названия действий к единому виду и поддерживает синонимы.
    pub fn normalized_kind(&self) -> String {
        let raw = self.action.trim().to_lowercase().replace(['-', ' '], "_");
        if matches!(
            raw.as_str(),
            "open"
                | "open_app"
                | "open_url"
                | "open_path"
                | "run_command"
                | "launch_app"
                | "find_apps"
        ) {
            return "open".to_owned();
        }
        match raw.as_str() {
            "terminal" | "run_terminal" | "shell" | "run_shell" | "bash" | "run_bash"
            | "execute_terminal" | "exec_terminal" => "terminal".to_owned(),
            "list"
            | "apps"
            | "get_apps"
            | "installed_apps"
            | "list_installed_apps"
            | "list_apps" => "list_apps".to_owned(),
            "youtube" | "search_yt" | "youtube_search" | "search_youtube" => {
                "search_youtube".to_owned()
            }
            "google" | "search" | "search_web" | "web_search" | "google_search"
            | "search_google" => "search_google".to_owned(),
            "answer" | "final" | "финал" | "итог" | "ответ" | "готово" => {
                "final".to_owned()
            }
            "ask" | "clarify" | "question" | "уточнить" | "уточнение" | "вопрос" => {
                "ask".to_owned()
            }
            "терминал" | "консоль" => "terminal".to_owned(),
            "close_app"
            | "close_application"
            | "quit_app"
            | "stop_app"
            | "kill_app"
            | "закрыть_приложение"
            | "закрой_приложение"
            | "закрытие_приложения" => "close_app".to_owned(),
            "поиск_google" | "гугл" => "search_google".to_owned(),
            "поиск_youtube" | "ютуб" => "search_youtube".to_owned(),
            _ => raw,
        }
    }

    /// Что открыть: принимаем любое из полей, в которое модель это положила.
    pub fn target(&self) -> Option<&str> {
        [
            &self.target,
            &self.url,
            &self.path,
            &self.query,
            &self.command,
        ]
        .into_iter()
        .find_map(|value| value.as_deref())
    }

    pub fn command(&self) -> Option<&str> {
        self.command.as_deref().or(self.target.as_deref())
    }

    pub fn url(&self) -> Option<&str> {
        self.url.as_deref().or(self.target.as_deref())
    }

    pub fn path(&self) -> Option<&str> {
        self.path
            .as_deref()
            .or(self.target.as_deref())
            .or(self.command.as_deref())
    }

    pub fn query(&self) -> Option<&str> {
        self.query
            .as_deref()
            .or(self.target.as_deref())
            .or(self.command.as_deref())
            .or(self.text.as_deref())
    }
}

#[derive(Debug, Serialize)]
pub struct TurnResult {
    pub reply: String,
    pub tokens_per_second: Option<f64>,
    pub actions: Vec<ActionSummary>,
}

#[derive(Debug, thiserror::Error)]
pub enum BrainError {
    #[error(transparent)]
    Llm(#[from] LlmError),
}

/// Некоторые слабые модели отдают JSON-final внутри text с неэкранированными
/// кавычками. Достаём текст, чтобы не показывать пользователю сырой JSON.
fn strip_malformed_final_wrapper(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if !trimmed.starts_with('{') || !trimmed.contains("\"action\"") || !trimmed.contains("\"text\"")
    {
        return None;
    }
    let (_, after_text) = trimmed.split_once("\"text\"")?;
    let after_colon = after_text.trim_start().strip_prefix(':')?.trim_start();
    let inner = after_colon.strip_prefix('"')?;
    let end = inner.rfind("\"}")?;
    let raw = inner[..end].trim_end_matches('"');
    Some(raw.replace("\\\"", "\"").replace("\\n", "\n"))
}

fn decode_html_entities(input: &str) -> String {
    let mut text = input.to_owned();
    // Повторяем, чтобы раскрыть и двойное экранирование вроде &amp;quot;.
    for _ in 0..3 {
        let next = text
            .replace("&quot;", "\"")
            .replace("&#34;", "\"")
            .replace("&#x22;", "\"")
            .replace("&apos;", "'")
            .replace("&#39;", "'")
            .replace("&#x27;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&nbsp;", " ")
            .replace("&amp;", "&");
        if next == text {
            break;
        }
        text = next;
    }
    text
}

/// Накапливает сырой поток модели и отдаёт только видимый пользователю текст:
/// для JSON-действия это значение поля text у final/ask, для обычного текста — как есть.
#[derive(Default)]
struct VisibleTextStream {
    raw: String,
    emitted: String,
}

impl VisibleTextStream {
    fn push(&mut self, delta: &str) -> Option<String> {
        self.raw.push_str(delta);
        let visible = visible_text(&self.raw);
        if visible == self.emitted {
            return None;
        }
        self.emitted = visible.clone();
        Some(visible)
    }
}

fn visible_text(raw: &str) -> String {
    let trimmed = raw.trim_start();
    if trimmed.is_empty() {
        return String::new();
    }
    let Some(json) = json_body(trimmed) else {
        return if trimmed.starts_with('{') || trimmed.starts_with("```") {
            String::new()
        } else {
            trimmed.to_owned()
        };
    };
    let Some(action) = json_string_field(json, "action") else {
        return String::new();
    };
    let action = action.trim().to_lowercase();
    if !matches!(
        action.as_str(),
        "final"
            | "answer"
            | "ask"
            | "clarify"
            | "question"
            | "ответ"
            | "итог"
            | "финал"
            | "готово"
            | "уточнить"
            | "уточнение"
            | "вопрос"
    ) {
        return String::new();
    }
    json_string_field(json, "text").unwrap_or_default()
}

fn json_body(text: &str) -> Option<&str> {
    if text.starts_with('{') {
        return Some(text);
    }
    let after_fence = text.strip_prefix("```")?;
    let after_newline = after_fence.split_once('\n')?.1;
    let trimmed = after_newline.trim_start();
    trimmed.starts_with('{').then_some(trimmed)
}

fn json_string_field(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let index = text.find(&needle)?;
    let rest = text[index + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    Some(decode_partial_string(rest))
}

fn decode_partial_string(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some('u') => {
                    let mut hex = String::new();
                    for _ in 0..4 {
                        match chars.next() {
                            Some(digit) => hex.push(digit),
                            None => return out,
                        }
                    }
                    if let Ok(code) = u32::from_str_radix(&hex, 16)
                        && let Some(decoded) = char::from_u32(code)
                    {
                        out.push(decoded);
                    }
                }
                Some(other) => out.push(other),
                None => break,
            },
            '"' => break,
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn math_and_ambiguous_requests_cannot_execute_model_actions() {
        let brain = Brain::new(LlmClient::new("http://127.0.0.1:1/v1", "stub").unwrap());
        for request in [
            "2+2=?",
            "Как закрыть Firefox?",
            "Открой что-нибудь",
            "Проверь 2+2",
        ] {
            let allowed = turn_actions(request, &[]);
            assert_eq!(allowed, ["ask", "final"]);
            let result = brain
                .handle_response(
                    request,
                    &[],
                    allowed,
                    r#"{"action":"terminal","command":"ls"}"#,
                    None,
                    |_| panic!("the model triggered a system action without permission"),
                )
                .await;
            assert_eq!(result.actions[0].type_, "ask");
        }

        let request = "2+2=?";
        let result = brain
            .handle_response(
                request,
                &[],
                turn_actions(request, &[]),
                r#"{"action":"final","text":"4"}"#,
                None,
                |_| panic!("math question triggered a system action"),
            )
            .await;
        assert_eq!(result.reply, "4");
        assert!(result.actions.is_empty());
    }

    #[tokio::test]
    async fn explicit_search_and_shell_requests_keep_their_own_tools() {
        assert!(turn_actions("Выполни команду ls", &[]).contains(&"terminal"));
        assert!(!turn_actions("Открой терминал", &[]).contains(&"terminal"));
        assert_eq!(
            turn_actions("ютуб про еду", &[]),
            ["search_youtube", "ask", "final"]
        );
        let request = "Найди в Google проект ZOKY";
        let brain = Brain::new(LlmClient::new("http://127.0.0.1:1/v1", "stub").unwrap());
        let result = brain
            .handle_response(
                request,
                &[],
                turn_actions(request, &[]),
                r#"{"action":"search_google","query":"ZOKY"}"#,
                None,
                |action| {
                    assert_eq!(action.query(), Some("ZOKY"));
                    Ok(ActionSummary::search("search_google", "ZOKY", "stub"))
                },
            )
            .await;
        assert_eq!(result.actions[0].type_, "search_google");
    }

    #[test]
    fn media_needs_a_player_word() {
        assert!(mentions_media("поставь на паузу", &[]));
        assert!(mentions_media("назад на 10 секунд", &[]));
        assert!(!mentions_media("выключи свет", &[]));
        assert!(!mentions_media("открой дискорд", &[]));
    }
}
