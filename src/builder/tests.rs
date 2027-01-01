use super::*;
use serde_json::json;
use zoky_app::config::Settings;

fn example(steps: &[(&str, serde_json::Value)]) -> Book {
    let mut blocks = vec![json!({"id":0,"x":0,"y":0,"text":"","action":"trigger"})];
    let mut edges = vec![];
    for (n, (action, fields)) in steps.iter().enumerate() {
        blocks.push(json!({"id":n+1,"x":0,"y":n+1,"text":"","action":action,"fields":fields}));
        edges.push(json!({"from":n,"to":n+1}))
    }
    serde_json::from_value(json!({"version":1,"projects":{},"commands":[{
 "id":"a","name":"Проверка","root":0,"phrases":["проверка"],"inputs":[],"outputs":{},"blocks":blocks,"connections":edges
 }]})).unwrap()
}
fn input(key: &str) -> Source {
    Source {
        source: "input".into(),
        value: key.into(),
    }
}
fn output(key: &str) -> Source {
    Source {
        source: "output".into(),
        value: key.into(),
    }
}
fn field(name: &str, kind: &str) -> Field {
    Field {
        name: name.into(),
        kind: kind.into(),
        label: name.into(),
        ..Default::default()
    }
}
async fn run(engine: &Engine, book: &Book, text: &str) -> String {
    let mut settings = Settings::default();
    settings.local.disabled = true;
    engine
        .start(book.clone(), book.matches(text).unwrap(), settings)
        .await
        .unwrap()
}
#[tokio::test]
async fn missing_inputs_and_explicit_invalid_parent_do_not_use_default() {
    let root = crate::tests::scratch_dir();
    let other = root.join("Архив");
    fs::create_dir(&other).unwrap();
    let mut book = example(&[("mkdir", json!({"dir":input("PARENT"),"name":input("NAME")}))]);
    let c = &mut book.commands[0];
    c.phrases = vec![
        "создай папку {NAME} [в {PARENT}]".into(),
        "сделай папку {NAME} [в {PARENT}]".into(),
    ];
    c.inputs = vec![
        field("NAME", "name"),
        Field {
            optional: true,
            default: root.display().to_string(),
            ..field("PARENT", "dir")
        },
    ];
    let engine = Engine::default();
    assert!(run(&engine, &book, "создай папку").await.contains("NAME"));
    engine.resume("Мой Проект").await.unwrap().unwrap();
    assert!(root.join("Мой Проект").is_dir());
    let text = format!("Сделай папку Копия в {}", other.display());
    assert!(run(&engine, &book, &text).await.starts_with("Выполнено"));
    assert!(other.join("Копия").is_dir());
    assert!(
        run(
            &engine,
            &book,
            "Создай папку Новый Тест в /не-существует-zoky"
        )
        .await
        .contains("Уточните")
    );
    assert!(!root.join("Новый Тест").exists());
    engine
        .resume(other.to_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(other.join("Новый Тест").is_dir());
    fs::remove_dir_all(root).unwrap()
}

#[tokio::test]
async fn process_arguments_are_literal_and_failure_stops_dependents() {
    let root = crate::tests::scratch_dir();
    let script = root.join("test.sh");
    fs::write(&script, "printf '%s|%s' \"$#\" \"$1\"").unwrap();
    let mut book = example(&[
        (
            "script",
            json!({"exe":literal(script.to_str().unwrap()),"arg":input("PROJECT")}),
        ),
        ("program", json!({"exe":literal("/bin/false")})),
        (
            "write",
            json!({"dir":literal(root.to_str().unwrap()),"name":literal("result"),"text":output("1.stdout")}),
        ),
    ]);
    book.commands[0].inputs = vec![field("PROJECT", "text")];
    book.commands[0].phrases = vec!["тест {PROJECT}".into()];
    let engine = Engine::default();
    let text = "тест Проект $HOME и пробелы";
    assert!(run(&engine, &book, text).await.contains("кодом 1"));
    assert!(!root.join("result").exists());
    book.commands[0].connections[2].when = "error".into();
    assert!(run(&engine, &book, text).await.starts_with("Выполнено"));
    assert_eq!(
        fs::read_to_string(root.join("result")).unwrap(),
        "1|Проект $HOME и пробелы"
    );
    fs::remove_dir_all(root).unwrap()
}

#[test]
fn rejects_cycles_wrong_types_and_outputs_missing_on_one_path() {
    let mut book = example(&[
        ("branch", json!({"condition":literal("true")})),
        ("time", json!({})),
        ("time", json!({})),
        ("notify", json!({"text":output("2.text")})),
    ]);
    let c = &mut book.commands[0];
    c.connections[1].when = "yes".into();
    c.connections[2] = Edge {
        from: 1,
        to: 3,
        when: "no".into(),
    };
    c.connections.push(Edge {
        from: 2,
        to: 4,
        when: String::new(),
    });
    assert!(book.validate().unwrap_err().contains("№4"));
    book.commands[0].blocks[4]
        .fields
        .insert("text".into(), literal("Готово"));
    book.validate().unwrap();
    book.commands[0].connections.push(Edge {
        from: 4,
        to: 1,
        when: String::new(),
    });
    assert!(book.validate().unwrap_err().contains("цикл"));
    let book = example(&[
        ("time", json!({})),
        ("branch", json!({"condition":output("1.text")})),
    ]);
    assert!(book.validate().is_err());
    let mut book = example(&[("call", json!({}))]);
    book.commands[0].blocks[1].command = "a".into();
    assert!(book.validate().unwrap_err().contains("Рекурсивный"));
}

#[test]
fn migration_preserves_original_and_unresolved_text() {
    let dir = crate::tests::scratch_dir();
    let path = dir.join("scenarios.json");
    let original = json!({"trigger_block_ids":[5],"names":{"5":"Работа"},"blocks":[
 {"id":5,"text":"Пора","x":11,"y":12},{"id":6,"text":"Открой терминал","x":2,"y":3},
 {"id":7,"text":"Удиви меня","x":16,"y":94}],"connections":[{"from":5,"to":6},{"from":6,"to":7}]})
    .to_string();
    fs::write(&path, &original).unwrap();
    let book = load(&path).unwrap();
    save(&path, &book).unwrap();
    let book = load(&path).unwrap();
    let c = &book.commands[0];
    assert_eq!(c.name, "Работа");
    assert_eq!(c.node(6).action, "terminal");
    assert_eq!(c.node(7).action, "unresolved");
    assert_eq!(c.node(7).text, "Удиви меня");
    assert_eq!(c.node(7).y, 94.0);
    assert_eq!(c.connections[1].from, 6);
    assert_eq!(book.matches("ПОРА!").unwrap().len(), 1);
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    fs::remove_dir_all(dir).unwrap()
}

#[tokio::test]
async fn calls_export_results_and_resume_only_the_waiting_step() {
    let mut book = example(&[
        ("call", json!({"VALUE":literal("один")})),
        ("ask", json!({"prompt":output("1.answer")})),
    ]);
    let mut sub = example(&[(
        "format",
        json!({"text":literal("Шаг {}"),"value":input("VALUE")}),
    )])
    .commands
    .remove(0);
    sub.id = "sub".into();
    sub.phrases.clear();
    sub.inputs.push(field("VALUE", "text"));
    sub.outputs.insert("answer".into(), "1.text".into());
    book.commands[0].blocks[1].command = "sub".into();
    book.commands.push(sub);
    let engine = Engine::default();
    assert_eq!(run(&engine, &book, "проверка").await, "Шаг один");
    assert!(
        engine
            .resume("ответ")
            .await
            .unwrap()
            .unwrap()
            .contains("ответ")
    );
}

#[tokio::test]
async fn stop_interrupts_wait() {
    let book = example(&[("wait", json!({"seconds":literal("60")}))]);
    let engine = Engine::default();
    let other = engine.clone();
    let running = tokio::spawn(async move { run(&other, &book, "проверка").await });
    tokio::task::yield_now().await;
    engine.stop(None);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap()
            .starts_with("Остановлено")
    );
}

#[tokio::test]
async fn local_http_ready_status_and_json_outputs() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            assert!(stream.read(&mut buf).await.unwrap() > 0);
            let body = r#"{"project":{"name":"My Project"}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let book = example(&[
        ("ready", json!({"url":literal(&url),"timeout":literal("2")})),
        ("http", json!({"url":output("1.url")})),
        (
            "extract",
            json!({"text":output("2.text"),"key":literal("/project/name")}),
        ),
    ]);
    let engine = Engine::default();
    let reply = run(&engine, &book, "проверка").await;
    assert!(reply.contains("My Project"), "{reply}");
    assert_eq!(engine.results()["a.2.status"], "200");
    server.await.unwrap();
}
#[tokio::test]
async fn failed_background_service_does_not_launch_dependents() {
    let book = example(&[
        (
            "program",
            json!({"exe":literal("/bin/false"),"background":literal("true")}),
        ),
        (
            "ready",
            json!({"url":literal("http://127.0.0.1:0"),"timeout":literal("2")}),
        ),
        ("time", json!({})),
    ]);
    let engine = Engine::default();
    let reply = run(&engine, &book, "проверка").await;
    assert!(reply.contains("кодом 1"), "{reply}");
    assert!(engine.results().contains_key("a.1.pid"));
    assert!(!engine.results().contains_key("a.3.text"));
}
#[tokio::test]
async fn resolves_duplicate_commands_and_takes_only_selected_branch() {
    let mut book = example(&[
        ("branch", json!({"condition":literal("false")})),
        (
            "format",
            json!({"text":literal("{}"),"value":literal("да")}),
        ),
        (
            "format",
            json!({"text":literal("{}"),"value":literal("нет")}),
        ),
    ]);
    let c = &mut book.commands[0];
    c.connections[1].when = "yes".into();
    c.connections[2] = Edge {
        from: 1,
        to: 3,
        when: "no".into(),
    };
    let mut other = c.clone();
    other.id = "b".into();
    other.name = "Другая".into();
    book.commands.push(other);
    let engine = Engine::default();
    let q = run(&engine, &book, "проверка").await;
    assert!(q.contains("Проверка") && q.contains("Другая"));
    let answer = engine.resume("2").await.unwrap().unwrap();
    assert!(answer.contains("нет"));
    assert!(!engine.results().contains_key("b.2.text"));
    assert_eq!(engine.results()["b.3.text"], "нет");
}

#[tokio::test]
async fn bounded_repeat_rejects_oversized_input_before_side_effects() {
    let mut book = example(&[("repeat", json!({"items":literal(&"A\n".repeat(51))}))]);
    let mut sub = example(&[(
        "format",
        json!({"text":literal("{}"),"value":input("ITEM")}),
    )])
    .commands
    .remove(0);
    sub.id = "sub".into();
    sub.phrases.clear();
    sub.inputs.push(field("ITEM", "text"));
    book.commands[0].blocks[1].command = "sub".into();
    book.commands.push(sub);
    let engine = Engine::default();
    assert!(run(&engine, &book, "проверка").await.contains("50"));
    assert!(engine.results().is_empty());
    book.commands[0].blocks[1]
        .fields
        .insert("items".into(), literal("A\nB"));
    assert!(
        run(&engine, &book, "проверка")
            .await
            .starts_with("Выполнено")
    );
    assert_eq!(engine.results()["sub.1.text"], "B");
}
