use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::core::ChatMessage;
use crate::llm::{LlmClient, LlmError};

pub struct Brain {
    client: LlmClient,
}

impl Brain {
    pub fn new(client: LlmClient) -> Self {
        Self { client }
    }

    /// Одиночный ответ модели без итераций (сохранён для обратной совместимости).
    pub async fn handle(&self, request: &str) -> Result<TurnResult, BrainError> {
        // История чата намеренно не передаётся: каждый запрос независим.
        let mut messages = Vec::with_capacity(2);
        messages.push(ChatMessage::system(Self::system_prompt(None)));
        messages.push(ChatMessage::user(request));

        let (reply, tokens_per_second) = self.complete_and_rate(&messages).await?;
        Ok(TurnResult {
            reply,
            tokens_per_second,
            actions: Vec::new(),
        })
    }

    /// Итеративный агентный цикл: модель возвращает действие, бэкенд выполняет его,
    /// результат подаётся обратно в модель, и так до получения финального ответа.
    ///
    /// `context` — необязательная подсказка от бэкенда (например, найденное
    /// установленное приложение и его команда). Она добавляется в system-промпт.
    pub async fn handle_iterative<F>(
        &self,
        request: &str,
        history: &[ChatMessage],
        context: Option<&str>,
        mut execute_action: F,
        max_iterations: usize,
    ) -> Result<TurnResult, BrainError>
    where
        F: FnMut(&AgentAction) -> Result<ActionSummary, String>,
    {
        // Обычно история пуста. Она передаётся только как короткий фрагмент
        // уточняющего диалога и очищается после разрешения неоднозначности.
        let mut messages = Vec::with_capacity(3 + history.len());
        // System-сообщение всегда должно быть первым.
        messages.push(ChatMessage::system(Self::system_prompt(context)));
        messages.extend(history.iter().cloned());
        messages.push(ChatMessage::user(request));

        let mut actions: Vec<ActionSummary> = Vec::new();
        let mut tokens_per_second: Option<f64> = None;
        let mut last_reply: Option<String> = None;
        let mut last_signature: Option<String> = None;
        let mut last_summary: Option<ActionSummary> = None;
        let mut compound_nudges = 0usize;

        for _ in 0..max_iterations {
            let (reply, rate) = self.complete_and_rate(&messages).await?;
            last_reply = Some(reply.clone());
            tokens_per_second = rate;

            let action = match Self::extract_agent_action(&reply) {
                Ok(action) => action,
                Err(_) => {
                    // Ответ не является действием — воспринимаем как финальный текст.
                    return Ok(TurnResult {
                        reply: Self::clean_final_text(&reply),
                        tokens_per_second,
                        actions,
                    });
                }
            };

            let kind = action.normalized_kind();
            // В историю кладём нормализованный JSON, а не markdown-обёртку модели.
            messages.push(ChatMessage::assistant(
                serde_json::to_string(&action).unwrap_or_else(|_| reply.clone()),
            ));

            if kind == "ask" {
                let raw = action
                    .text
                    .as_deref()
                    .or_else(|| action.query())
                    .unwrap_or_default();
                let question = Self::clean_final_text(raw);
                if question.is_empty() {
                    messages.push(ChatMessage::user(
                        "В ask нужно передать короткий вопрос в поле text. Ответь только JSON."
                            .to_owned(),
                    ));
                    continue;
                }
                let summary = ActionSummary::ask(question.clone());
                actions.push(summary);
                return Ok(TurnResult {
                    reply: question,
                    tokens_per_second,
                    actions,
                });
            }

            if kind == "final" {
                // Слабая модель часто завершается после первого действия в
                // составном запросе («открой X и поставь громкость 70»).
                let completed = actions
                    .iter()
                    .filter(|item| {
                        item.ok && !matches!(item.type_.as_str(), "find_apps" | "list_apps")
                    })
                    .count();
                if compound_nudges < 2
                    && completed < 2
                    && Self::looks_like_compound_request(request)
                {
                    compound_nudges += 1;
                    messages.push(ChatMessage::user(
                        "Ты выполнил не все задачи из исходного запроса. \
                         Выполни оставшиеся действия по порядку. \
                         Не возвращай final, пока все задачи не выполнены. Ответь только JSON."
                            .to_owned(),
                    ));
                    continue;
                }
                let mut reply = Self::clean_final_text(action.text.as_deref().unwrap_or_default());
                // После неудачного поиска приложения не даём модели придумать
                // вежливую «службу поддержки» вместо честного «не найдено».
                if let Some(last) = actions.last()
                    && !last.ok
                    && last.type_ == "find_apps"
                {
                    reply = format!("Приложение «{}» не найдено.", last.title);
                }
                // Модель может переспросить обычным текстом, а не через ask.
                // Если действий ещё не было, сохраняем такой вопрос как
                // уточнение, чтобы следующий ответ попал в короткую историю.
                if actions.is_empty() && Self::looks_like_clarifying_question(&reply) {
                    let summary = ActionSummary::ask(reply.clone());
                    actions.push(summary);
                }
                return Ok(TurnResult {
                    reply,
                    tokens_per_second,
                    actions,
                });
            }

            let signature = action.signature(&kind);
            if last_signature.as_deref() == Some(signature.as_str()) {
                // Небольшие локальные модели иногда повторяют действие вместо
                // следующего шага. Даём одно явное исправление, но не выполняем
                // действие повторно.
                messages.push(ChatMessage::user(format!(
                    "Действие {kind} уже выполнено. Не повторяй его. \
                     Если задача выполнена — верни final с кратким ответом; \
                     иначе верни следующее действие. Ответь только JSON."
                )));
                continue;
            }

            match execute_action(&action) {
                Ok(summary) => {
                    actions.push(summary.clone());
                    if summary.type_ == "ask" {
                        return Ok(TurnResult {
                            reply: summary.title,
                            tokens_per_second,
                            actions,
                        });
                    }
                    last_summary = Some(summary.clone());
                    last_signature = Some(signature);
                    messages.push(ChatMessage::user(Self::tool_result_text(&kind, &summary)));
                }
                Err(error) => {
                    let title = action
                        .command()
                        .or_else(|| action.query())
                        .or_else(|| action.url())
                        .unwrap_or(&kind)
                        .to_owned();
                    let summary = ActionSummary::failed(
                        kind.clone(),
                        title,
                        Self::public_error_detail(&error),
                    );
                    actions.push(summary.clone());
                    last_summary = Some(summary);
                    last_signature = Some(signature);
                    messages.push(ChatMessage::user(format!(
                        "Ошибка действия {kind}: {error}. \
                         Исправь действие или верни final с кратким ответом. Ответь только JSON."
                    )));
                }
            }
        }

        let reply = last_summary
            .as_ref()
            .map(Self::summary_fallback)
            .or(last_reply)
            .unwrap_or_default();
        Ok(TurnResult {
            reply,
            tokens_per_second,
            actions,
        })
    }

    async fn complete_and_rate(
        &self,
        messages: &[ChatMessage],
    ) -> Result<(String, Option<f64>), LlmError> {
        let start = Instant::now();
        let reply = self.client.complete(messages).await?;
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

    /// Простая эвристика для составных просьб: два действия и связка «и/затем».
    fn looks_like_compound_request(request: &str) -> bool {
        let lower = request.to_lowercase();
        let has_connector = [" и ", " затем ", " потом ", " после этого ", " также "]
            .iter()
            .any(|word| lower.contains(word));
        if !has_connector {
            return false;
        }
        let verbs = [
            "открой",
            "открыть",
            "запусти",
            "запустить",
            "поставь",
            "поставить",
            "сделай",
            "сделать",
            "установи",
            "включи",
            "выключи",
            "найди",
            "найти",
            "проверь",
            "зайди",
            "перейди",
            "напиши",
            "отправь",
            "создай",
        ];
        verbs.iter().filter(|verb| lower.contains(**verb)).count() >= 2
    }

    /// Компактный системный промпт для небольшой локальной модели.
    fn system_prompt(context: Option<&str>) -> String {
        let mut prompt = r#"Ты ZoKy, голосовой помощник на Linux. Отвечай ровно одним JSON-объектом.
Действия:
open (target): открыть приложение, сайт или папку. Приложение это или сайт, программа решит сама.
close_app (query): закрыть приложение.
search_google, search_youtube (query): найти.
time: узнать время и дату.
volume (query): "30" поставить, "+10" громче, "-10" тише, "mute" выключить звук, "unmute" включить.
media (query): "pause" пауза, "play" продолжить, "next" следующий трек, "previous" предыдущий трек, "+10" вперёд на 10 сек, "-10" назад на 10 сек.
terminal (command): расчёты, файлы, процессы.
ask (text): уточнить, если непонятно.
final (text): ответить или завершить.
Правила:
- Одно сообщение — одно действие. Если задача выполнена, сразу верни final.
- Музыка, видео и плеер — это media, а не volume и не close_app.
- Запуск приложения — только open; после open не добавляй media.
- «назад на N секунд» — media "-N", «вперёд на N секунд» — media "+N".
Примеры:
"зайди в папку проекты" -> {"action":"open","target":"папка проекты"}
"найди папку загрузки и открой её" -> {"action":"open","target":"загрузки"}
"открой проводник" -> {"action":"open","target":"проводник"}
"открой файлы" -> {"action":"open","target":"файлы"}
"открой пинтерест" -> {"action":"open","target":"пинтерест"}
"вруби дискорд" -> {"action":"open","target":"дискорд"}
"запусти яндекс музыку" -> {"action":"open","target":"яндекс музыка"}
"хочу посмотреть котиков на ютубе" -> {"action":"search_youtube","query":"котики"}
"сделай потише" -> {"action":"volume","query":"-10"}
"громкость на тридцать" -> {"action":"volume","query":"30"}
"прибавь на 30" -> {"action":"volume","query":"+30"}
"выключи звук" -> {"action":"volume","query":"mute"}
"включи музыку" -> {"action":"media","query":"play"}
"выключи музыку" -> {"action":"media","query":"pause"}
"назад на 10 секунд" -> {"action":"media","query":"-10"}
"следующий трек" -> {"action":"media","query":"next"}
"предыдущий трек" -> {"action":"media","query":"previous"}
"который час" -> {"action":"time"}
"как дела?" -> {"action":"final","text":"Отлично! Чем помочь?"}
Не выдумывай результаты. Сделав всё, верни final одним коротким предложением.
"#
        .to_owned();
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

    fn tool_result_text(kind: &str, summary: &ActionSummary) -> String {
        let detail: String = summary
            .detail
            .as_deref()
            .unwrap_or(&summary.title)
            .chars()
            .take(1400)
            .collect();
        format!("Результат {kind}: {detail}\nДальше: следующее действие или final. Только JSON.")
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
        }
    }

    pub fn terminal(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "terminal".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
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
        }
    }

    pub fn open_path(path: impl Into<String>) -> Self {
        Self {
            type_: "open_path".to_owned(),
            title: path.into(),
            ok: true,
            detail: None,
            needs_choice: false,
        }
    }

    pub fn open_url(url: impl Into<String>) -> Self {
        Self {
            type_: "open_url".to_owned(),
            title: url.into(),
            ok: true,
            detail: None,
            needs_choice: false,
        }
    }

    pub fn list_apps(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "list_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
        }
    }

    pub fn find_apps(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "find_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
        }
    }

    pub fn find_apps_choices(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "find_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: true,
        }
    }

    pub fn close_app(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "close_app".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
            needs_choice: false,
        }
    }

    pub fn ask(text: impl Into<String>) -> Self {
        Self {
            type_: "ask".to_owned(),
            title: text.into(),
            ok: true,
            detail: None,
            needs_choice: false,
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
        }
    }
}

/// Модель может прислать 30 вместо "30".
fn string_or_number<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Option<String>, D::Error> {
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
            "open" | "open_app" | "open_url" | "open_path" | "run_command" | "launch_app" | "find_apps"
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
        [&self.target, &self.url, &self.path, &self.query, &self.command]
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

    pub fn signature(&self, kind: &str) -> String {
        let value = match kind {
            "terminal" => self.command(),
            "open" => self.target(),
            "search_google" | "search_youtube" | "find_apps" | "close_app" | "volume" | "media" => self.query(),
            _ => None,
        }
        .unwrap_or("")
        .trim()
        .to_lowercase();
        format!("{kind}:{value}")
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

