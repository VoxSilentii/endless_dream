# Endless Dream

Музыкальный плеер для Windows на Rust с пиксельным интерфейсом.

<img width="800" alt="Endless Dream" src="assets/mainwin.png" />

## Возможности

- MP3, FLAC, WAV, OGG, AAC, M4A.
- Несколько плейлистов: создание, переключение, переименование, удаление.
- Английский (по умолчанию) и русский интерфейс; язык выбирается в настройках.
- Системный трей: Play/Pause, следующий и предыдущий трек, компактная панель.
- Рекурсивное сканирование папок, теги, обложки, ReplayGain.
- Пиксельная сцена, масштаб интерфейса 0.8–2.0 (Ctrl + колесо).
- Горячие клавиши: Space, Ctrl + стрелки, Delete.
- Сохранение плейлистов, громкости, языка, масштаба и настроек трея.

## Запуск

Скачайте `endless_dream.exe` из раздела [Releases](https://github.com/VoxSilentii/endless_dream/releases) и запустите. Rust не требуется.

## Сборка из исходников

Требуется Rust (edition 2024) и Windows 10/11.

```bash
git clone https://github.com/VoxSilentii/endless_dream.git
cd endless_dream
cargo run --release
```

Проверка:

```bash
cargo fmt --check
cargo check --all-targets
cargo test
```
