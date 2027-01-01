use super::*;
use serde_json::{Value, json};
use zoky_app::{LOCAL_MODEL_ID, LlmClient, core::ChatMessage};

async fn request(base: &str, prompt: String, text: &str, schema: Value) -> Result<Value> {
    let client = LlmClient::new(base, LOCAL_MODEL_ID).map_err(|e| e.to_string())?;
    let messages = [ChatMessage::system(prompt), ChatMessage::user(text)];
    let raw = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        client.complete(&messages, &schema),
    )
    .await
    .map_err(|_| "Модель не ответила за 30 секунд.")?
    .map_err(|e| format!("Ошибка локальной модели. {e}"))?;
    serde_json::from_str(&raw).map_err(|_| "Модель вернула некорректный ответ.".into())
}

pub async fn draft(base: &str, text: &str) -> Result<Value> {
    let cat = catalog();
    let allowed = cat
        .iter()
        .filter(|a| {
            a.unavailable.is_empty()
                && matches!(
                    a.id.as_str(),
                    "browser"
                        | "terminal"
                        | "launch"
                        | "time"
                        | "notify"
                        | "url"
                        | "youtube"
                        | "search"
                        | "pause"
                        | "play"
                        | "wait"
                )
        })
        .collect::<Vec<_>>();
    let names: Vec<_> = allowed.iter().map(|a| &a.id).collect();
    let apps = apps::list_installed_apps();
    let options: Vec<_> = apps.iter().take(80).map(|a| &a.name).collect();
    let schema = json!({"type":"object","properties":{"name":{"type":"string"},"steps":{"type":"array","maxItems":8,"items":{"type":"object","properties":{"action":{"enum":names},"value":{"type":"string"}},"required":["action","value"]}}},"required":["name","steps"]});
    let prompt = format!(
        "Составь короткую команду. Верни JSON с name и steps. Каждый шаг содержит action из {names:?} и строку value. Для launch выбери имя из {options:?}. Для url дай адрес HTTP, для wait секунды, для поиска и уведомления текст, иначе пустую строку. Рабочий режим может открывать браузер и терминал."
    );
    let data = request(base, prompt, text, schema).await?;
    let invalid = "Не удалось проверить черновик. Уточните запрос.";
    let name = data["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or(invalid)?;
    let mut steps = vec![];
    for step in data["steps"]
        .as_array()
        .filter(|v| (1..=8).contains(&v.len()))
        .ok_or(invalid)?
    {
        let a = allowed
            .iter()
            .find(|a| a.id == step["action"])
            .ok_or(invalid)?;
        let mut fields = Values::new();
        if let Some(f) = a.fields.first() {
            let mut value = step["value"].as_str().ok_or(invalid)?.to_string();
            if a.id == "launch" {
                let app = apps
                    .iter()
                    .take(80)
                    .find(|app| app.name == value)
                    .ok_or("Приложение не найдено.")?;
                value = app.desktop_file.display().to_string()
            }
            check_value(f, &value)?;
            fields.insert(f.name.clone(), value);
        }
        steps.push(json!({"action":a.id,"fields":fields}))
    }
    Ok(json!({"name":name,"steps":steps}))
}

pub async fn suggest(book: &Book, base: &str, id: &str, text: &str) -> Result<Values> {
    let c = book.get(id)?;
    let mut properties = Map::new();
    let mut candidates = Map::new();
    for f in &c.inputs {
        let options: Vec<_> = match f.kind.as_str() {
            "app" => apps::list_installed_apps()
                .into_iter()
                .take(80)
                .map(|a| a.name)
                .collect(),
            "project" => book.projects.keys().cloned().collect(),
            "choice" => f.choices.clone(),
            "bool" => vec!["true".into(), "false".into()],
            "file" | "path" | "dir" => continue,
            _ => vec![],
        };
        if !options.is_empty() {
            properties.insert(&f.name, json!({"enum":options}));
            candidates.insert(&f.name, options);
        } else {
            properties.insert(&f.name, json!({"type":"string"}));
        }
    }
    let schema = json!({"type":"object","properties":properties,"additionalProperties":false});
    let prompt = format!(
        "Извлеки только явно названные параметры команды {:?}. Верни JSON со строковыми значениями по схеме {schema}. Выбери наиболее близкий из предложенных вариантов. Пропускай отсутствующие поля.",
        c.phrases
    );
    let values: Values = serde_json::from_value(request(base, prompt, text, schema).await?)
        .map_err(|_| "Не удалось разобрать параметры.")?;
    for (name, v) in &values {
        let f = c
            .inputs
            .iter()
            .find(|f| &f.name == name)
            .ok_or("Неизвестный параметр.")?;
        if !properties.contains_key(name)
            || candidates
                .get(name)
                .is_some_and(|options| !options.contains(v))
        {
            return Err("Проверьте предложенные значения.".into());
        }
        check_value(f, v)?;
    }
    Ok(values)
}
