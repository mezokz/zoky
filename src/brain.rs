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
        let mut terminal_nudges = 0usize;
        let terminal_task = request_needs_terminal_calculation(request);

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
                // Для задач с датами и расчётами не принимаем ответ без
                // терминала или после одной лишь команды date: просим модель
                // получить точный результат через terminal/python3.
                if terminal_task && terminal_nudges < 2 {
                    let terminal_actions = actions
                        .iter()
                        .filter(|item| item.ok && item.type_ == "terminal")
                        .collect::<Vec<_>>();
                    let only_date_probe = terminal_actions.len() == 1
                        && terminal_actions[0].title.trim().starts_with("date")
                        && !terminal_actions[0].title.contains("python");
                    if terminal_actions.is_empty() || only_date_probe {
                        terminal_nudges += 1;
                        messages.push(ChatMessage::user(
                            "Для этой задачи нужен точный результат из терминала. \
                             Вызови terminal с python3, который сам получит текущую дату и \
                             вычислит ответ. Не считай в уме. Ответь только JSON."
                                .to_owned(),
                        ));
                        continue;
                    }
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
        let mut prompt = r#"Ты ZoKy — локальный AI-агент на Linux. Ты выполняешь задачи по шагам через инструменты.
Каждый ответ — ровно один JSON-объект без markdown и текста вокруг.

ПОЛЕ action — инструмент:
- terminal — поле command: выполнить shell-команду и получить stdout/stderr/код.
- find_apps — поле query: найти установленное приложение.
- run_command — поле command: запустить приложение точной командой из find_apps.
- close_app — поле query: найти запущенное приложение по названию и закрыть его процесс.
- open_path — поле path: открыть файл или папку.
- open_url — поле url: открыть сайт.
- search_google — поле query: открыть поиск Google.
- search_youtube — поле query: открыть поиск YouTube.
- list_apps — без дополнительных полей.
- ask — поле text: задать пользователю один короткий уточняющий вопрос.
- final — поле text: завершить и дать короткий ответ.

ПРАВИЛА:
1. Один шаг — одно действие. После результата инструмента реши: нужен ещё инструмент или final.
2. Не выдумывай даты, числа, имена, вывод команд и результаты. Для реальных данных используй terminal и опирайся на его вывод.
3. Для времени, дат, вычислений, файлов, процессов, служб и диагностики используй terminal. Можно вызывать его несколько раз, пока данных не хватит.
4. Если запрос неоднозначен, не хватает параметра или подходят несколько приложений — вызови ask с одним коротким вопросом. Не угадывай.
5. Приложение: find_apps → run_command с точной командой из результата. Shell-команды и пайпы — только terminal.
6. Закрыть приложение: close_app с названием. Если подходят несколько — сначала ask.
7. Сайт или сервис: open_url. Если адрес неизвестен — ask.
8. Процессы: сначала pgrep/ps, затем отдельным действием pkill/kill. Службы: systemctl. Не убивай PID 1.
9. Если инструмент вернул ошибку — не повторяй то же действие; исправь команду или верни final с честным ответом.
10. final.text — одно короткое предложение, без JSON и технических деталей. Не повторяй уже выполненное действие.

Значения полей бери из запроса и результатов инструментов. Не пиши вместо них шаблонные слова.
"#
        .to_owned();

        if let Some(now) = current_datetime_hint() {
            prompt.push_str("\nСейчас в системе: ");
            prompt.push_str(&now);
            prompt.push('\n');
        }
        if let Some(context) = context.map(str::trim).filter(|value| !value.is_empty()) {
            prompt.push_str("Подсказка: ");
            prompt.push_str(context);
            prompt.push('\n');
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
        let detail = summary.detail.as_deref().unwrap_or_default();
        let detail = if detail.chars().count() > 1400 {
            let mut truncated: String = detail.chars().take(1400).collect();
            truncated.push('…');
            truncated
        } else {
            detail.to_owned()
        };
        if !summary.ok {
            return format!(
                "ОШИБКА {kind}: {detail}\nИсправь действие или верни final с честным ответом. Ответь только JSON."
            );
        }
        match kind {
            "find_apps" => {
                if summary.needs_choice {
                    return format!(
                        "find_apps: точного совпадения нет. Не запускай приложение наугад. \
                         Вызови ask с одним коротким вопросом и предложи варианты из списка:\n{detail}\n\
                         Ответь только JSON."
                    );
                }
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
                            "Следующее действие: {{\"action\":\"run_command\",\"command\":\"{command}\"}}. \
                             Если не уверен в выборе — используй ask."
                        )
                    })
                    .unwrap_or_else(|| {
                        "Выбери приложение и вызови run_command с его command. Если не уверен — ask."
                            .to_owned()
                    });
                format!("find_apps результат:\n{detail}\n\n{next}\nОтветь только JSON.")
            }
            "terminal" => format!(
                "terminal результат:\n{detail}\n\n\
                 Если данных достаточно — верни final с кратким ответом. \
                 Если нужно продолжить — вызови следующий инструмент. Ответь только JSON."
            ),
            "run_command" => format!(
                "run_command: приложение «{}» запущено. \
                 Если задач больше нет — верни final коротко: «Запущено: {}». \
                 Иначе выполни следующее действие. Ответь только JSON.",
                summary.title, summary.title
            ),
            "close_app" => format!(
                "close_app: приложение «{}» закрыто. \
                 Если задач больше нет — верни final коротко: «Закрыто: {}». \
                 Иначе выполни следующее действие. Ответь только JSON.",
                summary.title, summary.title
            ),
            "open_path" => format!(
                "open_path: путь «{}» открыт. \
                 Если задач больше нет — верни final коротко: «Открыл: {}». \
                 Иначе выполни следующее действие. Ответь только JSON.",
                summary.title, summary.title
            ),
            "search_google" | "search_youtube" => format!(
                "{}: открыт поиск «{}». Результаты тебе не видны — не выдумывай их. \
                 Если задач больше нет — верни final коротко: «Открыл поиск: {}». \
                 Иначе выполни следующее действие. Ответь только JSON.",
                kind, summary.title, summary.title
            ),
            "list_apps" => format!(
                "{detail}\nЕсли нужен поиск конкретного приложения — используй find_apps. \
                 Ответь только JSON."
            ),
            _ => format!(
                "{kind}: {}. Если задача выполнена — верни final; иначе следующее действие. \
                 Ответь только JSON.",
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
            "answer" | "final" | "финал" | "итог" | "ответ" | "готово" => {
                "final".to_owned()
            }
            "ask" | "clarify" | "question" | "уточнить" | "уточнение" | "вопрос" => {
                "ask".to_owned()
            }
            "терминал" | "консоль" => "terminal".to_owned(),
            "найти_приложение" | "поиск_приложений" => {
                "find_apps".to_owned()
            }
            "запустить_приложение" => "run_command".to_owned(),
            "close_app"
            | "close_application"
            | "quit_app"
            | "stop_app"
            | "kill_app"
            | "закрыть_приложение"
            | "закрой_приложение"
            | "закрытие_приложения" => "close_app".to_owned(),
            "открыть_путь" | "открыть_папку" => "open_path".to_owned(),
            "открыть_ссылку" | "открыть_сайт" => "open_url".to_owned(),
            "поиск_google" | "гугл" => "search_google".to_owned(),
            "поиск_youtube" | "ютуб" => "search_youtube".to_owned(),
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
            "search_google" | "search_youtube" | "find_apps" | "close_app" => self.query(),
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

fn current_datetime_hint() -> Option<String> {
    let output = std::process::Command::new("date")
        .args(["+%Y-%m-%d %H:%M %Z"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!value.is_empty()).then_some(value)
}

fn request_needs_terminal_calculation(request: &str) -> bool {
    let lower = request.to_lowercase();
    let asks_calc = [
        "сравни",
        "через сколько",
        "сколько дней",
        "сколько осталось",
        "посчитай",
        "разниц",
        "когда ",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    asks_calc
        && (lower.contains("дат")
            || lower.contains("время")
            || lower.contains("год")
            || lower.contains("дн")
            || lower.contains("час")
            || lower.contains("месяц"))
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
    fn prompt_marks_tools_and_supports_ask() {
        let action =
            Brain::extract_agent_action(r#"{"action":"ask","text":"Уточните приложение"}"#)
                .unwrap();
        assert_eq!(action.normalized_kind(), "ask");
        assert_eq!(action.text.as_deref(), Some("Уточните приложение"));

        let prompt = Brain::system_prompt(None);
        for tool in [
            "terminal",
            "find_apps",
            "run_command",
            "close_app",
            "open_url",
            "ask",
            "final",
        ] {
            assert!(
                prompt.contains(tool),
                "prompt должен описывать инструмент {tool}"
            );
        }
        assert!(prompt.contains("Не выдумывай"));
    }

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
