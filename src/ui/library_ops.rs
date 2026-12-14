//! Операции с содержимым библиотеки: диалоги выбора, импорт, сканирование
//! и применение фонового восстановления.
//!
//! Модуль — потомок `ui`, поэтому работает с приватными полями
//! `MusicPlayerApp`. Смена самих плейлистов остаётся в `playlists.rs`,
//! а сохранение снимка — в `persistence.rs`.

use super::MusicPlayerApp;
use crate::audio::AudioCommand;
use crate::i18n::tr;
use crate::library::{self as library, SUPPORTED_AUDIO_EXT, Track, scan_directory};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Результат автоматического добавления скачанного трека в плейлист.
/// `KeptInDownloads` означает, что файл сохранён, но состав плейлиста
/// менять было нельзя (сканирование/восстановление) или файл недоступен.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DownloadIntegration {
    Added,
    AlreadyPresent,
    KeptInDownloads,
}

/// Считает пути одним и тем же файлом с учётом правил ОС.
///
/// Быстрый путь — точное совпадение. Если имена файлов различаются, пути
/// заведомо разные, и канонизация (дорогая) не выполняется. Для одинаковых
/// имён (в Windows — без учёта регистра) сравниваются нормализованные
/// абсолютные пути.
fn same_file_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }

    let (Some(left_name), Some(right_name)) = (left.file_name(), right.file_name()) else {
        return false;
    };
    if !file_name_eq(left_name, right_name) {
        return false;
    }

    path_identity(left) == path_identity(right)
}

#[cfg(target_os = "windows")]
fn file_name_eq(left: &OsStr, right: &OsStr) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

#[cfg(not(target_os = "windows"))]
fn file_name_eq(left: &OsStr, right: &OsStr) -> bool {
    left == right
}

/// Нормализованный абсолютный путь для сравнения.
fn path_identity(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_path_text(&resolved.to_string_lossy())
}

fn normalize_path_text(text: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        // canonicalize добавляет verbatim-префикс, а пути из плейлиста могут
        // быть записаны без него. Приводим оба варианта к одному виду.
        let mut normalized = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            text.to_string()
        };
        normalized = normalized.replace('/', r"\");
        while normalized.len() > 3 && normalized.ends_with('\\') {
            normalized.pop();
        }
        // Windows сравнивает имена без учёта регистра.
        normalized.to_lowercase()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut normalized = text.to_string();
        while normalized.len() > 1 && normalized.ends_with('/') {
            normalized.pop();
        }
        normalized
    }
}

/// Совпадение настоящих метаданных. Placeholder'ы имеют нулевую длительность,
/// поэтому по ним нельзя схлопывать разные файлы с одинаковым именем.
fn same_known_metadata(existing: &Track, candidate: &Track) -> bool {
    !existing.duration.is_zero()
        && !candidate.duration.is_zero()
        && existing.duration == candidate.duration
        && existing.title == candidate.title
        && existing.artist == candidate.artist
        && existing.album == candidate.album
}

fn is_duplicate_track(existing: &Track, candidate: &Track) -> bool {
    same_file_path(&existing.path, &candidate.path) || same_known_metadata(existing, candidate)
}

/// Добавляет трек в конец плейлиста, если такого ещё нет. Отдельная чистая
/// функция: интеграцию скачанного трека можно проверить без `MusicPlayerApp`.
fn push_downloaded_track(
    tracks: &mut Vec<Track>,
    missing: &mut Vec<PathBuf>,
    track: Track,
) -> bool {
    if tracks
        .iter()
        .any(|existing| is_duplicate_track(existing, &track))
    {
        return false;
    }

    // Файл стал доступен — не сохраняем его ещё и как «недоступный».
    missing.retain(|path| !same_file_path(path, &track.path));
    tracks.push(track);
    true
}

impl MusicPlayerApp {
    /// Удаляет трек из плейлиста и корректирует индексы текущего/выбранного трека.
    pub(super) fn delete_track(&mut self, index: usize) {
        if index >= self.tracks.len() {
            return;
        }

        let removed_current = self.current_track == Some(index);
        let removed_selected = self.selected_track == Some(index);
        let removed_path = self.tracks[index].path.clone();
        self.cover_textures.remove(&removed_path);

        if removed_current {
            self.audio.send(AudioCommand::Stop);
        }

        self.tracks.remove(index);

        self.current_track = match self.current_track {
            Some(_) if removed_current => None,
            Some(current) if current > index => Some(current - 1),
            other => other,
        };

        self.selected_track = match self.selected_track {
            Some(_) if removed_selected => None,
            Some(selected) if selected > index => Some(selected - 1),
            other => other,
        };

        self.status = tr("Track removed from playlist", "Трек удалён из плейлиста").to_string();
        // Плейлист изменился — сразу фиксируем, не дожидаясь таймера.
        self.save_state_if_changed();
    }

    // ---------- Выбор файлов/папок ----------

    /// Папка, с которой открывать диалог: последняя выбранная, иначе папка
    /// первого трека плейлиста. Несуществующие пути пропускаем.
    fn dialog_start_dir(&self) -> Option<PathBuf> {
        self.last_opened_dir
            .as_ref()
            .filter(|dir| dir.is_dir())
            .cloned()
            .or_else(|| {
                self.tracks
                    .first()
                    .and_then(|track| track.path.parent())
                    .filter(|dir| dir.is_dir())
                    .map(|dir| dir.to_path_buf())
            })
    }

    /// Запоминает папку, выбранную в диалоге, и сразу пишет её в state.json.
    fn remember_opened_dir(&mut self, dir: &Path) {
        self.last_opened_dir = Some(dir.to_path_buf());
        self.save_state_if_changed();
    }

    /// Выбор папки через системный диалог.
    pub(super) fn choose_directory(&mut self) {
        if self.is_scanning {
            return;
        }

        let mut dialog = rfd::FileDialog::new()
            .set_title(tr("Choose a music folder", "Выберите папку с музыкой"));
        if let Some(dir) = self.dialog_start_dir() {
            dialog = dialog.set_directory(dir);
        }

        if let Some(directory) = dialog.pick_folder() {
            self.remember_opened_dir(&directory);
            self.start_scan(directory);
        }
    }

    /// Выбор отдельных аудиофайлов через системный диалог (с фильтром).
    pub(super) fn choose_files(&mut self) {
        // Результат сканирования заменит плейлист целиком и сотрёт добавленное.
        if self.is_scanning {
            return;
        }

        let mut dialog = rfd::FileDialog::new()
            .set_title(tr("Choose audio files", "Выберите аудиофайлы"))
            .add_filter(tr("Audio", "Аудио"), SUPPORTED_AUDIO_EXT);
        if let Some(dir) = self.dialog_start_dir() {
            dialog = dialog.set_directory(dir);
        }

        if let Some(paths) = dialog.pick_files() {
            if let Some(parent) = paths.first().and_then(|path| path.parent()) {
                self.remember_opened_dir(parent);
            }
            self.add_files(paths);
        }
    }

    /// Добавляет выбранные файлы в конец текущего плейлиста, не затирая старые.
    fn add_files(&mut self, paths: Vec<PathBuf>) {
        // Пользователь уже выбрал файлы: докатывать старый плейлист в текущую
        // сессию не нужно, но недосчитанные пути прошлой сессии сохраняем —
        // иначе они пропадут из state.json навсегда.
        self.finalize_restore();
        self.restore_receiver = None;
        let mut added = 0usize;
        let mut rejected_unsupported = 0usize;
        let mut rejected_broken = 0usize;

        for path in paths {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !SUPPORTED_AUDIO_EXT.contains(&ext.as_str()) {
                rejected_unsupported += 1;
                continue;
            }

            match library::read_track(&path) {
                Ok(track) => {
                    // Дубликат — тот же файл (с учётом регистра/нормализации
                    // пути) либо другой файл с теми же настоящими тегами.
                    // Placeholder'ы с нулевой длительностью по метаданным не
                    // сравниваем: у них общие «Unknown»-поля.
                    if self.tracks.iter().any(|t| is_duplicate_track(t, &track)) {
                        continue;
                    }

                    // Файл стал доступен — убираем его из недоступных, чтобы
                    // не сохранить один путь дважды.
                    self.missing_playlist_paths
                        .retain(|missing| missing != &track.path);
                    self.tracks.push(track);
                    added += 1;
                }
                Err(_) => {
                    rejected_broken += 1;
                }
            }
        }

        self.status = match (added, rejected_unsupported, rejected_broken) {
            (0, 0, 0) => tr("Could not add files", "Не удалось добавить файлы").to_string(),
            (a, 0, 0) => format!("{} {a}", tr("Files added:", "Добавлено файлов:")),
            (a, u, 0) => format!(
                "{} {a}, {} {u}",
                tr("Added:", "Добавлено:"),
                tr("skipped (not audio):", "отклонено (не аудио):")
            ),
            (a, 0, b) => format!(
                "{} {a}, {} {b}",
                tr("Added:", "Добавлено:"),
                tr("skipped (broken):", "отклонено (битые):")
            ),
            (a, u, b) => format!(
                "{} {a}, {} {u}, {} {b}",
                tr("Added:", "Добавлено:"),
                tr("skipped (format):", "отклонено (формат):"),
                tr("skipped (broken):", "отклонено (битые):")
            ),
        };

        // Плейлист изменился — сразу пишем state.json, не дожидаясь 30 секунд
        // и не полагаясь на закрытие окна.
        self.save_state_if_changed();
    }

    /// Добавляет успешно скачанный файл в текущий плейлист.
    ///
    /// Вызывается только на UI-потоке после `DownloadEvent::Finished(Ok(_))`.
    /// Пока идёт сканирование или восстановление, состав плейлиста менять
    /// нельзя: файл остаётся в Downloads, а окно сообщает об этом.
    ///
    /// Название/исполнитель берутся из уже проверенных метаданных YouTube, а не
    /// из повторного чтения файла: так большой M4A не парсится на UI-потоке и
    /// не превращается в placeholder с нулевой длительностью (а значит, и в
    /// потенциальный дубликат при повторном скачивании).
    pub(super) fn add_downloaded_track(
        &mut self,
        path: &Path,
        title: &str,
        artist: &str,
        duration: Option<Duration>,
    ) -> DownloadIntegration {
        // Те же блокировки, что и у `playlists_locked()`: смена состава
        // плейлиста во время фонового сканирования/восстановления потеряла бы
        // пользовательские изменения.
        if self.restore_receiver.is_some() || self.is_scanning {
            return DownloadIntegration::KeptInDownloads;
        }

        if !path.is_file() {
            return DownloadIntegration::KeptInDownloads;
        }

        let fallback_title = path
            .file_stem()
            .and_then(OsStr::to_str)
            .unwrap_or("Unknown");
        let title = title.trim();
        let artist = artist.trim();
        let track = Track {
            path: path.to_path_buf(),
            title: if title.is_empty() {
                fallback_title.to_string()
            } else {
                title.to_string()
            },
            artist: if artist.is_empty() {
                tr("Unknown Artist", "Неизвестный исполнитель").to_string()
            } else {
                artist.to_string()
            },
            album: tr("Unknown Album", "Неизвестный альбом").to_string(),
            duration: duration.unwrap_or(Duration::ZERO),
            replay_gain: 1.0,
        };

        if push_downloaded_track(
            &mut self.tracks,
            &mut self.missing_playlist_paths,
            track,
        ) {
            self.status =
                tr("Downloaded track added", "Скачанный трек добавлен").to_string();
            self.save_state_if_changed();
            DownloadIntegration::Added
        } else {
            DownloadIntegration::AlreadyPresent
        }
    }

    /// Запуск сканирования в отдельном потоке.
    fn start_scan(&mut self, directory: PathBuf) {
        // Сканирование заменит плейлист целиком — фоновое восстановление
        // старого списка больше не нужно. Недосчитанные пути держим до
        // успешного результата: если сканирование упадёт, плейлист цел.
        self.finalize_restore();
        self.restore_receiver = None;

        let (tx, rx) = mpsc::channel();

        self.scan_receiver = Some(rx);
        self.is_scanning = true;

        self.status = tr("Scanning library...", "Сканирование библиотеки...").to_string();

        thread::spawn(move || {
            let result = scan_directory(&directory);
            let _ = tx.send(result);
        });
    }

    /// Проверка результата сканирования.
    pub(super) fn update_scan(&mut self) {
        let result = self
            .scan_receiver
            .as_ref()
            .map(|receiver| receiver.try_recv());

        match result {
            Some(Ok(scan_result)) => {
                self.scan_receiver = None;
                self.is_scanning = false;

                match scan_result {
                    Ok(tracks) => {
                        let count = tracks.len();

                        self.tracks = tracks;
                        self.cover_textures.clear();
                        self.selected_track = None;
                        self.current_track = None;
                        // Новая библиотека начинается с чистого счётчика
                        // ошибок — как при смене плейлиста в
                        // stop_and_clear_loaded(). Старый статус лимита не
                        // должен переходить в новый список.
                        self.error_streak.reset();
                        // Новый плейлист заменил старый целиком: недоступные
                        // пути прошлой сессии больше не нужны.
                        self.missing_playlist_paths.clear();
                        // Старый трек в новом списке отсутствует — без Stop
                        // он играл бы без строки и без автоперехода.
                        self.audio.send(AudioCommand::Stop);

                        self.status =
                            format!("{} {count}", tr("Tracks loaded:", "Загружено треков:"));
                        // Новый плейлист сразу сохраняем: раньше запись
                        // ждала 30-секундного таймера или закрытия окна.
                        self.save_state_if_changed();
                    }
                    Err(err) => {
                        self.status =
                            format!("{} {err}", tr("Scan error:", "Ошибка сканирования:"));
                    }
                }
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {}
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.scan_receiver = None;
                self.is_scanning = false;
                self.status = tr(
                    "Scan thread failed",
                    "Поток сканирования завершился с ошибкой",
                )
                .to_string();
            }
            None => {}
        }
    }

    /// Проверка результата фонового восстановления треков из прошлой сессии.
    /// Отдельный канал от сканирования — не мешает обычному выбору папки.
    pub(super) fn update_restore(&mut self) {
        if self.restore_receiver.is_none() {
            return;
        }

        let mut finished = false;

        if let Some(receiver) = &self.restore_receiver {
            loop {
                match receiver.try_recv() {
                    Ok(track) => {
                        self.tracks.push(track);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        }

        if finished {
            self.restore_receiver = None;
            self.finalize_restore();
            // Сразу фиксируем восстановленный список на диске.
            self.save_state_if_changed();
            if !self.tracks.is_empty() {
                self.status = format!(
                    "{} {}",
                    tr("Tracks loaded:", "Загружено треков:"),
                    self.tracks.len()
                );
            }
        }
    }

    /// Подводит итог восстановлению: пути прошлой сессии, которые так и не
    /// стали треками, запоминаем как недоступные и возвращаем при сохранении.
    fn finalize_restore(&mut self) {
        if self.saved_playlist_paths.is_empty() {
            return;
        }

        let restored: HashSet<&Path> = self
            .tracks
            .iter()
            .map(|track| track.path.as_path())
            .collect();
        let missing: Vec<PathBuf> = self
            .saved_playlist_paths
            .iter()
            .filter(|path| !restored.contains(path.as_path()))
            .cloned()
            .collect();

        self.missing_playlist_paths.extend(missing);
        self.saved_playlist_paths.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{is_duplicate_track, push_downloaded_track, same_file_path};
    use crate::library::Track;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("endless_dream_dedup_{name}_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn write_file(path: &Path) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(path, b"test").expect("создать тестовый файл");
    }

    fn track(path: PathBuf, title: &str, duration_secs: u64) -> Track {
        Track {
            path,
            title: title.to_string(),
            artist: "Unknown Artist".to_string(),
            album: "Unknown Album".to_string(),
            duration: Duration::from_secs(duration_secs),
            replay_gain: 1.0,
        }
    }

    #[test]
    fn placeholders_with_same_metadata_and_name_are_not_duplicates() {
        let dir = temp_dir("placeholders");
        let first_path = dir.join("a").join("Track01.flac");
        let second_path = dir.join("b").join("Track01.flac");
        write_file(&first_path);
        write_file(&second_path);

        let first = track(first_path.clone(), "Track01", 0);
        let second = track(second_path.clone(), "Track01", 0);

        assert!(!is_duplicate_track(&first, &second));
        // Тот же файл, даже placeholder, дубликатом считается.
        assert!(is_duplicate_track(&first, &track(first_path, "Track01", 0)));
    }

    #[test]
    fn same_real_file_with_dot_component_is_duplicate() {
        let dir = temp_dir("dot");
        let path = dir.join("Track.wav");
        write_file(&path);
        let dotted = dir.join(".").join("Track.wav");

        assert!(same_file_path(&path, &dotted));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn same_real_file_with_case_variant_is_duplicate() {
        let dir = temp_dir("case");
        let path = dir.join("CaseTrack.wav");
        write_file(&path);
        let lower = dir.join("casetrack.wav");

        assert!(same_file_path(&path, &lower));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn same_real_file_with_forward_slashes_is_duplicate() {
        let dir = temp_dir("slashes");
        let path = dir.join("SlashTrack.wav");
        write_file(&path);
        let forward = PathBuf::from(path.to_string_lossy().replace('\\', "/"));

        assert!(same_file_path(&path, &forward));
    }

    #[test]
    fn real_tracks_with_same_metadata_stay_deduplicated() {
        let dir = temp_dir("metadata");
        let first_path = dir.join("first.wav");
        let second_path = dir.join("second.wav");
        write_file(&first_path);
        write_file(&second_path);

        let first = track(first_path, "Song", 180);
        let second = track(second_path, "Song", 180);
        assert!(is_duplicate_track(&first, &second));
    }

    #[test]
    fn real_tracks_with_different_duration_are_not_duplicates() {
        let dir = temp_dir("duration");
        let first_path = dir.join("first.wav");
        let second_path = dir.join("second.wav");
        write_file(&first_path);
        write_file(&second_path);

        assert!(!is_duplicate_track(
            &track(first_path, "Song", 180),
            &track(second_path, "Song", 181)
        ));
    }

    #[test]
    fn downloaded_track_is_added_once_and_missing_path_is_cleared() {
        let dir = temp_dir("download_add");
        let path = dir.join("Downloaded.m4a");
        write_file(&path);

        let mut tracks = Vec::new();
        let mut missing = vec![path.clone()];
        let added = push_downloaded_track(
            &mut tracks,
            &mut missing,
            track(path.clone(), "Downloaded", 120),
        );

        assert!(added);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].path, path);
        assert!(missing.is_empty(), "путь больше не недоступен");

        // Повторное добавление того же файла — не дубликат записи.
        let duplicate = push_downloaded_track(
            &mut tracks,
            &mut missing,
            track(path, "Downloaded", 120),
        );
        assert!(!duplicate);
        assert_eq!(tracks.len(), 1);
    }

    #[test]
    fn downloaded_track_with_same_metadata_is_not_added_twice() {
        let dir = temp_dir("download_metadata");
        let first_path = dir.join("first.m4a");
        let second_path = dir.join("second.m4a");
        write_file(&first_path);
        write_file(&second_path);

        let mut tracks = vec![track(first_path, "Song", 180)];
        let mut missing = Vec::new();

        let added = push_downloaded_track(
            &mut tracks,
            &mut missing,
            track(second_path, "Song", 180),
        );

        assert!(!added);
        assert_eq!(tracks.len(), 1);
    }
}
