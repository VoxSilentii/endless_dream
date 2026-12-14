//! Логика воспроизведения: выбор следующего трека, повтор и обработка ошибок.
//!
//! Модуль — потомок `ui`, поэтому имеет доступ к приватным полям
//! `MusicPlayerApp`. Наружу методы открыты только для родительского модуля.

use super::{MusicPlayerApp, PlayMode};
use crate::audio::{AudioCommand, AudioState};
use crate::i18n::tr;
use std::time::{Duration, Instant};

/// Сколько последовательных неудачных запусков допускается, прежде чем
/// плеер остановится и будет ждать действия пользователя.
///
/// Пятый подряд fatal-отказ уже приводит к Stop: шестой запуск не делается.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Минимальное время, в течение которого fatal-ошибка остаётся на экране,
/// прежде чем плеер переключит трек или остановится.
const MIN_FATAL_ERROR_DISPLAY: Duration = Duration::from_secs(2);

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
    /// Плеер уже остановлен — ждём действия пользователя.
    Wait,
    /// Запустить следующий трек; счётчик уже увеличен.
    Advance(usize),
    /// Остановиться и снять залипший fatal-флаг.
    Stop { too_many: bool },
}

/// Счётчик последовательных неудачных запусков.
///
/// Сброс вынесен в отдельный тип, чтобы он происходил только при
/// подтверждённом воспроизведении или явном действии пользователя, а не
/// просто потому, что в очередном кадре нет ошибки.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct ErrorStreak {
    consecutive: u32,
    /// Достигнут лимит: ждём действия пользователя и не даём сырому тексту
    /// ошибки перезаписать сообщение о лимите.
    limit_reached: bool,
    /// Остановка уже выполнена (по лимиту или из-за конца плейлиста).
    stopped: bool,
    /// Когда текущая fatal-ошибка впервые попала в обработку UI.
    error_visible_since: Option<Instant>,
}

impl ErrorStreak {
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }

    /// Явный запуск пользователем: Play, Next, Prev или двойной клик по
    /// таблице. Все эти точки входа должны одинаково начинать серию заново.
    pub(super) fn on_manual_start(&mut self) {
        self.reset();
    }

    /// true, если сейчас показывается сообщение о лимите ошибок.
    pub(super) fn limit_reached(&self) -> bool {
        self.limit_reached
    }

    /// Подтверждённое воспроизведение сбрасывает серию. После остановки
    /// автоматического сброса нет: нужно явное действие пользователя.
    fn on_tick(&mut self, confirmed_playback: bool) {
        if !self.stopped && confirmed_playback {
            self.reset();
        }
    }

    /// Учитывает очередной fatal-отказ.
    fn on_fatal_error(
        &mut self,
        current: Option<usize>,
        tracks_len: usize,
        mode: PlayMode,
    ) -> ErrorDecision {
        if self.stopped {
            return ErrorDecision::Wait;
        }

        let failures = self.consecutive.saturating_add(1);
        if failures >= MAX_CONSECUTIVE_FAILURES {
            self.consecutive = MAX_CONSECUTIVE_FAILURES;
            self.stopped = true;
            self.limit_reached = true;
            return ErrorDecision::Stop { too_many: true };
        }

        match current.and_then(|index| next_track_after_finish(index, tracks_len, mode)) {
            Some(next) => {
                self.consecutive = failures;
                ErrorDecision::Advance(next)
            }
            None => {
                // Переключаться некуда: это не серия ошибок, а конец
                // плейлиста. Сырой текст ошибки остаётся в статусе.
                self.consecutive = failures;
                self.stopped = true;
                ErrorDecision::Stop { too_many: false }
            }
        }
    }

    /// Не позволяет заменить fatal-ошибку следующей информацией раньше,
    /// чем она простоит на экране `MIN_FATAL_ERROR_DISPLAY`.
    fn on_fatal_error_after(
        &mut self,
        current: Option<usize>,
        tracks_len: usize,
        mode: PlayMode,
        now: Instant,
    ) -> ErrorDecision {
        let since = *self.error_visible_since.get_or_insert(now);
        if now.saturating_duration_since(since) < MIN_FATAL_ERROR_DISPLAY {
            return ErrorDecision::Wait;
        }
        self.on_fatal_error(current, tracks_len, mode)
    }

    fn clear_error_display(&mut self) {
        self.error_visible_since = None;
    }

    #[cfg(test)]
    fn consecutive(&self) -> u32 {
        self.consecutive
    }
}

/// Реальное подтверждение воспроизведения, а не просто отправленная команда
/// Play: аудиопоток уже открыл трек (is_playing) либо подтвердил прогресс
/// позицией/естественным окончанием.
fn playback_is_confirmed(state: &AudioState) -> bool {
    state.error.is_none() && (state.is_playing || state.finished || state.position > Duration::ZERO)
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
        self.error_streak.clear_error_display();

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
        self.error_streak.on_manual_start();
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
            match self.error_streak.on_fatal_error_after(
                self.current_track,
                self.tracks.len(),
                self.play_mode,
                Instant::now(),
            ) {
                // Плеер уже остановлен (или ошибка ещё не показана 2 секунды) —
                // ждём, не меняя строку информации.
                ErrorDecision::Wait => return,
                ErrorDecision::Advance(next_index) => {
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
                    self.audio.send(AudioCommand::Stop);
                    return;
                }
            }
        } else {
            self.error_streak.clear_error_display();
        }

        // Счётчик сбрасывается только подтверждённым воспроизведением, а не
        // отсутствием ошибки в кадре: иначе медленный отказ успевал бы
        // обнулить серию и обойти предохранитель.
        self.error_streak
            .on_tick(playback_is_confirmed(audio_state));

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
        ErrorDecision, ErrorStreak, MAX_CONSECUTIVE_FAILURES, PlayMode, next_track_after_finish,
        playback_is_confirmed,
    };
    use crate::audio::AudioState;
    use std::time::{Duration, Instant};

    fn advance_with(
        streak: &mut ErrorStreak,
        current: usize,
        tracks_len: usize,
        mode: PlayMode,
    ) -> Option<usize> {
        match streak.on_fatal_error(Some(current), tracks_len, mode) {
            ErrorDecision::Advance(next) => Some(next),
            other => panic!("ожидался Advance, получено {other:?}"),
        }
    }

    fn stop_with(
        streak: &mut ErrorStreak,
        current: usize,
        tracks_len: usize,
        mode: PlayMode,
    ) -> bool {
        match streak.on_fatal_error(Some(current), tracks_len, mode) {
            ErrorDecision::Stop { too_many } => too_many,
            other => panic!("ожидался Stop, получено {other:?}"),
        }
    }

    #[test]
    fn fatal_error_is_not_replaced_before_two_seconds() {
        let start = Instant::now();
        let mut streak = ErrorStreak::default();

        // Ошибка в начале/середине очереди: до 2 секунд переключения нет.
        assert_eq!(
            streak.on_fatal_error_after(Some(0), 3, PlayMode::Normal, start),
            ErrorDecision::Wait
        );
        assert_eq!(
            streak.on_fatal_error_after(
                Some(0),
                3,
                PlayMode::Normal,
                start + Duration::from_millis(500)
            ),
            ErrorDecision::Wait
        );
        assert_eq!(
            streak.on_fatal_error_after(
                Some(0),
                3,
                PlayMode::Normal,
                start + Duration::from_millis(1999)
            ),
            ErrorDecision::Wait
        );
        assert_eq!(streak.consecutive(), 0);

        // Ровно через 2 секунды обычное переключение продолжается.
        assert_eq!(
            streak.on_fatal_error_after(Some(0), 3, PlayMode::Normal, start + Duration::from_secs(2)),
            ErrorDecision::Advance(1)
        );
        assert_eq!(streak.consecutive(), 1);

        // Последний трек: ошибка тоже не заменяется автором/Stop раньше 2 секунд.
        let last_start = Instant::now();
        let mut last = ErrorStreak::default();
        assert_eq!(
            last.on_fatal_error_after(Some(2), 3, PlayMode::Normal, last_start),
            ErrorDecision::Wait
        );
        assert_eq!(
            last.on_fatal_error_after(
                Some(2),
                3,
                PlayMode::Normal,
                last_start + Duration::from_millis(1500)
            ),
            ErrorDecision::Wait
        );
        assert_eq!(
            last.on_fatal_error_after(
                Some(2),
                3,
                PlayMode::Normal,
                last_start + Duration::from_secs(2)
            ),
            ErrorDecision::Stop { too_many: false }
        );
    }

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
    fn five_fast_failures_stop_before_sixth_launch() {
        let mut streak = ErrorStreak::default();
        let mut current = 0;

        // Первые четыре отказа переключают на следующий трек.
        for failure in 1..MAX_CONSECUTIVE_FAILURES {
            let next = advance_with(&mut streak, current, 10, PlayMode::Normal)
                .expect("до лимита должен быть следующий трек");
            assert_eq!(streak.consecutive(), failure);
            current = next;
        }

        // Пятый отказ останавливает плеер, шестой запуск не выполняется.
        assert!(stop_with(&mut streak, current, 10, PlayMode::Normal));
        assert_eq!(streak.consecutive(), MAX_CONSECUTIVE_FAILURES);
        assert!(streak.limit_reached());
        assert_eq!(
            streak.on_fatal_error(Some(current), 10, PlayMode::Normal),
            ErrorDecision::Wait
        );
    }

    #[test]
    fn slow_failures_are_not_reset_by_idle_frames() {
        let mut streak = ErrorStreak::default();
        let mut current = 0;

        for failure in 1..MAX_CONSECUTIVE_FAILURES {
            current = advance_with(&mut streak, current, 10, PlayMode::Normal)
                .expect("до лимита должен быть следующий трек");

            // Много кадров без ошибки и без подтверждённого воспроизведения:
            // медленный отказ не должен обнулять серию.
            for _ in 0..200 {
                streak.on_tick(false);
            }
            assert_eq!(streak.consecutive(), failure);
        }

        assert!(stop_with(&mut streak, current, 10, PlayMode::Normal));
        assert!(streak.limit_reached());
    }

    #[test]
    fn confirmed_playback_resets_error_streak() {
        let mut streak = ErrorStreak::default();
        let current = advance_with(&mut streak, 0, 10, PlayMode::Normal).unwrap();
        advance_with(&mut streak, current, 10, PlayMode::Normal);
        assert_eq!(streak.consecutive(), 2);

        // Реальный старт/прогресс воспроизведения сбрасывает серию.
        streak.on_tick(true);
        assert_eq!(streak.consecutive(), 0);
        assert!(!streak.limit_reached());

        // Следующий отказ снова считается первым.
        advance_with(&mut streak, 0, 10, PlayMode::Normal);
        assert_eq!(streak.consecutive(), 1);
    }

    #[test]
    fn playback_confirmation_requires_real_progress() {
        let mut state = AudioState::default();
        // Команда Play отправлена, но аудиопоток ещё не открыл трек.
        assert!(!playback_is_confirmed(&state));

        state.is_playing = true;
        assert!(playback_is_confirmed(&state));

        state.is_playing = false;
        state.position = Duration::from_millis(1);
        assert!(playback_is_confirmed(&state));

        state.position = Duration::ZERO;
        state.finished = true;
        assert!(playback_is_confirmed(&state));

        state.finished = false;
        state.error = Some("ошибка".to_string());
        state.error_is_fatal = true;
        assert!(!playback_is_confirmed(&state));
    }

    #[test]
    fn stop_waits_for_user_and_ignores_stale_progress() {
        let mut streak = ErrorStreak::default();
        // Конец Normal-плейлиста: Stop без достижения лимита.
        assert!(!stop_with(&mut streak, 2, 3, PlayMode::Normal));

        // Даже если в кадре случайно окажется старый признак прогресса,
        // после Stop автоматического сброса нет.
        streak.on_tick(true);
        assert_eq!(streak.consecutive(), 1);
        assert_eq!(
            streak.on_fatal_error(Some(2), 3, PlayMode::Normal),
            ErrorDecision::Wait
        );
    }

    #[test]
    fn manual_start_resets_after_stop() {
        // Play, Next, Prev и двойной клик по таблице вызывают этот метод.
        let mut streak = ErrorStreak::default();
        let mut current = 0;
        for _ in 1..MAX_CONSECUTIVE_FAILURES {
            current = advance_with(&mut streak, current, 10, PlayMode::Normal).unwrap();
        }
        assert!(stop_with(&mut streak, current, 10, PlayMode::Normal));
        assert!(streak.limit_reached());

        streak.on_manual_start();
        assert_eq!(streak.consecutive(), 0);
        assert!(!streak.limit_reached());

        // После ручного сброса снова работает обычное переключение.
        let next = advance_with(&mut streak, 0, 10, PlayMode::Normal).unwrap();
        assert_eq!(next, 1);
        assert_eq!(streak.consecutive(), 1);
    }

    #[test]
    fn repeat_all_stops_after_five_failures() {
        let mut streak = ErrorStreak::default();
        let mut current = 2;
        let tracks_len = 3;

        for failure in 1..MAX_CONSECUTIVE_FAILURES {
            let next = advance_with(&mut streak, current, tracks_len, PlayMode::RepeatAll)
                .expect("RepeatAll должен переходить к следующему треку");
            assert_eq!(next, (current + 1) % tracks_len);
            current = next;
            assert_eq!(streak.consecutive(), failure);
        }

        assert!(stop_with(
            &mut streak,
            current,
            tracks_len,
            PlayMode::RepeatAll
        ));
        assert_eq!(streak.consecutive(), MAX_CONSECUTIVE_FAILURES);
    }

    #[test]
    fn repeat_one_stops_after_five_failures() {
        let mut streak = ErrorStreak::default();
        let current = 1;

        for failure in 1..MAX_CONSECUTIVE_FAILURES {
            let next = advance_with(&mut streak, current, 3, PlayMode::RepeatOne)
                .expect("RepeatOne должен повторять тот же трек");
            assert_eq!(next, current);
            assert_eq!(streak.consecutive(), failure);
        }

        assert!(stop_with(&mut streak, current, 3, PlayMode::RepeatOne));
        assert_eq!(streak.consecutive(), MAX_CONSECUTIVE_FAILURES);
    }

    #[test]
    fn normal_stops_at_playlist_end_before_limit() {
        let mut streak = ErrorStreak::default();
        assert!(!stop_with(&mut streak, 2, 3, PlayMode::Normal));
        assert_eq!(streak.consecutive(), 1);
        assert!(!streak.limit_reached());

        // Остановка уже выполнена — ждём действия пользователя.
        assert_eq!(
            streak.on_fatal_error(Some(2), 3, PlayMode::Normal),
            ErrorDecision::Wait
        );
    }

    #[test]
    fn limit_notice_suppresses_raw_error_text() {
        let mut streak = ErrorStreak::default();
        let mut current = 0;
        for _ in 1..MAX_CONSECUTIVE_FAILURES {
            current = advance_with(&mut streak, current, 10, PlayMode::Normal).unwrap();
        }
        assert!(stop_with(&mut streak, current, 10, PlayMode::Normal));
        assert!(streak.limit_reached());

        streak.reset();
        assert!(!streak.limit_reached());

        // Остановка из-за конца плейлиста не включает защиту текста:
        // пользователь должен увидеть исходную ошибку.
        let mut end_streak = ErrorStreak::default();
        assert!(!stop_with(&mut end_streak, 2, 3, PlayMode::Normal));
        assert!(!end_streak.limit_reached());
    }
}
