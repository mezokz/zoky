# ZoKy

ZoKy («Зоки») — локальный AI-ассистент для Linux на Rust и Tauri.

## Стек

- Rust, `tokio`
- Tauri 2, интерфейс на HTML, CSS и JS без фреймворков и сборщиков
- Локальная LLM через `llama-server` (OpenAI-совместимый протокол)

## Требования

Системные пакеты Arch Linux (устанавливаются вручную):

```bash
sudo pacman -S base-devel webkit2gtk-4.1
```

Инструменты разработки:

```bash
rustup default stable
cargo install tauri-cli --version "^2" --locked
```

Для локальной модели нужен `llama-server` из `llama.cpp` в `PATH` (для GPU —
сборка с Vulkan или CUDA).

## Запуск

```bash
cargo tauri dev
```

Приложение само запускает и останавливает `llama-server`; вручную его запускать
не нужно. При первом запуске загрузка модели на GPU занимает несколько секунд.

## Модель

1. Установите `llama.cpp` так, чтобы `llama-server` был в `PATH`. На стартовом
   экране приложения есть кнопка «Проверить снова».
2. Запустите приложение и нажмите «Выбрать файл модели» — откроется системный
   выбор файла. Подойдёт любая GGUF-модель; скачать её можно, например, с
   `huggingface.co/models?library=gguf`.
3. После выбора файла модель запустится автоматически. Слои GPU (`0` — только
   CPU) и размер контекста можно изменить в «Настройках».

Настройки хранятся в `~/.config/zoky/settings.toml`. Приложение работает только
с локальной моделью.

## Проверка

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Лицензия

Не выбрана.
