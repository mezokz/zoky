use super::*;

#[derive(Clone, Serialize)]
pub struct Action {
    pub id: String,
    pub title: String,
    pub fields: Vec<Field>,
    pub outputs: Vec<Field>,
    pub requires: String,
    pub unavailable: String,
}

pub fn catalog() -> Vec<Action> {
    let mut items = vec![];
    let mut add = |id: &str, title: &str, fields: &str, outputs: &str, requires: &str| {
        let parse = |s: &str| {
            s.split('|')
                .filter(|v| !v.is_empty())
                .map(|v| {
                    let mut p = v.splitn(3, ':');
                    let name = p.next().unwrap();
                    let kind = p.next().unwrap();
                    Field {
                        name: name.into(),
                        kind: kind.trim_end_matches('?').into(),
                        label: p.next().unwrap().into(),
                        optional: kind.ends_with('?'),
                        ..Default::default()
                    }
                })
                .collect()
        };
        let unavailable = match requires {
            "extension" if desktop::find_executable("zoky-browser-bridge").is_none() => {
                "Нужны расширение браузера и программа связи zoky-browser-bridge.".into()
            }
            "extension" => String::new(),
            "X11" if std::env::var("XDG_SESSION_TYPE").as_deref() != Ok("x11") => {
                "Нужен сеанс X11 с поддержкой управления окнами.".into()
            }
            "X11" => {
                if desktop::find_executable(if id == "keys" { "xdotool" } else { "wmctrl" })
                    .is_none()
                {
                    format!(
                        "Установите {}.",
                        if id == "keys" { "xdotool" } else { "wmctrl" }
                    )
                } else {
                    String::new()
                }
            }
            "" | "Сеть" | "Интернет" | "Локальный сервис" => {
                String::new()
            }
            tool if desktop::find_executable(tool).is_none() => format!("Установите {tool}."),
            _ => String::new(),
        };
        items.push(Action {
            id: id.into(),
            title: title.into(),
            fields: parse(fields),
            outputs: parse(outputs),
            requires: if requires == "extension" {
                "Расширение браузера"
            } else {
                requires
            }
            .into(),
            unavailable,
        });
    };
    let app = "app:app:Приложение";
    let text = "text:text:Текст";
    let list = "items:list:Список";
    let url = "url:url:Адрес";
    let path = "path:path:Путь";
    let yes = "yes:bool:Да";
    let target = "dir:dir:Родительская папка|name:name:Новое имя";
    let player = "player:text?:Плеер";
    add("launch", "Запустить приложение", app, "", "");
    add(
        "editor",
        "Открыть в приложении",
        "app:app:Приложение|path:path:Документ или проект",
        "",
        "gio",
    );
    add("running", "Приложение запущено?", app, "yes:bool:Приложение запущено?", "");
    add("close", "Запросить закрытие приложения", app, "", "");
    add("browser", "Открыть браузер", "", "", "");
    add("terminal", "Открыть терминал", "", "", "");
    for (id, title) in [("url", "Открыть страницу"), ("video", "Открыть видео")]
    {
        add(id, title, url, "", "Сеть")
    }
    add("pages", "Открыть страницы", list, "", "Сеть");
    add("search", "Поиск в интернете", text, "", "Интернет");
    add("youtube", "Найти видео", text, "", "Интернет");
    add(
        "tab",
        "Найти вкладку",
        "text:text:Строка поиска",
        "tab:text:Идентификатор вкладки",
        "extension",
    );
    add(
        "activate_tab",
        "Активировать вкладку",
        "tab:text:Вкладка",
        "",
        "extension",
    );
    add(
        "selection",
        "Прочитать выделение",
        "tab:text:Вкладка",
        text,
        "extension",
    );
    add(
        "navigate",
        "Перейти на страницу",
        "tab:text:Вкладка|url:url:Адрес",
        "",
        "extension",
    );
    add(
        "element",
        "Дождаться элемента",
        "tab:text:Вкладка|selector:text:Селектор|timeout:number:Таймаут, с",
        "",
        "extension",
    );
    add(
        "fill",
        "Заполнить форму",
        "tab:text:Вкладка|selector:text:Селектор|text:text:Текст",
        "",
        "extension",
    );
    for (id, title) in [
        ("program", "Запустить программу"),
        ("script", "Запустить скрипт"),
    ] {
        add(
            id,
            title,
            "exe:file:Исполняемый файл|args:list?:Аргументы|arg:text?:Дополнительный аргумент|dir:dir?:Рабочая папка|background:bool?:В фоне|timeout:number?:Таймаут, с",
            "code:number:Код выхода|stdout:text:Вывод|stderr:text:Ошибки|pid:number:Номер процесса",
            "",
        )
    }
    add(
        "ready",
        "Дождаться сервиса",
        "url:url:Адрес|timeout:number:Таймаут, с",
        url,
        "Локальный сервис",
    );
    add(
        "mkdir",
        "Создать папку",
        target,
        "path:dir:Путь к папке",
        "",
    );
    add("open", "Открыть файл или папку", path, "", "xdg-open");
    add(
        "find",
        "Найти файлы и папки",
        "dir:dir:Где искать|text:text?:Часть имени",
        list,
        "",
    );
    add(
        "write",
        "Создать файл",
        "dir:dir:Папка|name:name:Имя файла|text:text?:Содержимое",
        "path:file:Путь к файлу",
        "",
    );
    add("read", "Прочитать файл", "path:file:Файл", text, "");
    for (id, title) in [
        ("copy", "Копировать"),
        ("move", "Переместить или переименовать"),
    ] {
        add(
            id,
            title,
            "path:path:Источник|dir:dir:Куда|name:name:Новое имя",
            path,
            "",
        )
    }
    add("trash", "Переместить в корзину", path, "", "gio");
    add(
        "volume",
        "Изменить громкость",
        "level:text:Проценты, например 40 или +5",
        "",
        "pactl",
    );
    add("device", "Выбрать аудиовыход", "", "", "pactl");
    for (id, title) in [
        ("play", "Воспроизвести"),
        ("pause", "Пауза"),
        ("previous", "Предыдущий трек"),
        ("next", "Следующий трек"),
    ] {
        add(id, title, player, "", "playerctl")
    }
    add(
        "seek",
        "Перемотать",
        "seconds:number:Сдвиг, с|player:text?:Плеер",
        "",
        "playerctl",
    );
    add("time", "Текущее время", "", text, "date");
    add("battery", "Заряд батареи", "", "level:number:Заряд, %", "");
    add("network", "Состояние сети", "", text, "nmcli");
    add("notify", "Показать уведомление", text, "", "notify-send");
    add(
        "brightness",
        "Яркость",
        "level:number:Проценты",
        "",
        "brightnessctl",
    );
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    add(
        "paste",
        "Прочитать буфер обмена",
        "",
        text,
        if wayland { "wl-paste" } else { "xclip" },
    );
    add(
        "clipboard",
        "Скопировать в буфер",
        text,
        "",
        if wayland { "wl-copy" } else { "xclip" },
    );
    add("lock", "Заблокировать экран", "", "", "loginctl");
    add(
        "activate",
        "Активировать окно",
        "window:text:Идентификатор окна",
        "",
        "X11",
    );
    add(
        "place",
        "Разместить окно",
        "window:text:Идентификатор окна|geometry:text:x,y,ширина,высота",
        "",
        "X11",
    );
    add(
        "workspace",
        "Перенести окно",
        "window:text:Идентификатор окна|index:number:Номер рабочего стола",
        "",
        "X11",
    );
    add(
        "keys",
        "Нажать клавиши",
        "window:text:Идентификатор окна|keys:text:Сочетание клавиш",
        "",
        "X11",
    );
    add(
        "http",
        "HTTP-запрос GET",
        url,
        "status:number:Статус|text:text:Данные",
        "Сеть",
    );
    add(
        "extract",
        "Извлечь поле JSON",
        "text:text:Данные|key:text:Путь JSON Pointer, например /name",
        text,
        "",
    );
    add(
        "format",
        "Форматировать текст",
        "text:text:Шаблон с {}|value:text:Подстановка",
        text,
        "",
    );
    add(
        "filter",
        "Фильтровать список",
        "items:list:Список|text:text:Содержит",
        list,
        "",
    );
    add(
        "ask",
        "Запросить ввод",
        "prompt:text:Вопрос|items:list?:Варианты",
        text,
        "",
    );
    add("wait", "Подождать", "seconds:number:Секунды", "", "");
    add(
        "timer",
        "Таймер",
        "seconds:number:Секунды|text:text:Уведомление",
        "",
        "notify-send",
    );
    add(
        "equals",
        "Сравнить текст",
        "text:text:Текст|value:text:Значение",
        yes,
        "",
    );
    add("branch", "Условие", "condition:bool:Условие", "", "");
    add("call", "Вызвать команду", "", "", "");
    add(
        "repeat",
        "Для каждого элемента",
        "items:list:Список (до 50)",
        "",
        "",
    );
    items
}
