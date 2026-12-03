//! Логика воспроизведения: выбор следующего трека, повтор и обработка ошибок.
//!
//! Модуль — потомок `ui`, поэтому имеет доступ к приватным полям
//! `MusicPlayerApp`. Наружу методы открыты только для родительского модуля.

use super::{MusicPlayerApp, PlayMode};
use crate::audio::{AudioCommand, AudioState};
use crate::i18n::tr;
use std::time::{Duration, Instant};

/// Сколько треков подряд могут завершиться фатальной ошибкой, прежде чем
/// плеер остановится и будет ждать действия пользователя.
const MAX_CONSECUTIVE_ERRORS: u32 = 5;

/// Куда переключиться после естественного окончания трека.
///
/// `None` — переключаться некуда (последний трек в `Normal`).
/// Чистая функция: не трогает ни `self`, ни аудио, поэтому её поведение
/// можно проверить без egui.
fn next_track_after_finish(current: usize, tracks_len: usize, mode: PlayMode) -> Option<usize> {
    if tracks_len == 0 || current >= tracks_len {
        return None;
    }

    match mode {
        PlayMode::RepeatOne => Some(current),
        PlayMode::RepeatAll => Some((current + 1) % tracks_len),
        PlayMode::Normal => (current + 1 < tracks_len).then_some(current + 1),
    }
}

/// Что делать при фатальной ошибке текущего трека.
#[derive(Debug, PartialEq, Eq)]
enum ErrorDecision {
    /// Лимит ошибок уже превышен — ждём действия пользователя.
    Wait,
    /// Запустить следующий трек; вызывающий увеличивает `error_streak`.
    Advance(usize),
    /// Остановиться и снять залипший fatal-флаг.
    Stop { too_many: bool },
}

fn decide_on_error(
    current: Option<usize>,
    tracks_len: usize,
    mode: PlayMode,
    error_streak: u32,
) -> ErrorDecision {
    if error_streak > MAX_CONSECUTIVE_ERRORS {
        return ErrorDecision::Wait;
    }
    if error_streak == MAX_CONSECUTIVE_ERRORS {
        return ErrorDecision::Stop { too_many: true };
    }

    match current.and_then(|index| next_track_after_finish(index, tracks_len, mode)) {
        Some(next) => ErrorDecision::Advance(next),
        None => ErrorDecision::Stop { too_many: false },
    }
}

impl MusicPlayerApp {
    /// Воспроизведение трека по индексу.
    ///
    /// Файлы здесь не читаются: обложку отдаёт ленивый кэш `cover_textures`,
    /// иначе чтение тегов на UI-потоке подвешивало окно на больших файлах.
    pub(super) fn play_track(&mut self, index: usize) {
        if index >= self.tracks.len() {
            return;
        }

        let path = self.tracks[index].path.clone();
        let fallback_duration = self.tracks[index].duration;
        let replay_gain = self.tracks[index].replay_gain;

        self.current_track = Some(index);
        self.selected_track = Some(index);

        self.seek_value = 0.0;
        self.seek_dragging = false;
        self.last_track_switch = Instant::now();

        self.audio.send(AudioCommand::Play {
            path,
            fallback_duration,
            replay_gain,
        });
    }

    /// Следующий трек (ручное нажатие — всегда зацикливается, независимо
    /// от play_mode; режим повтора влияет только на авто-переключение).
    pub(super) fn next_track(&mut self) {
        if self.tracks.is_empty() {
            return;
        }

        let next_index = match self.current_track {
            Some(index) if index + 1 < self.tracks.len() => index + 1,
            Some(_) => 0,
            None => 0,
        };

        self.play_track(next_index);
    }

    /// Предыдущий трек.
    pub(super) fn prev_track(&mut self) {
        if self.tracks.is_empty() {
            return;
        }

        let prev_index = match self.current_track {
            Some(0) => self.tracks.len() - 1,
            Some(index) => index - 1,
            None => 0,
        };

        self.play_track(prev_index);
    }

    /// Play/Pause — единая точка входа для кнопки в панели, горячей клавиши,
    /// меню трея и всплывающей панели. Иначе четыре копии одной логики
    /// расходились бы при изменениях.
    pub(super) fn play_pause(&mut self, audio_state: &AudioState) {
        self.error_streak = 0;
        if audio_state.is_playing {
            self.audio.send(AudioCommand::Pause);
        } else if audio_state.is_paused {
            self.audio.send(AudioCommand::Resume);
        } else if let Some(index) = self.selected_track {
            self.play_track(index);
        } else if !self.tracks.is_empty() {
            self.play_track(0);
        }
    }

    /// Вызывается, когда трек доиграл до конца сам по себе (не вручную).
    /// В отличие от next_track() учитывает режим повтора.
    ///
    /// `false` — переключать некуда (последний трек в Normal): вызывающий
    /// код снимает залипшее состояние `finished`/`error`.
    fn advance_after_finish(&mut self) -> bool {
        let Some(index) = self.current_track else {
            return false;
        };

        match next_track_after_finish(index, self.tracks.len(), self.play_mode) {
            Some(next_index) => {
                self.play_track(next_index);
                true
            }
            None => {
                // Последний трек в Normal-режиме — останавливаемся.
                self.status = tr("Playlist finished", "Плейлист закончен").to_string();
                false
            }
        }
    }

    /// Проверяем, что текущий трек доиграл, и при необходимости переключаем.
    ///
    /// Основной сигнал — `audio_state.finished`: sink действительно опустел.
    /// Это работает и для треков, у которых длительность неизвестна или 0.
    pub(super) fn check_track_finished(&mut self, audio_state: &AudioState) {
        if self.last_track_switch.elapsed() < Duration::from_millis(250) {
            return;
        }
        if self.current_track.is_none() {
            return;
        }

        // Ошибки декодирования обрабатываем отдельно: иначе битый плейлист
        // в RepeatAll будет бесконечно перезапускаться на каждом кадре.
        // Перемотка тоже пишет `error`, но переключать из-за неё трек нельзя.
        if audio_state.error.is_some() && audio_state.error_is_fatal {
            match decide_on_error(
                self.current_track,
                self.tracks.len(),
                self.play_mode,
                self.error_streak,
            ) {
                // Уже остановились после серии ошибок — ждём действия пользователя.
                ErrorDecision::Wait => return,
                ErrorDecision::Advance(next_index) => {
                    self.error_streak += 1;
                    self.play_track(next_index);
                    return;
                }
                ErrorDecision::Stop { too_many } => {
                    // Переключать некуда или ошибок слишком много: сообщаем один
                    // раз и снимаем залипший fatal-флаг через Stop, иначе эта
                    // ветка будет срабатывать на каждом кадре.
                    self.status = if too_many {
                        tr(
                            "Too many errors in a row — playback stopped",
                            "Слишком много ошибок подряд — воспроизведение остановлено",
                        )
                        .to_string()
                    } else {
                        audio_state.error.clone().unwrap_or_else(|| {
                            tr("Playback stopped", "Воспроизведение остановлено").to_string()
                        })
                    };
                    self.error_streak = MAX_CONSECUTIVE_ERRORS + 1;
                    self.audio.send(AudioCommand::Stop);
                    return;
                }
            }
        }
        self.error_streak = 0;

        if audio_state.finished {
            if !self.advance_after_finish() {
                // Плейлист закончился: снимаем залипший `finished`,
                // иначе автопереход срабатывал бы и дальше.
                self.audio.send(AudioCommand::Stop);
            }
            return;
        }

        // Резервная проверка по позиции: на случай, если сигнал `finished`
        // не дошёл, но позиция уже упёрлась в длительность.
        let fallback_duration = self
            .current_track
            .and_then(|index| self.tracks.get(index))
            .map(|track| track.duration)
            .unwrap_or(Duration::ZERO);
        let duration = if audio_state.duration > Duration::ZERO {
            audio_state.duration
        } else {
            fallback_duration
        };
        let duration_secs = duration.as_secs_f32();
        if duration_secs <= 0.0 {
            return;
        }

        let finished = !audio_state.is_playing
            && !audio_state.is_paused
            && audio_state.position.as_secs_f32() >= duration_secs - 0.5;

        if finished {
            // `finished` здесь false, снимать нечего: просто дублируем
            // обработку на случай, если сигнал от аудиопотока не дошёл.
            self.advance_after_finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ErrorDecision, MAX_CONSECUTIVE_ERRORS, PlayMode, decide_on_error, next_track_after_finish,
    };

    #[test]
    fn finish_advances_according_to_mode() {
        assert_eq!(next_track_after_finish(0, 3, PlayMode::Normal), Some(1));
        assert_eq!(next_track_after_finish(2, 3, PlayMode::Normal), None);
        assert_eq!(next_track_after_finish(2, 3, PlayMode::RepeatAll), Some(0));
        assert_eq!(next_track_after_finish(1, 3, PlayMode::RepeatOne), Some(1));
    }

    #[test]
    fn finish_handles_empty_and_stale_index() {
        assert_eq!(next_track_after_finish(0, 0, PlayMode::RepeatAll), None);
        assert_eq!(next_track_after_finish(5, 3, PlayMode::RepeatAll), None);
    }

    #[test]
    fn error_streak_limits_retries() {
        assert_eq!(
            decide_on_error(Some(0), 3, PlayMode::Normal, 0),
            ErrorDecision::Advance(1)
        );
        assert_eq!(
            decide_on_error(Some(2), 3, PlayMode::Normal, 0),
            ErrorDecision::Stop { too_many: false }
        );
        assert_eq!(
            decide_on_error(Some(0), 3, PlayMode::RepeatOne, 0),
            ErrorDecision::Advance(0)
        );
        assert_eq!(
            decide_on_error(Some(2), 3, PlayMode::RepeatAll, 0),
            ErrorDecision::Advance(0)
        );
        assert_eq!(
            decide_on_error(Some(0), 3, PlayMode::Normal, MAX_CONSECUTIVE_ERRORS),
            ErrorDecision::Stop { too_many: true }
        );
        assert_eq!(
            decide_on_error(Some(0), 3, PlayMode::Normal, MAX_CONSECUTIVE_ERRORS + 1),
            ErrorDecision::Wait
        );
    }
}
