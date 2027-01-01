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

fn file_step(dir: &Path, name: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut fields = fields.as_object().unwrap().clone();
    fields.insert("dir".into(), json!(literal(dir.to_str().unwrap())));
    fields.insert("name".into(), json!(literal(name)));
    fields.into()
}

fn block_state(engine: &Engine, block: u32) -> serde_json::Value {
    serde_json::to_value(engine.journal()).unwrap()["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|state| state["block"] == block)
        .cloned()
        .unwrap_or_default()
}

async fn wait_for(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !condition() {
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("execution did not reach expected state");
}

#[test]
fn saves_independent_command_when_another_edit_is_invalid() {
    let root = crate::tests::scratch_dir();
    let path = root.join("scenarios.json");
    let mut book = example(&[("wait", json!({"seconds":literal("1")}))]);
    save(&path, &book).unwrap();
    let mut good = book.commands[0].clone();
    good.id = "good".into();
    good.name = "Сохранённая новая команда".into();
    book.commands[0].name.clear();
    book.commands.push(good.clone());
    book.projects.insert("relative".into(), "invalid".into());

    let report = save_partial(&path, &book).unwrap();
    assert!(report.errors.contains_key("a"));
    assert!(report.errors.contains_key("project:relative"));
    let loaded = load(&path).unwrap();
    assert_eq!(loaded.commands[0].name, "Проверка");
    assert_eq!(loaded.commands[1], good);
    assert!(loaded.projects.is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn saves_related_updates_together_beside_invalid_command() {
    let root = crate::tests::scratch_dir();
    let path = root.join("scenarios.json");
    let mut book = example(&[("call", json!({}))]);
    book.commands[0].blocks[1].command = "sub".into();
    let mut caller = book.commands[0].clone();
    caller.id = "b".into();
    let mut sub = example(&[("wait", json!({"seconds":literal("1")}))])
        .commands
        .remove(0);
    sub.id = "sub".into();
    book.commands.extend([caller, sub]);
    save(&path, &book).unwrap();
    book.commands[2].inputs.push(field("VALUE", "text"));
    for c in &mut book.commands[..2] {
        c.blocks[1]
            .fields
            .insert("VALUE".into(), literal("changed"));
    }
    let mut invalid = book.commands[0].clone();
    invalid.id = "invalid".into();
    invalid.blocks.clear();
    book.commands.push(invalid);
    let report = save_partial(&path, &book).unwrap();
    assert_eq!(report.errors.keys().collect::<Vec<_>>(), ["invalid"]);
    assert_eq!(load(&path).unwrap().commands, book.commands[..3]);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn copies_modes_and_relative_and_dangling_links() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = crate::tests::scratch_dir();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(source.join("program"), "echo ok").unwrap();
    fs::set_permissions(source.join("program"), fs::Permissions::from_mode(0o751)).unwrap();
    symlink("source", root.join("alias")).unwrap();
    symlink("program", source.join("link")).unwrap();
    symlink("missing", source.join("dangling")).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o550)).unwrap();
    let book = example(&[
        (
            "copy",
            file_step(
                &root,
                "copy",
                json!({"path":literal(source.to_str().unwrap())}),
            ),
        ),
        (
            "copy",
            file_step(
                &root,
                "standalone",
                json!({"path":literal(source.join("dangling").to_str().unwrap())}),
            ),
        ),
        (
            "copy",
            file_step(
                &root,
                "alias-copy",
                json!({"path":literal(root.join("alias").to_str().unwrap())}),
            ),
        ),
    ]);
    let engine = Engine::default();
    let reply = run(&engine, &book, "проверка").await;
    assert!(reply.starts_with("Выполнено"), "{reply}");
    let copy = root.join("copy");
    assert_eq!(
        fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
        0o550
    );
    assert_eq!(
        fs::metadata(copy.join("program"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o751
    );
    assert_eq!(
        fs::read_link(copy.join("link")).unwrap(),
        Path::new("program")
    );
    assert_eq!(
        fs::read_link(copy.join("dangling")).unwrap(),
        Path::new("missing")
    );
    assert_eq!(
        fs::read_link(root.join("standalone")).unwrap(),
        Path::new("missing")
    );
    assert_eq!(
        fs::read_link(root.join("alias-copy")).unwrap(),
        Path::new("source")
    );
    for dir in [source, copy] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o750)).unwrap();
    }
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn stopping_large_directory_copy_joins_worker_and_removes_staging() {
    let root = crate::tests::scratch_dir();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    let large = source.join("large");
    fs::File::create(&large)
        .unwrap()
        .set_len(512 * 1024 * 1024)
        .unwrap();
    let book = example(&[(
        "copy",
        file_step(
            &root,
            "copy",
            json!({"path":literal(source.to_str().unwrap())}),
        ),
    )]);
    let stages = || {
        fs::read_dir(&root)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".zoky-stage-"))
            .count()
    };
    let engine = Engine::default();
    let other = engine.clone();
    let run = tokio::spawn(async move { run(&other, &book, "проверка").await });
    wait_for(|| stages() != 0).await;
    assert!(!root.join("copy").exists());
    engine.stop_and_wait().await;
    assert!(run.await.unwrap().starts_with("Остановлено"));
    assert_eq!(stages(), 0);
    assert!(!root.join("copy").exists());
    assert_eq!(fs::metadata(large).unwrap().len(), 512 * 1024 * 1024);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rolls_back_file_actions_in_reverse_on_unhandled_error() {
    let root = crate::tests::scratch_dir();
    let original = root.join("original");
    fs::write(&original, b"preserve").unwrap();
    let book = example(&[
        ("mkdir", file_step(&root, "new", json!({}))),
        (
            "write",
            file_step(
                &root.join("new"),
                "file",
                json!({"text":literal("created")}),
            ),
        ),
        (
            "move",
            file_step(
                &root,
                "moved",
                json!({"path":literal(original.to_str().unwrap())}),
            ),
        ),
        (
            "copy",
            file_step(
                &root,
                "copied",
                json!({"path":literal(root.join("moved").to_str().unwrap())}),
            ),
        ),
        ("program", json!({"exe":literal("/bin/false")})),
    ]);
    let engine = Engine::default();
    let reply = run(&engine, &book, "проверка").await;
    assert!(reply.contains("кодом 1"), "{reply}");
    assert_eq!(fs::read(&original).unwrap(), b"preserve");
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rollback_does_not_remove_external_changes_or_replace_original_path() {
    let root = crate::tests::scratch_dir();
    let original = root.join("original");
    fs::write(&original, b"original").unwrap();
    let book = example(&[
        (
            "move",
            file_step(
                &root,
                "moved",
                json!({"path":literal(original.to_str().unwrap())}),
            ),
        ),
        (
            "write",
            file_step(&root, "created", json!({"text":literal("scenario")})),
        ),
        ("ask", json!({"prompt":literal("Продолжить?")})),
        ("program", json!({"exe":literal("/bin/false")})),
    ]);
    let engine = Engine::default();
    assert_eq!(run(&engine, &book, "проверка").await, "Продолжить?");
    fs::write(root.join("created"), b"external").unwrap();
    fs::write(&original, b"replacement").unwrap();
    assert!(
        engine
            .resume("да")
            .await
            .unwrap()
            .unwrap()
            .starts_with("Ошибка")
    );
    assert_eq!(fs::read(&original).unwrap(), b"replacement");
    assert_eq!(fs::read(root.join("moved")).unwrap(), b"original");
    assert_eq!(fs::read(root.join("created")).unwrap(), b"external");
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn validates_duration_and_executable_permissions_before_actions() {
    use std::os::unix::fs::PermissionsExt;
    let root = crate::tests::scratch_dir();
    let script = root.join("script");
    fs::write(&script, b"printf ok").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o600)).unwrap();
    let engine = Engine::default();
    let book = example(&[("program", json!({"exe":literal(script.to_str().unwrap())}))]);
    assert!(
        run(&engine, &book, "проверка")
            .await
            .contains("Нет доступа")
    );
    let book = example(&[("script", json!({"exe":literal(script.to_str().unwrap())}))]);
    assert!(
        run(&engine, &book, "проверка")
            .await
            .contains("stdout = ok")
    );
    let book = example(&[("wait", json!({"seconds":literal("-1")}))]);
    assert!(run(&engine, &book, "проверка").await.contains("86400"));
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn parallel_timers_can_cancel_one_block_and_still_join_surviving_branch() {
    let mut book = example(&[
        ("wait", json!({"seconds":literal("60")})),
        ("wait", json!({"seconds":literal("0.3")})),
        (
            "format",
            json!({"text":literal("joined {}"),"value":literal("ok")}),
        ),
    ]);
    let command = &mut book.commands[0];
    command.connections[1].from = 0;
    command.connections.push(Edge {
        from: 1,
        to: 3,
        when: String::new(),
    });
    let engine = Engine::default();
    let other = engine.clone();
    let run = tokio::spawn(async move { run(&other, &book, "проверка").await });
    wait_for(|| {
        block_state(&engine, 1)["state"] == "running"
            && block_state(&engine, 2)["state"] == "running"
    })
    .await;
    assert!(block_state(&engine, 3).is_null());
    let task = block_state(&engine, 1)["task"].as_u64().unwrap();
    engine.stop_block(task).await.unwrap();
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap();
    assert!(reply.contains("joined ok"), "{reply}");
    assert_eq!(block_state(&engine, 1)["state"], "cancelled");
    assert_eq!(block_state(&engine, 2)["state"], "done");
    assert_eq!(block_state(&engine, 3)["state"], "done");
}

#[tokio::test]
async fn debug_steps_and_continues_to_breakpoint_then_stops() {
    let book = example(&[
        ("wait", json!({"seconds":literal("0.01")})),
        ("wait", json!({"seconds":literal("0.01")})),
        ("wait", json!({"seconds":literal("0.01")})),
    ]);
    let engine = Engine::default();
    let other = engine.clone();
    let task = tokio::spawn(async move {
        let hits = book.matches("проверка").unwrap();
        other
            .start_with_debug(
                book,
                hits,
                Settings::default(),
                Some(vec![
                    serde_json::from_value(json!({"command":"a","block":3})).unwrap(),
                ]),
            )
            .await
            .unwrap()
    });
    wait_for(|| block_state(&engine, 1)["state"] == "paused").await;
    engine.debug("step").unwrap();
    wait_for(|| block_state(&engine, 2)["state"] == "paused").await;
    assert_eq!(block_state(&engine, 1)["state"], "done");
    engine.debug("continue").unwrap();
    wait_for(|| block_state(&engine, 3)["state"] == "paused").await;
    assert_eq!(block_state(&engine, 2)["state"], "done");
    engine.stop_and_wait().await;
    assert_eq!(task.await.unwrap(), "Остановлено");
    assert_eq!(block_state(&engine, 3)["state"], "cancelled");
}

#[tokio::test]
async fn history_survives_reload_without_inputs_outputs_or_raw_errors() {
    let root = crate::tests::scratch_dir();
    let path = root.join("scenarios.json");
    let engine = Engine::with_history(&path);
    let secret = "PRIVATE_PAYLOAD_78d092";
    let success = example(&[
        ("program", json!({"exe":literal("/bin/true")})),
        (
            "format",
            json!({"text":literal("{}"), "value":literal(secret)}),
        ),
    ]);
    assert!(run(&engine, &success, "проверка").await.contains(secret));
    let failure = example(&[("read", json!({"path":literal(&format!("/{secret}"))}))]);
    assert!(run(&engine, &failure, "проверка").await.contains(secret));
    let interrupted = history::Entry::start(&root.join("command-history")).unwrap();
    drop(interrupted);
    let reopened = Engine::with_history(&path).history().await.unwrap();
    assert_eq!(
        reopened
            .iter()
            .map(|r| r.status.as_str())
            .collect::<Vec<_>>(),
        ["interrupted", "error", "done"]
    );
    assert!(!serde_json::to_string(&reopened).unwrap().contains(secret));
    assert_eq!(reopened[2].blocks[0].results["code"], "0");
    assert_eq!(reopened[2].blocks[1].outputs, ["text"]);
    assert!(reopened[2].blocks[1].results.is_empty());
    for entry in fs::read_dir(root.join("command-history"))
        .unwrap()
        .flatten()
    {
        assert!(!fs::read_to_string(entry.path()).unwrap().contains(secret));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn stale_save_keeps_concurrent_edits_to_other_commands() {
    let dir = crate::tests::scratch_dir();
    let path = dir.join("scenarios.json");
    let mut baseline = example(&[("wait", json!({"seconds":literal("1")}))]);
    let mut second = baseline.commands[0].clone();
    second.id = "b".into();
    baseline.commands.push(second);
    save(&path, &baseline).unwrap();
    let mut disk = baseline.clone();
    disk.commands[0].name = "На диске".into();
    save(&path, &disk).unwrap();
    let mut edited = baseline.clone();
    edited.commands[1].name = "Локальная правка".into();
    let report = save_against(&path, &edited, Some(&baseline)).unwrap();
    assert!(report.errors.is_empty());
    assert_eq!(report.book.commands[0].name, "На диске");
    assert_eq!(report.book.commands[1].name, "Локальная правка");

    edited.commands[0].name = "Конфликт".into();
    let report = save_against(&path, &edited, Some(&baseline)).unwrap();
    assert!(report.errors.contains_key("a"));
    assert_eq!(load(&path).unwrap().commands[0].name, "На диске");
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn preflight_reports_invalid_later_timer_before_filesystem_side_effect() {
    let root = crate::tests::scratch_dir();
    let book = example(&[
        ("mkdir", file_step(&root, "not-created", json!({}))),
        ("wait", json!({"seconds":literal("90000")})),
    ]);
    let engine = Engine::default();
    assert!(run(&engine, &book, "проверка").await.starts_with("Ошибка"));
    assert!(block_state(&engine, 1).is_null());
    assert_eq!(block_state(&engine, 2)["state"], "error");
    assert!(!root.join("not-created").exists());
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn rolls_back_copy_of_read_only_directory_without_following_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let root = crate::tests::scratch_dir();
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    fs::write(root.join("outside"), "unchanged").unwrap();
    symlink("../outside", source.join("link")).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o550)).unwrap();
    let book = example(&[
        (
            "copy",
            file_step(
                &root,
                "copy",
                json!({"path":literal(source.to_str().unwrap())}),
            ),
        ),
        ("program", json!({"exe":literal("/bin/false")})),
    ]);
    let engine = Engine::default();
    assert!(run(&engine, &book, "проверка").await.contains("кодом 1"));
    assert!(!root.join("copy").exists());
    assert_eq!(
        fs::read_to_string(root.join("outside")).unwrap(),
        "unchanged"
    );
    assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
    fs::set_permissions(source, fs::Permissions::from_mode(0o750)).unwrap();
    fs::remove_dir_all(root).unwrap();
}
