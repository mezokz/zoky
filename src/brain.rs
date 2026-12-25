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
        context: Option<&str>,
        mut execute_action: F,
        max_iterations: usize,
    ) -> Result<TurnResult, BrainError>
    where
        F: FnMut(&AgentAction) -> Result<ActionSummary, String>,
    {
        // История чата намеренно не передаётся: каждый запрос независим.
        // Внутри одного запроса сообщения агентного цикла сохраняются.
        let mut messages = Vec::with_capacity(3);
        // System-сообщение всегда должно быть первым.
        messages.push(ChatMessage::system(Self::system_prompt(context)));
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

    /// Системный промпт с JSON-схемой доступных действий агента.
    fn system_prompt(context: Option<&str>) -> String {
        let mut prompt = r#"Ты — ZoKy, локальный AI-агент на Linux. Ты сам выполняешь задачи через инструменты.
Отвечай ТОЛЬКО одним JSON-объектом, без markdown и текста вокруг.

Поля JSON-действия:
- action: имя действия (обязательно)
- find_apps: query — название приложения
- run_command: command — точная команда приложения из find_apps
- terminal: command — shell-команда
- open_path: path — путь к папке/файлу
- open_url: url — адрес сайта
- search_youtube / search_google: query — поисковый запрос
- list_apps: без дополнительных полей
- final: text — краткий ответ пользователю

Как выбирать действие:
- Несколько задач в одном запросе — выполни ВСЕ по очереди, не завершайся после первой.
- Открыть приложение: сначала find_apps, затем run_command с точной командой из результата.
- Открыть папку/файл по пути: open_path.
- Консоль, процессы, службы, громкость, сеть, файлы, диагностика: terminal.
- Поиск в Google/YouTube: search_google/search_youtube (результаты поиска ты не видишь — не выдумывай их).
- Погода: search_google с запросом погоды.
- Текущее время/дата: terminal с командой date; не говори, что не имеешь доступа ко времени.
- Обычный вопрос или «что умеешь»: final без инструментов.

Как работать с консолью:
- Сам подбирай shell-команду под задачу и смотри её вывод. Если не знаешь точное имя — сначала выполни диагностику: ps, pgrep, systemctl status, ls, which.
- Процессы: сначала только `pgrep -af "имя"` или `ps -eo pid,comm,args | grep -i "имя"`, затем отдельным вызовом `pkill -f "имя"` или `kill PID`.
- Службы: `systemctl --user status name`, `systemctl --user stop name`. Не убивай systemd/PID 1.
- Громкость: pactl/wpctl/amixer.
- Используй данные из запроса пользователя и вывод инструментов; не копируй команды из подсказок, если они не относятся к задаче.
- terminal возвращает stdout/stderr и код ошибки. Если команда не сработала — исправь её по выводу.

Правила:
1. run_command ТОЛЬКО запускает приложение и принимает одну команду из find_apps. Никаких пайпов, grep, awk, xargs, kill, pkill, find_apps или run_command внутри run_command.
2. Любые shell-команды и пайпы — только через terminal.
3. Не используй list_apps и не перечисляй программы без прямой просьбы.
4. Не повторяй уже выполненное действие. После результата инструмента вызови следующее действие или верни final.
5. final.text — обычный текст, 1 предложение, без JSON и технических деталей. Не придумывай результат, которого не вернул инструмент.
6. Если инструмент вернул ошибку — не повторяй то же действие; измени действие или честно скажи в final, что не получилось.
7. КРИТИЧНО: каждый ответ — ровно один JSON-объект с полем action. Никаких пояснений, markdown и слов вроде «Ответ:».

Значения полей бери из запроса и подсказки. Не пиши вместо них шаблонные фразы вроде «имя_действия» или «команда».
"#
        .to_owned();

        if let Some(context) = context.map(str::trim).filter(|value| !value.is_empty()) {
            prompt.push_str("\nПодсказка: ");
            prompt.push_str(context);
            prompt.push('\n');
        }
        prompt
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
        let detail = summary.detail.as_deref().unwrap_or_default();
        let detail = if detail.chars().count() > 1800 {
            let mut truncated: String = detail.chars().take(1800).collect();
            truncated.push('…');
            truncated
        } else {
            detail.to_owned()
        };
        if !summary.ok {
            return format!(
                "Ошибка действия {kind}: {}. \
                 Посмотри текст ошибки, при необходимости сначала выполни диагностическую команду \
                 (ps/pgrep/systemctl status/ls/which), затем исправь действие. \
                 Или верни final с честным кратким ответом. Ответь только JSON.",
                summary.detail.as_deref().unwrap_or("неизвестная ошибка")
            );
        }
        match kind {
            "find_apps" => {
                let suggested = detail
                    .lines()
                    .next()
                    .and_then(|line| line.split(" — команда: ").nth(1))
                    .and_then(|rest| rest.split(" — ").next())
                    .map(str::trim)
                    .filter(|value| !value.is_empty());
                let next = suggested
                    .map(|command| {
                        format!(
                            "Следующее действие для запуска лучшего совпадения: \
                             {{\"action\":\"run_command\",\"command\":\"{command}\"}}. \
                             Не используй kill/pkill и terminal для запуска приложения."
                        )
                    })
                    .unwrap_or_else(|| {
                        "Выбери подходящее приложение и вызови run_command с точной командой \
                         из результата. Не используй kill/pkill для запуска."
                            .to_owned()
                    });
                format!(
                    "Результат find_apps:\n{detail}\n\n{next}\n\
                     Не повторяй find_apps с тем же запросом. Ответь только JSON."
                )
            }
            "terminal" => format!(
                "Вывод терминала:\n{detail}\n\n\
                 Если задача выполнена — верни final с кратким результатом. \
                 Если нужно продолжить — верни следующее действие. Ответь только JSON."
            ),
            "run_command" => format!(
                "Приложение запущено: {}. Не вызывай run_command с ним повторно. \
                 Если в запросе пользователя есть ещё действия — выполни их следующим действием. \
                 Если это была единственная задача — верни final ровно: «Запущено: {}». Ответь только JSON.",
                summary.title, summary.title
            ),
            "open_path" => format!(
                "Путь открыт: {}. Не повторяй open_path. \
                 Если в запросе есть ещё действия — выполни их. \
                 Если всё сделано — верни final ровно: «Открыл: {}». Ответь только JSON.",
                summary.title, summary.title
            ),
            "search_google" | "search_youtube" => format!(
                "Страница поиска открыта в браузере: {}. Не повторяй поиск. \
                 Ты не видишь результаты и не должен их выдумывать. \
                 Если в запросе есть ещё действия — выполни их; иначе верни final ровно: \
                 «Открыл поиск: {}». Ответь только JSON.",
                summary.title, summary.title
            ),
            "list_apps" => format!(
                "{detail} Если нужен поиск конкретного приложения, используй find_apps. \
                 Ответь только JSON."
            ),
            _ => format!(
                "Результат действия {kind}: {}. Если задача выполнена — верни final; \
                 иначе верни следующее действие. Ответь только JSON.",
                summary.title
            ),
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
            "list_apps" => "Установленные приложения можно найти по названию.".to_owned(),
            "find_apps" => "Не удалось выбрать приложение. Уточните название.".to_owned(),
            "terminal" => "Команда выполнена.".to_owned(),
            "run_command" | "app" => format!("Готово: {} запущено.", summary.title),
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
}

impl ActionSummary {
    pub fn run_command(title: impl Into<String>, detail: Option<String>) -> Self {
        Self {
            type_: "run_command".to_owned(),
            title: title.into(),
            ok: true,
            detail,
        }
    }

    pub fn terminal(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "terminal".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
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
        }
    }

    pub fn open_path(path: impl Into<String>) -> Self {
        Self {
            type_: "open_path".to_owned(),
            title: path.into(),
            ok: true,
            detail: None,
        }
    }

    pub fn open_url(url: impl Into<String>) -> Self {
        Self {
            type_: "open_url".to_owned(),
            title: url.into(),
            ok: true,
            detail: None,
        }
    }

    pub fn list_apps(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "list_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
        }
    }

    pub fn find_apps(title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            type_: "find_apps".to_owned(),
            title: title.into(),
            ok: true,
            detail: Some(detail.into()),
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
        }
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

impl AgentAction {
    /// Приводит названия действий к единому виду и поддерживает синонимы.
    pub fn normalized_kind(&self) -> String {
        let raw = self.action.trim().to_lowercase().replace(['-', ' '], "_");
        match raw.as_str() {
            "launch_app" | "launch_application" | "start_app" | "open_app" | "run" | "launch"
            | "start" | "execute" | "execute_command" | "run_command" => "run_command".to_owned(),
            "find_app" | "find_apps" | "search_app" | "search_apps" | "search_application"
            | "locate_app" | "find_application" => "find_apps".to_owned(),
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
            "open" | "open_link" | "open_url" => "open_url".to_owned(),
            "open_path" | "open_folder" | "open_directory" | "open_file" | "open_location"
            | "show_in_folder" => "open_path".to_owned(),
            "answer" | "final" => "final".to_owned(),
            _ => raw,
        }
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
            "run_command" | "terminal" => self.command(),
            "open_path" => self.path(),
            "open_url" => self.url(),
            "search_google" | "search_youtube" | "find_apps" => self.query(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_fenced_action() {
        let reply = "```json\n{\"action\":\"search_youtube\",\"query\":\"новости\"}\n```";
        let action = Brain::extract_agent_action(reply).unwrap();
        assert_eq!(action.normalized_kind(), "search_youtube");
        assert_eq!(action.query(), Some("новости"));
    }

    #[test]
    fn extracts_action_from_text() {
        let reply = "Выполняю: {\"action\":\"run_command\",\"command\":\"firefox\"} готово";
        let action = Brain::extract_agent_action(reply).unwrap();
        assert_eq!(action.normalized_kind(), "run_command");
        assert_eq!(action.command(), Some("firefox"));
    }

    #[test]
    fn unwraps_escaped_final_and_html_entities() {
        let raw = "{&quot;action&quot;:&quot;final&quot;,&quot;text&quot;:&quot;Готово&quot;}";
        let action = Brain::extract_agent_action(raw).unwrap();
        assert_eq!(action.normalized_kind(), "final");
        assert_eq!(
            Brain::clean_final_text(action.text.as_deref().unwrap()),
            "Готово"
        );

        let nested =
            r#"{"action":"final","text":"{\"action\":\"final\",\"text\":\"Поиск открыт\"}"}"#;
        let action = Brain::extract_agent_action(nested).unwrap();
        assert_eq!(
            Brain::clean_final_text(action.text.as_deref().unwrap()),
            "Поиск открыт"
        );
    }

    #[test]
    fn supports_url_field_and_aliases() {
        let action: AgentAction =
            serde_json::from_str(r#"{"action":"open_url","url":"https://example.com"}"#).unwrap();
        assert_eq!(action.url(), Some("https://example.com"));

        let action: AgentAction =
            serde_json::from_str(r#"{"action":"launch_app","target":"Firefox"}"#).unwrap();
        assert_eq!(action.normalized_kind(), "run_command");
        assert_eq!(action.command(), Some("Firefox"));
    }
}
