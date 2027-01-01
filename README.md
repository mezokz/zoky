# ZoKy

ZoKy — конструктор команд для Linux. Настройте свою фразу, соберите действия из блоков и запускайте команду голосом, текстом или кнопкой.

Для команд языковая модель не требуется. Голос использует отдельную модель распознавания речи. Локальный ИИ можно подключить для чата, перевода, кратких пересказов, подсказок и создания черновиков.

[Как собрать первую команду и настроить интеграции](COMMANDS.md)

Написано на Rust с интерфейсом на Tauri 2. Исходный код интерфейса лежит в
`ui/`, Rust-код — в `src/`.

## Что понадобится

- Linux (Arch Linux, CachyOS, Debian, Ubuntu и похожие);
- установленный Rust;
- системные библиотеки для GTK/WebKit;
- интернет для загрузки компонентов и работы с внешними сайтами.

## Установка по шагам

### Шаг 1. Установить системные библиотеки

**Arch Linux / CachyOS:**

```bash
sudo pacman -S --needed base-devel pkgconf gtk3 webkit2gtk-4.1 librsvg openssl \
  curl wget file appmenu-gtk-module
```

**Debian / Ubuntu:**

```bash
sudo apt update
sudo apt install -y build-essential pkg-config libgtk-3-dev \
  libwebkit2gtk-4.1-dev libssl-dev libxdo-dev \
  libayatana-appindicator3-dev librsvg2-dev curl wget file
```

### Шаг 2. Установить Rust

Если команды `cargo` ещё нет:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Во время установки выберите вариант `1` (стандартная установка). Затем
подключите Rust к текущему терминалу:

```bash
source "$HOME/.cargo/env"
```

Проверка (должны вывестись версии):

```bash
rustc --version
cargo --version
```

Нужен Rust 1.85 или новее. Если версия старше — обновите:

```bash
rustup update stable
```

### Шаг 4. Установить приложение

```bash
cd ~
git clone https://github.com/mezokz/zoky
cd zoky
./install.sh
```

Запускайте скрипт от обычного пользователя, **без** `sudo`.

Что делает `install.sh`:

1. собирает release-бинарник командой `cargo build --release --bin zoky`;
2. копирует его в `~/.local/bin/zoky`;
3. копирует иконку в
   `~/.local/share/icons/hicolor/512x512/apps/zoky.png`;
4. создаёт ярлык `~/.local/share/applications/zoky.desktop`;
5. обновляет кэш ярлыков, если в системе есть нужные утилиты.

После этого ZoKy появляется в меню приложений. Запуск из терминала:

```bash
~/.local/bin/zoky
```

Если команда `zoky` не найдена, добавьте `~/.local/bin` в `PATH`:

```bash
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.bashrc
source ~/.bashrc
```

Приложение также само создаёт `.desktop` и иконку при первом запуске, если их
нет. `install.sh` делает это заранее и кладёт бинарник в стабильное место.

## Первый запуск

1. Запустите ZoKy из меню или терминала.
2. Нажмите «Открыть команды» и выберите пример «Создай папку».
3. Проверьте блоки, сохраните и напишите в чате «Создай папку Мои заметки».

### Если нужен чат с ИИ

1. На экране установки выберите «Установить модель».
2. Дождитесь загрузки.
   - модель — в `~/zoky/models/default-zoky-model.gguf`
     (QVikhr-3-1.7B-Instruction, Q8_0, около 1.8 ГБ);
   - `llama-server` — в `~/zoky/runtime/llama-server`.
3. После запуска можно общаться в чате.

Уже готовая модель или свой `.gguf` выбираются в «Настройках».

### Если модель не запускается

- Для процессора без видеокарты: в «Настройках» поставьте «Слои на GPU» = `0`.
- Для видеокарты нужна Vulkan/CUDA-сборка `llama-server`.
- Можно указать свой `llama-server`:

```bash
ZOKY_LLAMA_SERVER=/путь/к/llama-server ~/.local/bin/zoky
```

## Где что хранится

| Что | Путь |
| --- | --- |
| Настройки | `~/.config/zoky/settings.toml` |
| Модели | `~/zoky/models/` |
| `llama-server` | `~/zoky/runtime/llama-server` |
| Бинарник после `install.sh` | `~/.local/bin/zoky` |
| Ярлык | `~/.local/share/applications/zoky.desktop` |
| Иконка | `~/.local/share/icons/hicolor/512x512/apps/zoky.png` |

## Удаление

```bash
rm -f ~/.local/bin/zoky
rm -f ~/.local/share/applications/zoky.desktop
rm -f ~/.local/share/icons/hicolor/512x512/apps/zoky.png
rm -rf ~/.config/zoky ~/zoky
```

Последняя команда удаляет настройки, модели и `llama-server`. Файлы в папке
проекта (исходники) при этом остаются.

## Лицензия

GPL-3.0. Оригинальный автор — mezokz, репозиторий:
<https://github.com/mezokz/zoky>.

Подробности в файлах `LICENSE` и `NOTICE`.
