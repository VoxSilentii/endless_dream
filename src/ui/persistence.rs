//! Сохранение состояния плеера и инварианты вокруг восстановления.
//!
//! Модуль — потомок `ui`, поэтому видит приватные поля `MusicPlayerApp`.
//! `last_saved_signature` намеренно остаётся полем приложения: подпись
//! описывает именно последнее успешное сохранение этого экземпляра.

use super::MusicPlayerApp;
use crate::library::Track;
use crate::state::{self, SavedState};
use std::path::{Path, PathBuf};

/// Настройки, попадающие в state.json вместе с путями плейлиста.
struct SavedSettings<'a> {
    tray_enabled: bool,
    volume: f32,
    ui_scale: f32,
    last_opened_dir: Option<&'a Path>,
}

/// Собирает снимок для записи на диск.
///
/// `None`, пока идёт восстановление: `tracks` содержит только часть
/// плейлиста, и запись урезала бы `track_paths` в state.json. Чистая
/// функция — инвариант проверяется тестом без `MusicPlayerApp`.
fn snapshot_for_save(
    restore_in_progress: bool,
    tracks: &[Track],
    missing_paths: &[PathBuf],
    settings: SavedSettings<'_>,
) -> Option<SavedState> {
    if restore_in_progress {
        return None;
    }

    let mut track_paths: Vec<PathBuf> = tracks.iter().map(|track| track.path.clone()).collect();
    // Недоступные сейчас файлы (отключённый диск, сеть) дописываем в
    // конец: иначе первое же сохранение вычистит их из плейлиста.
    track_paths.extend(missing_paths.iter().cloned());

    Some(SavedState {
        track_paths,
        tray_enabled: settings.tray_enabled,
        volume: settings.volume,
        ui_scale: settings.ui_scale,
        last_opened_dir: settings.last_opened_dir.map(Path::to_path_buf),
    })
}

/// Хэш снимка состояния — чтобы не писать на диск без необходимости.
fn state_signature(snapshot: &SavedState) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    for path in &snapshot.track_paths {
        path.hash(&mut hasher);
    }
    snapshot.tray_enabled.hash(&mut hasher);
    snapshot.volume.to_bits().hash(&mut hasher);
    snapshot.ui_scale.to_bits().hash(&mut hasher);
    // Без этого смена только last_opened_dir не считалась изменением,
    // и save_state_if_changed() молча ничего не писал.
    snapshot.last_opened_dir.hash(&mut hasher);
    hasher.finish()
}

impl MusicPlayerApp {
    /// Текущее состояние приложения в виде структуры для сохранения.
    fn saved_state_snapshot(&self) -> Option<SavedState> {
        snapshot_for_save(
            self.restore_receiver.is_some(),
            &self.tracks,
            &self.missing_playlist_paths,
            SavedSettings {
                tray_enabled: self.tray_enabled,
                volume: self.volume,
                ui_scale: self.ui_scale,
                last_opened_dir: self.last_opened_dir.as_deref(),
            },
        )
    }

    /// Безусловно сохраняет состояние. Не паникует при ошибке I/O — только
    /// логирует в stderr. Используется в Drop, при сворачивании в трей и
    /// при выходе через меню трея.
    pub(super) fn save_state_now(&mut self) {
        // Пока восстановление не закончено, `tracks` — только часть
        // прошлого плейлиста; запись затёрла бы остаток (старый state.json
        // в этом случае цел, это лучше частичного списка).
        let Some(snapshot) = self.saved_state_snapshot() else {
            return;
        };
        let signature = state_signature(&snapshot);

        if let Err(error) = state::save_state(&snapshot) {
            eprintln!("Не удалось сохранить состояние плеера: {error}");
            return;
        }

        self.last_saved_signature = signature;
    }

    /// Сохраняет, только если состояние изменилось с прошлого раза.
    /// Вызывается периодически (раз в ~30 сек) из `fn ui`.
    pub(super) fn save_state_if_changed(&mut self) {
        let Some(snapshot) = self.saved_state_snapshot() else {
            return;
        };
        if state_signature(&snapshot) == self.last_saved_signature {
            return;
        }
        self.save_state_now();
    }
}

#[cfg(test)]
mod tests {
    use super::{SavedSettings, snapshot_for_save, state_signature};
    use crate::library::Track;
    use std::path::PathBuf;
    use std::time::Duration;

    fn track(path: &str) -> Track {
        Track {
            path: PathBuf::from(path),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration: Duration::ZERO,
            replay_gain: 1.0,
        }
    }

    fn settings() -> SavedSettings<'static> {
        SavedSettings {
            tray_enabled: false,
            volume: 0.7,
            ui_scale: 1.0,
            last_opened_dir: None,
        }
    }

    /// Пока идёт восстановление, снимка нет: иначе частичный `tracks`
    /// урезал бы track_paths в state.json.
    #[test]
    fn restore_in_progress_blocks_snapshot() {
        let tracks = vec![track("a.mp3")];
        let missing = vec![PathBuf::from("b.mp3")];

        assert!(snapshot_for_save(true, &tracks, &missing, settings()).is_none());
    }

    /// Вне восстановления недоступные файлы сохраняются вместе с текущими.
    #[test]
    fn snapshot_keeps_restored_and_missing_paths() {
        let tracks = vec![track("a.mp3")];
        let missing = vec![PathBuf::from("b.mp3")];

        let snapshot = snapshot_for_save(false, &tracks, &missing, settings())
            .expect("снимок должен собираться вне восстановления");
        assert_eq!(
            snapshot.track_paths,
            vec![PathBuf::from("a.mp3"), PathBuf::from("b.mp3")]
        );
    }

    #[test]
    fn signature_changes_with_last_opened_dir() {
        let mut first = snapshot_for_save(false, &[], &[], settings()).unwrap();
        let mut second = snapshot_for_save(false, &[], &[], settings()).unwrap();
        first.last_opened_dir = None;
        second.last_opened_dir = Some(PathBuf::from("/music"));

        assert_ne!(state_signature(&first), state_signature(&second));
    }
}
