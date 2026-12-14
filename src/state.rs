//! Сохранение/восстановление состояния плеера между запусками.
//!
//! Храним МИНИМУМ: пути к трекам (не сами `Track` — теги/обложка зависят
//! от файла на диске, который мог измениться или пропасть), громкость,
//! флаг «сворачивать в трей» и масштаб интерфейса.
//!
//! Путь к файлу состояния:
//!   - Windows: %APPDATA%\EndlessDream\state.json
//!   - Linux:   $XDG_CONFIG_HOME/endless_dream/state.json
//!              (обычно ~/.config/endless_dream/state.json)
//!   - macOS:   ~/Library/Application Support/endless_dream/state.json
//!
//! При первом запуске после переименования плеера состояние читается из
//! старого каталога (RustMusicPlayer / rust_music_player), чтобы не
//! потерять плейлист. Дальше оно сохраняется уже по новому пути.
//!
//! Намеренно взят `directories::BaseDirs`, а НЕ `ProjectDirs`: по докам
//! directories 6.0.0 `ProjectDirs::config_dir()` на Windows добавляет ещё
//! один вложенный подкаталог `\config`, а на Linux/macOS — нет. Такая
//! асимметрия даёт неожиданный лишний уровень вложенности именно на
//! Windows. `BaseDirs::config_dir()` отдаёт голый конфиг-каталог, и мы
//! сами одним `.join()` приписываем имя папки приложения.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::i18n::tr;
use crate::library::{self, Track};

/// Имя, которым старые версии называли единственный плейлист. При загрузке
/// заменяется на автоимя — иначе главный список выглядел бы иначе, чем
/// созданные пользователем.
const LEGACY_DEFAULT_PLAYLIST_NAME: &str = "Мой плейлист";

/// Плейлист в том виде, в каком он хранится на диске и в памяти плеера.
///
/// Теги и длительность не сохраняются: файл на диске мог измениться, поэтому
/// треки восстанавливаются через `for_each_restored_track`. Пути недоступных
/// файлов остаются здесь же, чтобы не пропасть при сохранении.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub track_paths: Vec<PathBuf>,
}

impl Playlist {
    pub fn new(name: impl Into<String>, track_paths: Vec<PathBuf>) -> Self {
        Self {
            name: name.into(),
            track_paths,
        }
    }

    /// Пустой плейлист по умолчанию (первый запуск).
    pub fn empty() -> Self {
        Self::new(first_free_playlist_name(&[], usize::MAX), Vec::new())
    }
}

/// Сохраняемое на диск состояние плеера.
#[derive(Serialize, Deserialize, Debug)]
pub struct SavedState {
    /// Пути к трекам плейлиста. Остальные поля `Track` (теги, длительность,
    /// обложка) не сохраняются — восстанавливаются заново через
    /// `library::read_track()`, т.к. файл на диске мог измениться.
    ///
    /// Оставлено только для чтения старых файлов: новые сохранения пишут
    /// плейлисты в `playlists`, а это поле остаётся пустым.
    #[serde(default)]
    pub track_paths: Vec<PathBuf>,
    /// Все плейлисты. Активный материализуется в `tracks` при загрузке.
    #[serde(default)]
    pub playlists: Vec<Playlist>,
    /// Индекс активного плейлиста в `playlists`.
    #[serde(default)]
    pub active_playlist: usize,
    #[serde(default)]
    pub tray_enabled: bool,
    #[serde(default = "default_volume", deserialize_with = "deserialize_volume")]
    pub volume: f32,
    #[serde(default = "default_ui_scale")]
    pub ui_scale: f32,
    /// Язык интерфейса: `"en"` (по умолчанию) или `"ru"`.
    #[serde(default = "default_language")]
    pub language: String,
    /// Последняя папка, открытая в диалоге выбора файлов/папки.
    #[serde(default)]
    pub last_opened_dir: Option<PathBuf>,
    /// Позиция панели трея на экране (логические точки egui), если её
    /// перетаскивали мышью. `None` — панель ставится по иконке трея.
    #[serde(default)]
    pub tray_panel_pos: Option<[f32; 2]>,
    /// Абсолютный путь к `yt-dlp.exe`, выбранный пользователем вручную.
    /// Не пишем поле, пока путь не задан, чтобы не менять старые state.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ytdlp_path: Option<PathBuf>,
}

impl SavedState {
    /// Список плейлистов и индекс активного с миграцией старого формата.
    ///
    /// Файлы до появления плейлистов хранили один плоский `track_paths` —
    /// превращаем его в один плейлист. Пустое состояние даёт один пустой
    /// плейлист, чтобы `active_playlist` всегда указывал на существующий
    /// элемент, а UI не проверял «а есть ли вообще плейлист».
    pub fn normalized_playlists(&self) -> (Vec<Playlist>, usize) {
        let (mut playlists, active) = if !self.playlists.is_empty() {
            let active = self.active_playlist.min(self.playlists.len() - 1);
            (self.playlists.clone(), active)
        } else if !self.track_paths.is_empty() {
            (
                vec![Playlist::new(
                    first_free_playlist_name(&[], usize::MAX),
                    self.track_paths.clone(),
                )],
                0,
            )
        } else {
            (vec![Playlist::empty()], 0)
        };

        normalize_playlist_names(&mut playlists);
        (playlists, active)
    }
}

/// `Плейлист N` — первый свободный номер, не занятый другим плейлистом.
pub fn next_playlist_name(playlists: &[Playlist]) -> String {
    first_free_playlist_name(playlists, usize::MAX)
}

/// Переименовывает историческое «Мой плейлист» в «Плейлист N».
fn normalize_playlist_names(playlists: &mut [Playlist]) {
    for index in 0..playlists.len() {
        if playlists[index].name == LEGACY_DEFAULT_PLAYLIST_NAME {
            playlists[index].name = first_free_playlist_name(playlists, index);
        }
    }
}

fn first_free_playlist_name(playlists: &[Playlist], skip: usize) -> String {
    let stem = crate::i18n::tr("Playlist", "Плейлист");
    let mut number = 1;
    loop {
        let candidate = format!("{stem} {number}");
        let taken = playlists
            .iter()
            .enumerate()
            .any(|(index, playlist)| index != skip && playlist.name == candidate);
        if !taken {
            return candidate;
        }
        number += 1;
    }
}

/// Громкость по умолчанию для новых установок.
pub(crate) const DEFAULT_VOLUME: f32 = 0.7;

fn default_volume() -> f32 {
    DEFAULT_VOLUME
}

/// Приводит громкость к инварианту `0.0..=1.0`.
///
/// JSON не умеет хранить NaN/бесконечность, но значение может стать
/// неконечным после преобразования числа (например, `1e308` в `f32`)
/// или прийти из будущей миграции. Такие значения заменяем дефолтом,
/// чтобы они не попали в UI и не сохранились обратно.
fn normalize_volume(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        DEFAULT_VOLUME
    }
}

/// Читает громкость терпимо к повреждённому полю.
///
/// Обычная десериализация `f32` на неверном типе возвращает ошибку и
/// выбрасывает весь `state.json`. Здесь любое значение поля принимается и
/// превращается в число: корректный JSON number нормализуется, всё
/// остальное (null, строка, bool, массив, объект) даёт дефолт, а остальные
/// поля состояния читаются как обычно.
fn deserialize_volume<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    let volume = match value {
        serde_json::Value::Number(number) => number
            .as_f64()
            .filter(|value| value.is_finite())
            // Клампим в f64 до приведения к f32: иначе `1e308` стал бы
            // бесконечностью и потерял бы очевидный смысл «слишком громко».
            .map(|value| value.clamp(0.0, 1.0) as f32)
            .unwrap_or(DEFAULT_VOLUME),
        _ => DEFAULT_VOLUME,
    };
    Ok(normalize_volume(volume))
}

fn default_ui_scale() -> f32 {
    1.0
}

fn default_language() -> String {
    crate::i18n::Lang::En.code().to_owned()
}

/// Имя папки приложения в конфиг-каталоге пользователя.
/// На Windows принято PascalCase, на Linux/macOS — snake_case.
fn app_dir_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "EndlessDream"
    } else {
        "endless_dream"
    }
}

/// Прежнее имя папки — до переименования плеера.
fn legacy_app_dir_name() -> &'static str {
    if cfg!(target_os = "windows") {
        "RustMusicPlayer"
    } else {
        "rust_music_player"
    }
}

/// Полный путь к файлу состояния в заданной папке приложения.
/// `None`, если не удалось определить домашний каталог пользователя
/// (headless-система без $HOME и т.п.) — это не ошибка, просто
/// сохранение/загрузка станут no-op.
fn state_file_path_in(app_dir: &str) -> Option<PathBuf> {
    let base_dirs = directories::BaseDirs::new()?;
    Some(base_dirs.config_dir().join(app_dir).join("state.json"))
}

fn state_file_path() -> Option<PathBuf> {
    state_file_path_in(app_dir_name())
}

fn legacy_state_file_path() -> Option<PathBuf> {
    state_file_path_in(legacy_app_dir_name())
}

/// Резервное место для состояния: рядом с исполняемым файлом.
///
/// Нужно, когда запись в `%APPDATA%` запрещена средой запуска (песочница,
/// политики папок), а каталог сборки/папка рядом с exe — доступны.
fn portable_state_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.parent()?.join("state.json"))
}

/// Загружает состояние из файла.
///
/// Возвращает `None` (не паникует и не возвращает `Result`), если файла
/// ещё нет, он пустой, JSON битый/несовместимый, или путь не определён.
/// Вызывающий код в этих случаях просто стартует с чистого листа.
///
/// Порядок: основной `state.json`, его `.bak`, portable-копия рядом с exe,
/// затем старый каталог (плейлист переживает переименование приложения).
/// Файлы просматриваются от самого свежего к самому старому, поэтому
/// portable-копия, записанная последней, не теряется.
pub fn load_state() -> Option<SavedState> {
    let primary = state_file_path();
    let backup = primary.as_ref().map(|path| path.with_extension("json.bak"));
    let portable = portable_state_path();

    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for candidate in [primary, backup, portable].into_iter().flatten() {
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
        candidates.push((modified, candidate));
    }
    candidates.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));

    for (_, path) in candidates {
        if let Some(state) = load_state_from(&path) {
            return Some(state);
        }
    }

    let legacy_path = legacy_state_file_path()?;
    load_state_from(&legacy_path)
}

fn load_state_from(path: &Path) -> Option<SavedState> {
    let data = fs::read_to_string(path).ok()?;

    if data.trim().is_empty() {
        return None;
    }

    match serde_json::from_str::<SavedState>(&data) {
        Ok(mut state) => {
            // Инвариант на границе загрузки: даже если десериализатор или
            // будущая миграция пропустят недопустимое значение, в UI оно
            // попадёт только конечным числом в 0.0..=1.0.
            state.volume = normalize_volume(state.volume);
            Some(state)
        }
        Err(error) => {
            eprintln!(
                "{} '{}' ({error})",
                tr(
                    "State file is corrupted or incompatible — ignoring:",
                    "Файл состояния повреждён или несовместим — игнорирую:"
                ),
                path.display()
            );
            None
        }
    }
}

/// Сохраняет состояние на диск, создавая директорию при необходимости.
/// Никогда не паникует при ошибке I/O — возвращает `Err(String)`.
pub fn save_state(state: &SavedState) -> Result<(), String> {
    let path = state_file_path().ok_or_else(|| {
        tr(
            "could not determine the user's home directory",
            "не удалось определить домашний каталог пользователя",
        )
        .to_string()
    })?;

    match save_state_to(&path, state) {
        Ok(()) => Ok(()),
        Err(primary_error) => {
            // Запись в APPDATA запрещена средой запуска (песочница/политики):
            // сохраняем рядом с exe, иначе плейлист теряется. При следующем
            // запуске load_state выберет самый свежий файл из двух.
            let Some(portable) = portable_state_path() else {
                return Err(primary_error);
            };
            save_state_to(&portable, state)
                .map_err(|portable_error| format!("{primary_error}; portable: {portable_error}"))
        }
    }
}

/// Пишет состояние в конкретный файл (путь вынесен для тестов).
fn save_state_to(path: &Path, state: &SavedState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "{} '{}': {error}",
                tr("could not create directory", "не удалось создать каталог"),
                parent.display()
            )
        })?;
    }

    let json = serde_json::to_string_pretty(state).map_err(|error| {
        format!(
            "{}: {error}",
            tr(
                "could not serialize state",
                "не удалось сериализовать состояние"
            )
        )
    })?;

    // Сначала атомарно: временный файл и замена. Обрыв питания или
    // завершение процесса посреди записи не оставит усечённый state.json.
    let temp_path = path.with_extension("json.tmp");
    if fs::write(&temp_path, &json).is_ok() {
        if replace_file(&temp_path, path).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(&temp_path);
    }

    // Создание временного файла недоступно (песочница, политики папок):
    // пишем прямо в state.json, как исходная версия. Лучше неатомарная
    // запись, чем молча потерянный плейлист.
    fs::write(path, json).map_err(|error| {
        format!(
            "{} '{}': {error}",
            tr("could not write file", "не удалось записать файл"),
            path.display()
        )
    })
}

/// Заменяет `target` содержимым `temp`, перезаписывая существующий файл.
fn replace_file(temp: &Path, target: &Path) -> Result<(), String> {
    fs::rename(temp, target).map_err(|error| {
        format!(
            "{} '{}': {error}",
            tr("could not replace file", "не удалось заменить файл"),
            target.display()
        )
    })
}

/// Восстанавливает треки по сохранённым путям, отдавая их по одному.
///
/// Путь, который не читается (файл удалён, флешка отключена, формат не
/// распознан) — молча пропускается. Порядок сохраняется как при
/// сохранении (без пересортировки, в отличие от `scan_directory`).
///
/// Именно `FnMut(Track)`, а не `Vec<Track>`: вызывающий кладёт треки в
/// канал по мере чтения, и список в UI наполняется постепенно, а не одним
/// кадром после чтения тегов всей библиотеки.
pub fn for_each_restored_track(paths: &[PathBuf], mut on_track: impl FnMut(Track)) {
    for path in paths {
        if let Ok(track) = library::read_track(path) {
            on_track(track);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_VOLUME, LEGACY_DEFAULT_PLAYLIST_NAME, Playlist, SavedState, load_state_from,
        next_playlist_name, normalize_volume, replace_file, save_state_to,
    };
    use std::fs;
    use std::path::PathBuf;

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("endless_dream_state_{name}_{}", std::process::id()))
    }

    #[test]
    fn replace_file_overwrites_existing_target() {
        let dir = test_dir("replace");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let target = dir.join("state.json");
        let temp = dir.join("state.json.tmp");
        let _ = fs::write(&target, "old");
        let _ = fs::write(&temp, "new");

        assert!(replace_file(&temp, &target).is_ok());
        assert_eq!(fs::read_to_string(&target).ok().as_deref(), Some("new"));
        assert!(!temp.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    /// Добавленные в плейлист пути должны сразу попадать в state.json
    /// и читаться обратно.
    #[test]
    fn track_paths_are_written_and_read_back() {
        let dir = test_dir("roundtrip");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let path = dir.join("state.json");
        let state = SavedState {
            track_paths: Vec::new(),
            playlists: vec![Playlist::new(
                "Мой плейлист",
                vec![
                    PathBuf::from("C:\\music\\one.mp3"),
                    PathBuf::from("C:\\music\\two.flac"),
                ],
            )],
            active_playlist: 0,
            tray_enabled: true,
            volume: 0.5,
            ui_scale: 1.25,
            language: "ru".to_owned(),
            last_opened_dir: Some(PathBuf::from("C:\\music")),
            tray_panel_pos: Some([100.0, 200.0]),
            ytdlp_path: Some(PathBuf::from("C:\\tools\\yt-dlp.exe")),
        };

        assert!(save_state_to(&path, &state).is_ok());
        let loaded = load_state_from(&path);
        let Some(loaded) = loaded else {
            panic!("state.json не прочитался обратно");
        };
        assert_eq!(loaded.playlists, state.playlists);
        assert_eq!(loaded.active_playlist, state.active_playlist);
        assert_eq!(loaded.tray_enabled, state.tray_enabled);
        assert_eq!(loaded.volume, state.volume);
        assert_eq!(loaded.ui_scale, state.ui_scale);
        assert_eq!(loaded.language, state.language);
        assert_eq!(loaded.last_opened_dir, state.last_opened_dir);
        assert_eq!(loaded.tray_panel_pos, state.tray_panel_pos);
        assert_eq!(loaded.ytdlp_path, state.ytdlp_path);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ytdlp_path_is_optional_and_skipped_when_unset() {
        let dir = test_dir("ytdlp_path");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let without = SavedState {
            track_paths: Vec::new(),
            playlists: vec![Playlist::empty()],
            active_playlist: 0,
            tray_enabled: false,
            volume: 0.7,
            ui_scale: 1.0,
            language: "en".to_owned(),
            last_opened_dir: None,
            tray_panel_pos: None,
            ytdlp_path: None,
        };
        let path = dir.join("without.json");
        save_state_to(&path, &without).unwrap();
        let json = fs::read_to_string(&path).unwrap();
        assert!(
            !json.contains("ytdlp_path"),
            "старый формат не должен получать лишнее поле"
        );
        assert!(load_state_from(&path).unwrap().ytdlp_path.is_none());

        let with = SavedState {
            ytdlp_path: Some(PathBuf::from(r"C:\tools\yt-dlp.exe")),
            ..without
        };
        let path = dir.join("with.json");
        save_state_to(&path, &with).unwrap();
        assert_eq!(
            load_state_from(&path).unwrap().ytdlp_path,
            with.ytdlp_path
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Старый файл без `playlists` превращается в один плейлист, а пути
    /// сохраняются в прежнем порядке.
    #[test]
    fn legacy_track_paths_become_one_playlist() {
        let state = SavedState {
            track_paths: vec![PathBuf::from("a.mp3"), PathBuf::from("b.mp3")],
            playlists: Vec::new(),
            active_playlist: 3,
            tray_enabled: false,
            volume: 0.7,
            ui_scale: 1.0,
            language: "en".to_owned(),
            last_opened_dir: None,
            tray_panel_pos: None,
            ytdlp_path: None,
        };

        let (playlists, active) = state.normalized_playlists();
        assert_eq!(active, 0);
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].name, "Playlist 1");
        assert_eq!(
            playlists[0].track_paths,
            vec![PathBuf::from("a.mp3"), PathBuf::from("b.mp3")]
        );
    }

    /// Индекс активного плейлиста не может выйти за границы списка.
    #[test]
    fn active_playlist_index_is_clamped() {
        let state = SavedState {
            track_paths: Vec::new(),
            playlists: vec![Playlist::empty()],
            active_playlist: 7,
            tray_enabled: false,
            volume: 0.7,
            ui_scale: 1.0,
            language: "en".to_owned(),
            last_opened_dir: None,
            tray_panel_pos: None,
            ytdlp_path: None,
        };

        assert_eq!(state.normalized_playlists().1, 0);
    }

    /// Совсем пустое состояние даёт один пустой плейлист — UI всегда
    /// работает с валидным `active_playlist`.
    #[test]
    fn empty_state_has_one_empty_playlist() {
        let state = SavedState {
            track_paths: Vec::new(),
            playlists: Vec::new(),
            active_playlist: 0,
            tray_enabled: false,
            volume: 0.7,
            ui_scale: 1.0,
            language: "en".to_owned(),
            last_opened_dir: None,
            tray_panel_pos: None,
            ytdlp_path: None,
        };

        let (playlists, active) = state.normalized_playlists();
        assert_eq!(active, 0);
        assert_eq!(playlists.len(), 1);
        assert!(playlists[0].track_paths.is_empty());
        assert_eq!(playlists[0].name, "Playlist 1");
    }

    /// Старое имя «Мой плейлист» больше не используется: при загрузке оно
    /// приводится к общей схеме «Плейлист N».
    #[test]
    fn legacy_playlist_name_is_normalized() {
        let state = SavedState {
            track_paths: Vec::new(),
            playlists: vec![
                Playlist::new(LEGACY_DEFAULT_PLAYLIST_NAME, Vec::new()),
                Playlist::new("Плейлист 2", Vec::new()),
            ],
            active_playlist: 0,
            tray_enabled: false,
            volume: 0.7,
            ui_scale: 1.0,
            language: "en".to_owned(),
            last_opened_dir: None,
            tray_panel_pos: None,
            ytdlp_path: None,
        };

        let (playlists, _) = state.normalized_playlists();
        assert_eq!(playlists[0].name, "Playlist 1");
        assert_eq!(playlists[1].name, "Плейлист 2");
    }

    #[test]
    fn next_playlist_name_fills_first_free_number() {
        let playlists = vec![
            Playlist::new("Playlist 1", Vec::new()),
            Playlist::new("Playlist 3", Vec::new()),
        ];

        assert_eq!(next_playlist_name(&playlists), "Playlist 2");
        assert_eq!(next_playlist_name(&[]), "Playlist 1");
    }

    /// Поля, которые обязаны уцелеть при любом повреждённом `volume`.
    fn assert_other_fields_preserved(state: &SavedState, case: &str) {
        assert_eq!(state.playlists.len(), 1, "case {case}");
        assert_eq!(state.playlists[0].name, "Playlist 1", "case {case}");
        assert_eq!(
            state.playlists[0].track_paths,
            vec![PathBuf::from("a.mp3"), PathBuf::from("b.mp3")],
            "case {case}"
        );
        assert_eq!(state.active_playlist, 0, "case {case}");
        assert!(state.tray_enabled, "case {case}");
        assert_eq!(state.ui_scale, 1.25, "case {case}");
        assert_eq!(state.language, "ru", "case {case}");
        assert_eq!(
            state.last_opened_dir,
            Some(PathBuf::from("C:/music")),
            "case {case}"
        );
        assert_eq!(state.tray_panel_pos, Some([100.0, 200.0]), "case {case}");
    }

    /// Пишет временный state.json с подставленным значением `volume`.
    fn load_with_volume(name: &str, volume: serde_json::Value) -> Option<SavedState> {
        let dir = test_dir(&format!("volume_{name}"));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);

        let mut value = serde_json::json!({
            "playlists": [{
                "name": "Playlist 1",
                "track_paths": ["a.mp3", "b.mp3"]
            }],
            "active_playlist": 0,
            "tray_enabled": true,
            "ui_scale": 1.25,
            "language": "ru",
            "last_opened_dir": "C:/music",
            "tray_panel_pos": [100.0, 200.0]
        });
        value["volume"] = volume;

        let path = dir.join("state.json");
        fs::write(&path, serde_json::to_string(&value).expect("json")).expect("write state");
        let loaded = load_state_from(&path);
        let _ = fs::remove_dir_all(&dir);
        loaded
    }

    fn assert_loaded_volume(name: &str, volume: serde_json::Value, expected: f32) {
        let loaded = load_with_volume(name, volume)
            .unwrap_or_else(|| panic!("state с volume {name} не должен теряться"));
        assert_eq!(loaded.volume, expected, "case {name}");
        assert_other_fields_preserved(&loaded, name);
    }

    #[test]
    fn volume_above_one_is_clamped_on_load() {
        assert_loaded_volume("above_one", serde_json::json!(5.0), 1.0);
    }

    #[test]
    fn negative_volume_is_clamped_on_load() {
        assert_loaded_volume("negative", serde_json::json!(-2.0), 0.0);
    }

    #[test]
    fn overflowing_volume_is_clamped_on_load() {
        // 1e308 — конечное f64, но переполняется при приведении к f32.
        assert_loaded_volume("overflow", serde_json::json!(1e308), 1.0);
    }

    #[test]
    fn volume_boundaries_are_preserved() {
        assert_loaded_volume("zero", serde_json::json!(0.0), 0.0);
        assert_loaded_volume("one", serde_json::json!(1.0), 1.0);
    }

    #[test]
    fn non_finite_volume_uses_default() {
        assert_eq!(normalize_volume(f32::NAN), DEFAULT_VOLUME);
        assert_eq!(normalize_volume(f32::INFINITY), DEFAULT_VOLUME);
        assert_eq!(normalize_volume(f32::NEG_INFINITY), DEFAULT_VOLUME);
    }

    #[test]
    fn null_volume_uses_default_and_keeps_state() {
        assert_loaded_volume("null", serde_json::Value::Null, DEFAULT_VOLUME);
    }

    #[test]
    fn string_volume_uses_default_and_keeps_state() {
        // Числовая строка тоже считается повреждённым полем: старый формат
        // хранит volume только как JSON number.
        assert_loaded_volume("string", serde_json::json!("0.5"), DEFAULT_VOLUME);
    }

    #[test]
    fn boolean_volume_uses_default_and_keeps_state() {
        assert_loaded_volume("boolean", serde_json::json!(true), DEFAULT_VOLUME);
    }

    #[test]
    fn array_volume_uses_default_and_keeps_state() {
        assert_loaded_volume("array", serde_json::json!([0.5]), DEFAULT_VOLUME);
    }

    #[test]
    fn object_volume_uses_default_and_keeps_state() {
        assert_loaded_volume(
            "object",
            serde_json::json!({ "value": 0.5 }),
            DEFAULT_VOLUME,
        );
    }

    #[test]
    fn missing_volume_uses_default() {
        let dir = test_dir("volume_missing");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        fs::write(
            &path,
            r#"{"playlists":[{"name":"Playlist 1","track_paths":["a.mp3"]}]}"#,
        )
        .expect("write state");

        let loaded = load_state_from(&path).expect("state без volume должен читаться");
        assert_eq!(loaded.volume, DEFAULT_VOLUME);

        let _ = fs::remove_dir_all(&dir);
    }
}
