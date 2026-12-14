use rodio::source::SeekError;
use rodio::{Decoder, OutputStream, Sink, Source};

use crate::i18n::tr;
use crate::m4a::{M4aSource, handles_extension};
use crate::state::DEFAULT_VOLUME;

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

/// Границы линейного ReplayGain, синхронизированные с
/// `library::parse_replay_gain` (dB ограничен -20..+20 → 0.1..10.0).
const MIN_TRACK_GAIN: f32 = 0.1;
const MAX_TRACK_GAIN: f32 = 10.0;

/// Приводит ReplayGain к безопасному линейному коэффициенту.
///
/// `library` уже ограничивает dB, но значение приходит из UI-потока:
/// NaN, бесконечность и выход за диапазон не должны попасть в `Sink`.
fn sanitize_track_gain(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(MIN_TRACK_GAIN, MAX_TRACK_GAIN)
    } else {
        1.0
    }
}

/// ReplayGain текущего трека.
///
/// Отдельный тип, чтобы инвариант «gain сбрасывается перед новым Play и не
/// переживает Stop» был явным и тестируемым: если файл не откроется, в поле
/// останется нейтральный 1.0, а не коррекция предыдущего трека.
#[derive(Debug)]
struct TrackGain {
    value: f32,
}

impl TrackGain {
    fn new() -> Self {
        Self { value: 1.0 }
    }

    /// Сбрасывает коррекцию перед открытием нового трека.
    fn reset(&mut self) {
        self.value = 1.0;
    }

    /// Применяет тег и возвращает итоговый коэффициент для `Sink`.
    fn apply(&mut self, replay_gain: f32) -> f32 {
        self.value = sanitize_track_gain(replay_gain);
        self.value
    }

    fn value(&self) -> f32 {
        self.value
    }
}

/// Блокирует аудиосостояние через общий `lock_or_log!`.
///
/// Отдельная обёртка оставлена только ради типа: вызывающие не должны
/// заботиться об имени в логе, а `AudioState` всегда пишется одинаково.
fn lock_state(state: &Mutex<AudioState>) -> Option<MutexGuard<'_, AudioState>> {
    lock_or_log!(state, "Аудиосостояние")
}

/// Команды аудиопотоку.
#[derive(Debug)]
pub enum AudioCommand {
    Play {
        path: PathBuf,
        /// Длительность из тегов — используется, если декодер не смог
        /// определить её сам (для многих MP3 `total_duration()` равен None).
        fallback_duration: Duration,
        /// Линейный коэффициент ReplayGain (1.0 — тега нет). Применяется
        /// только к этому треку: пользовательская громкость остаётся в
        /// `AudioState.volume` и не умножается на gain.
        replay_gain: f32,
    },
    Pause,
    Resume,
    Stop,
    Seek(Duration),
    SetVolume(f32),
}

/// Состояние воспроизведения.
#[derive(Clone, Debug)]
pub struct AudioState {
    pub is_playing: bool,
    pub is_paused: bool,
    pub position: Duration,
    pub duration: Duration,
    pub volume: f32,
    pub error: Option<String>,
    /// Текущий sink полностью опустел — трек действительно доиграл.
    /// В отличие от `position >= duration`, работает и при нулевой/неверной
    /// длительности.
    pub finished: bool,
    /// Ошибка относится к воспроизведению (Play/Sink), а не к перемотке.
    /// Только такие ошибки должны автоматически переключать трек.
    pub error_is_fatal: bool,
}

impl Default for AudioState {
    fn default() -> Self {
        Self {
            is_playing: false,
            is_paused: false,
            position: Duration::ZERO,
            duration: Duration::ZERO,
            volume: DEFAULT_VOLUME,
            error: None,
            finished: false,
            error_is_fatal: false,
        }
    }
}

/// Источник PCM для `Sink`: обычный декодер rodio или собственный M4A-поток.
///
/// M4A/MP4 идёт мимо `rodio::Decoder`, потому что rodio 0.19 не сообщает
/// Symphonia длину файла и падает на фрагментированных DASH-файлах.
enum DecodedSource {
    Rodio(Decoder<BufReader<File>>),
    M4a(M4aSource),
}

impl Iterator for DecodedSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        match self {
            Self::Rodio(decoder) => decoder.next(),
            Self::M4a(source) => source.next(),
        }
    }
}

impl Source for DecodedSource {
    fn current_frame_len(&self) -> Option<usize> {
        match self {
            Self::Rodio(decoder) => decoder.current_frame_len(),
            Self::M4a(source) => source.current_frame_len(),
        }
    }

    fn channels(&self) -> u16 {
        match self {
            Self::Rodio(decoder) => decoder.channels(),
            Self::M4a(source) => source.channels(),
        }
    }

    fn sample_rate(&self) -> u32 {
        match self {
            Self::Rodio(decoder) => decoder.sample_rate(),
            Self::M4a(source) => source.sample_rate(),
        }
    }

    fn total_duration(&self) -> Option<Duration> {
        match self {
            Self::Rodio(decoder) => decoder.total_duration(),
            Self::M4a(source) => source.total_duration(),
        }
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        match self {
            Self::Rodio(decoder) => decoder.try_seek(pos),
            Self::M4a(source) => source.try_seek(pos),
        }
    }
}

/// Управление аудио через канал.
/// OutputStream и Sink остаются исключительно в аудиопотоке.
pub struct AudioController {
    pub command_tx: Sender<AudioCommand>,
    pub state: Arc<Mutex<AudioState>>,
}

impl AudioController {
    pub fn new() -> Self {
        let (command_tx, command_rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(AudioState::default()));
        let thread_state = Arc::clone(&state);

        thread::spawn(move || {
            audio_thread(command_rx, thread_state);
        });

        Self { command_tx, state }
    }

    pub fn send(&self, command: AudioCommand) {
        if self.command_tx.send(command).is_err() {
            if let Some(mut state) = lock_state(&self.state) {
                state.error = Some(tr("Audio stream ended", "Аудиопоток завершился").to_string());
                state.error_is_fatal = true;
                state.is_playing = false;
                state.is_paused = false;
                state.finished = false;
            }
        }
    }

    pub fn get_state(&self) -> AudioState {
        lock_state(&self.state)
            .map(|state| state.clone())
            .unwrap_or_default()
    }
}

/// Аудиопоток. OutputStream не передаётся между потоками.
fn audio_thread(command_rx: Receiver<AudioCommand>, shared_state: Arc<Mutex<AudioState>>) {
    let (_stream, stream_handle) = match OutputStream::try_default() {
        Ok(output) => output,
        Err(err) => {
            if let Some(mut state) = lock_state(&shared_state) {
                state.error = Some(format!(
                    "{} {err}",
                    tr(
                        "Could not open audio device:",
                        "Не удалось открыть аудиоустройство:"
                    )
                ));
                state.error_is_fatal = true;
                state.is_playing = false;
                state.is_paused = false;
                state.finished = false;
            }
            return;
        }
    };

    let mut sink: Option<Sink> = None;
    let mut current_duration = Duration::ZERO;
    let mut volume = DEFAULT_VOLUME;
    // ReplayGain текущего трека. Храним отдельно от `volume`, иначе
    // `SetVolume` затирал бы коррекцию при первом движении слайдера.
    let mut track_gain = TrackGain::new();
    // Команды, отложенные коалесингом `Play` (см. `queue_command`).
    let mut pending: VecDeque<AudioCommand> = VecDeque::new();

    loop {
        // Сначала выполняем отложенные команды, потом читаем канал.
        let command = match pending.pop_front() {
            Some(command) => Some(command),
            None => match command_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(command) => {
                    queue_command(command, &command_rx, &mut pending);
                    pending.pop_front()
                }
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            },
        };

        if let Some(command) = command {
            match command {
                AudioCommand::Play {
                    path,
                    fallback_duration,
                    replay_gain,
                } => {
                    // Сбрасываем состояние прошлого трека сразу при получении
                    // команды, ещё до открытия файла: иначе UI успеет увидеть
                    // старое «играет»/«доиграл» и перескочить через трек,
                    // пока декодер только открывается.
                    if let Some(mut state) = lock_state(&shared_state) {
                        state.error = None;
                        state.error_is_fatal = false;
                        state.finished = false;
                        state.is_playing = false;
                        state.is_paused = false;
                        state.position = Duration::ZERO;
                        state.duration = fallback_duration;
                    }

                    if let Some(old_sink) = sink.take() {
                        old_sink.stop();
                    }
                    track_gain.reset();

                    // Большие файлы не открываем: Decoder::new/total_duration()
                    // умеют сканировать весь файл и блокировать аудиопоток
                    // навсегда — после этого не переключается ни один трек.
                    let file_size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    const MAX_PLAYABLE_SIZE: u64 = 100 * 1024 * 1024; // 100 MB
                    if file_size > MAX_PLAYABLE_SIZE {
                        // Фатальная ошибка: check_track_finished сам переключит
                        // на следующий трек (как при битом файле), поэтому
                        // слишком большие файлы автоматически пропускаются.
                        set_error(
                            &shared_state,
                            format!(
                                "{} ({} MB). {} 100 MB.",
                                tr("File is too large", "Файл слишком большой"),
                                file_size / 1024 / 1024,
                                tr("Maximum is", "Максимум")
                            ),
                        );
                        continue; // пропускаем этот Play, не открываем Decoder
                    }

                    // Любая ошибка на этом пути (файл не найден, битый формат,
                    // неподдерживаемый кодек) попадает в state.error, а не в panic.
                    match File::open(&path) {
                        Ok(file) => {
                            let extension = path
                                .extension()
                                .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
                                .unwrap_or_default();
                            // MP4/M4A Symphonia читает напрямую: rodio 0.19
                            // теряет длину файла и падает на DASH-фрагментах.
                            let decoded = if handles_extension(&extension) {
                                M4aSource::new(file, &extension)
                                    .map(DecodedSource::M4a)
                            } else {
                                Decoder::new(BufReader::new(file))
                                    .map(DecodedSource::Rodio)
                                    .map_err(|err| err.to_string())
                            };
                            match decoded {
                                Ok(source) => {
                                    // Приоритет у метаданных: rodio для VBR MP3
                                    // иногда отдаёт ненулевую, но неверную оценку.
                                    let decoder_duration =
                                        source.total_duration().filter(|d| !d.is_zero());
                                    let duration = if fallback_duration.is_zero() {
                                        decoder_duration.unwrap_or(Duration::ZERO)
                                    } else {
                                        fallback_duration
                                    };

                                    if let Some(decoder_duration) = decoder_duration {
                                        if !fallback_duration.is_zero()
                                            && decoder_duration.abs_diff(fallback_duration)
                                                > Duration::from_secs(1)
                                        {
                                            eprintln!(
                                                "Длительность '{}' расходится: метаданные {:?}, декодер {:?}",
                                                path.display(),
                                                fallback_duration,
                                                decoder_duration
                                            );
                                        }
                                    }

                                    match Sink::try_new(&stream_handle) {
                                        Ok(new_sink) => {
                                            // ReplayGain применяем только при
                                            // запуске трека и запоминаем, чтобы
                                            // SetVolume не сбрасывал коррекцию.
                                            let track_gain = track_gain.apply(replay_gain);
                                            new_sink.set_volume(volume * track_gain);
                                            new_sink.append(source);

                                            current_duration = duration;
                                            sink = Some(new_sink);

                                            if let Some(mut state) = lock_state(&shared_state) {
                                                state.is_playing = true;
                                                state.is_paused = false;
                                                state.position = Duration::ZERO;
                                                state.duration = duration;
                                                state.volume = volume;
                                                state.error = None;
                                                state.error_is_fatal = false;
                                                state.finished = false;
                                            }
                                        }
                                        Err(err) => {
                                            set_error(
                                                &shared_state,
                                                format!(
                                                    "{} {err}",
                                                    tr("Sink error:", "Ошибка Sink:")
                                                ),
                                            );
                                        }
                                    }
                                }
                                Err(err) => {
                                    let ext = path
                                        .extension()
                                        .map(|e| e.to_string_lossy().to_string())
                                        .unwrap_or_else(|| "?".to_string());
                                    set_error(
                                        &shared_state,
                                        format!(
                                            "{} '{}' (.{ext}): {err}",
                                            tr("Decoding error", "Ошибка декодирования"),
                                            path.display()
                                        ),
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            set_error(
                                &shared_state,
                                format!(
                                    "{} '{}': {err}",
                                    tr("Could not open file", "Ошибка открытия файла"),
                                    path.display()
                                ),
                            );
                        }
                    }
                }

                AudioCommand::Pause => {
                    if let Some(ref current_sink) = sink {
                        current_sink.pause();
                        if let Some(mut state) = lock_state(&shared_state) {
                            state.is_paused = true;
                            state.is_playing = false;
                        }
                    }
                }

                AudioCommand::Resume => {
                    if let Some(ref current_sink) = sink {
                        current_sink.play();
                        if let Some(mut state) = lock_state(&shared_state) {
                            state.is_paused = false;
                            state.is_playing = true;
                        }
                    }
                }

                AudioCommand::Stop => {
                    // Полная остановка: в отличие от Pause, здесь sink
                    // пересоздаётся с нуля (take() + stop()), поэтому после
                    // Stop плеер гарантированно не удерживает ссылку на
                    // старый (возможно, уже удалённый из плейлиста) файл.
                    if let Some(old_sink) = sink.take() {
                        old_sink.stop();
                    }
                    current_duration = Duration::ZERO;
                    track_gain.reset();
                    if let Some(mut state) = lock_state(&shared_state) {
                        state.is_playing = false;
                        state.is_paused = false;
                        state.position = Duration::ZERO;
                        state.duration = Duration::ZERO;
                        state.finished = false;
                        state.error = None;
                        state.error_is_fatal = false;
                    }
                }

                AudioCommand::SetVolume(value) => {
                    volume = value.clamp(0.0, 1.0);
                    if let Some(ref current_sink) = sink {
                        current_sink.set_volume(volume * track_gain.value());
                    }
                    if let Some(mut state) = lock_state(&shared_state) {
                        state.volume = volume;
                    }
                }

                AudioCommand::Seek(position) => {
                    if let Some(ref current_sink) = sink {
                        // shortcut: rodio ждёт ответа аудиоколбэка cpal без
                        // таймаута — если устройство вывода пропало, поток
                        // команд встанет здесь навсегда. Починка требует
                        // правки rodio (Sink не Clone, таймаута нет).
                        match current_sink.try_seek(position) {
                            Ok(()) => {
                                if let Some(mut state) = lock_state(&shared_state) {
                                    // Успешная перемотка отменяет «доиграл»:
                                    // иначе UI может переключить трек, пока
                                    // аудиопоток ещё не обновил позицию.
                                    state.finished = false;
                                    state.position = position;
                                }
                            }
                            Err(err) => {
                                // Ошибка перемотки нефатальна (трек играет
                                // дальше), поэтому в общее состояние её не
                                // пишем: UI показывал бы её вместо
                                // исполнителя до следующего Play.
                                eprintln!("Ошибка перемотки: {err}");
                            }
                        }
                    }
                }
            }
        }

        if let Some(ref current_sink) = sink {
            let position = current_sink.get_pos();
            let empty = current_sink.empty();

            if let Some(mut state) = lock_state(&shared_state) {
                state.position = position;
                state.duration = current_duration;
                state.is_playing = !current_sink.is_paused() && !empty;
                state.finished = empty;

                if empty {
                    state.is_playing = false;
                    state.is_paused = false;
                    // Если трек доиграл до конца, ставим позицию ровно в длительность,
                    // чтобы UI точно понял, что пора переключать трек.
                    if current_duration > Duration::ZERO && position > Duration::ZERO {
                        state.position = current_duration;
                    }
                }
            }
        }
    }
}

/// Кладёт команду в отложенную очередь. Для `Play` дополнительно вычитывает
/// уже накопившиеся команды и оставляет только последний `Play`: UI мог
/// накликать несколько треков, пока поток был занят открытием файла, и
/// промежуточные треки иначе начинали бы играть. Остальные команды
/// сохраняются в исходном порядке и выполнятся раньше последнего `Play`.
fn queue_command(
    command: AudioCommand,
    command_rx: &Receiver<AudioCommand>,
    pending: &mut VecDeque<AudioCommand>,
) {
    if !matches!(command, AudioCommand::Play { .. }) {
        pending.push_back(command);
        return;
    }

    // Пачка: текущий Play и всё, что успело накопиться в канале.
    let mut batch: VecDeque<AudioCommand> = VecDeque::new();
    batch.push_back(command);
    while let Ok(next) = command_rx.try_recv() {
        batch.push_back(next);
    }

    // Идём с конца: первый встреченный Play — последний, его и оставляем.
    let mut last_play_seen = false;
    for queued in batch.into_iter().rev() {
        if matches!(queued, AudioCommand::Play { .. }) {
            if last_play_seen {
                continue; // устаревший Play: этот трек запускать не нужно
            }
            last_play_seen = true;
        }
        pending.push_front(queued);
    }
}

fn set_error(shared_state: &Arc<Mutex<AudioState>>, message: String) {
    if let Some(mut state) = lock_state(shared_state) {
        state.error = Some(message);
        state.error_is_fatal = true;
        // Ошибка воспроизведения: звука нет, UI не должен показывать «играет».
        state.is_playing = false;
        state.is_paused = false;
        // Ошибка обрабатывается отдельной веткой UI; не даём старому
        // «finished» инициировать ещё одно переключение.
        state.finished = false;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AudioCommand, MAX_TRACK_GAIN, MIN_TRACK_GAIN, TrackGain, queue_command, sanitize_track_gain,
    };
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::mpsc;
    use std::time::Duration;

    fn play(path: &'static str) -> AudioCommand {
        AudioCommand::Play {
            path: PathBuf::from(path),
            fallback_duration: Duration::from_secs(1),
            replay_gain: 1.0,
        }
    }

    /// Кладёт `command` в очередь, предварительно отправив `sent` в канал.
    fn pending_after(command: AudioCommand, sent: Vec<AudioCommand>) -> Vec<AudioCommand> {
        let (sender, receiver) = mpsc::channel();
        for next in sent {
            let _ = sender.send(next);
        }
        let mut pending = VecDeque::new();
        queue_command(command, &receiver, &mut pending);
        pending.into_iter().collect()
    }

    #[test]
    fn keeps_only_last_play() {
        let pending = pending_after(play("a"), vec![play("b"), play("c")]);
        assert_eq!(pending.len(), 1);
        match &pending[0] {
            AudioCommand::Play { path, .. } => assert_eq!(path, &PathBuf::from("c")),
            other => panic!("ожидался последний Play, получено {other:?}"),
        }
    }

    #[test]
    fn keeps_other_commands_in_order() {
        let pending = pending_after(
            play("a"),
            vec![AudioCommand::SetVolume(0.3), play("b"), AudioCommand::Stop],
        );
        assert_eq!(pending.len(), 3);
        assert!(matches!(&pending[0], AudioCommand::SetVolume(volume) if *volume == 0.3));
        match &pending[1] {
            AudioCommand::Play { path, .. } => assert_eq!(path, &PathBuf::from("b")),
            other => panic!("ожидался Play, получено {other:?}"),
        }
        assert!(matches!(&pending[2], AudioCommand::Stop));
    }

    #[test]
    fn replay_gain_is_sanitized_before_sink() {
        assert_eq!(sanitize_track_gain(f32::NAN), 1.0);
        assert_eq!(sanitize_track_gain(f32::INFINITY), 1.0);
        assert_eq!(sanitize_track_gain(0.0), MIN_TRACK_GAIN);
        assert_eq!(sanitize_track_gain(100.0), MAX_TRACK_GAIN);
        assert_eq!(sanitize_track_gain(0.5), 0.5);
    }

    #[test]
    fn failed_play_does_not_keep_previous_track_gain() {
        let mut gain = TrackGain::new();
        assert_eq!(gain.apply(0.5), 0.5);

        // Новый Play сбрасывает коррекцию ещё до открытия файла.
        gain.reset();

        // Файл не открылся — `apply` не вызывался, gain остаётся нейтральным.
        assert_eq!(gain.value(), 1.0);
    }

    #[test]
    fn stop_resets_track_gain() {
        let mut gain = TrackGain::new();
        gain.apply(2.0);
        gain.reset();
        assert_eq!(gain.value(), 1.0);
    }
}
