//! Декодирование M4A/MP4 напрямую через Symphonia.
//!
//! rodio 0.19 оборачивает `Read + Seek` в собственный `ReadSeekSource`,
//! который сообщает `byte_len() == None`. Демуксер ISO/MP4 требует длину
//! потока для фрагментированных файлов (DASH: `moof`/`sid`) и возвращает
//! `SeekError`, после чего rodio падает на `unreachable!()` при инициализации.
//!
//! `File` уже реализует `MediaSource` с корректным `byte_len()`, поэтому
//! здесь файл передаётся Symphonia напрямую, без обёртки rodio.

use std::fs::File;
use std::time::Duration;

use rodio::source::SeekError;
use rodio::Source;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer, SignalSpec};
use symphonia::core::codecs::{Decoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::{self, Time};

/// Сколько подряд битых пакетов допустимо, прежде чем считать файл нечитаемым.
const MAX_DECODE_RETRIES: usize = 3;

/// Потоковый источник PCM для M4A/MP4 (AAC и другие кодеки Symphonia).
pub struct M4aSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track_id: u32,
    spec: SignalSpec,
    total_duration: Option<Duration>,
    buffer: SampleBuffer<i16>,
    sample_index: usize,
}

impl M4aSource {
    /// Открывает файл и декодирует первый аудиопакет, чтобы узнать формат.
    ///
    /// Ошибки возвращаются строкой: аудиопоток покажет их в `AudioState.error`
    /// вместо паники, как это делает rodio на фрагментированных MP4.
    pub fn new(file: File, extension: &str) -> Result<Self, String> {
        let stream = MediaSourceStream::new(Box::new(file), Default::default());

        let mut hint = Hint::new();
        if !extension.is_empty() {
            hint.with_extension(extension);
        }
        let format_opts = FormatOptions {
            enable_gapless: true,
            ..Default::default()
        };
        let metadata_opts = MetadataOptions::default();
        let probed = symphonia::default::get_probe()
            .format(&hint, stream, &format_opts, &metadata_opts)
            .map_err(|err| format!("M4A: {err}"))?;

        let track = probed
            .format
            .tracks()
            .iter()
            .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| "M4A: no supported audio track".to_string())?;
        let track_id = track.id;
        let codec_params = track.codec_params.clone();
        let total_duration = codec_params
            .time_base
            .zip(codec_params.n_frames)
            .map(|(base, frames)| time_to_duration(base.calc_time(frames)));

        let mut decoder = symphonia::default::get_codecs()
            .make(&codec_params, &DecoderOptions::default())
            .map_err(|err| format!("M4A: {err}"))?;

        let mut format = probed.format;
        let mut decode_errors = 0usize;
        let (spec, buffer) = loop {
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(_)) => {
                    return Err("M4A: no audio data".to_string());
                }
                Err(err) => return Err(format!("M4A: {err}")),
            };
            if packet.track_id() != track_id {
                continue;
            }

            match decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = decoded.spec().to_owned();
                    let buffer = Self::make_buffer(decoded, &spec);
                    break (spec, buffer);
                }
                Err(Error::DecodeError(_)) => {
                    decode_errors += 1;
                    if decode_errors > MAX_DECODE_RETRIES {
                        return Err("M4A: could not decode any audio packet".to_string());
                    }
                }
                Err(err) => return Err(format!("M4A: {err}")),
            }
        };

        Ok(Self {
            format,
            decoder,
            track_id,
            spec,
            total_duration,
            buffer,
            sample_index: 0,
        })
    }

    fn make_buffer(decoded: AudioBufferRef<'_>, spec: &SignalSpec) -> SampleBuffer<i16> {
        let duration = units::Duration::from(decoded.capacity() as u64);
        let mut buffer = SampleBuffer::<i16>::new(duration, *spec);
        buffer.copy_interleaved_ref(decoded);
        buffer
    }

    /// Читает следующий пакет выбранной дорожки. `false` — поток закончился
    /// или дальнейшее чтение невозможно.
    fn fill_buffer(&mut self) -> bool {
        loop {
            let packet = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(Error::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return false,
            };
            if packet.track_id() != self.track_id {
                continue;
            }

            match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = decoded.spec().to_owned();
                    self.buffer = Self::make_buffer(decoded, &spec);
                    self.spec = spec;
                    self.sample_index = 0;
                    return !self.buffer.samples().is_empty();
                }
                Err(Error::DecodeError(_)) => continue,
                Err(Error::ResetRequired) => {
                    self.decoder.reset();
                    continue;
                }
                Err(_) => return false,
            }
        }
    }
}

impl Iterator for M4aSource {
    type Item = i16;

    fn next(&mut self) -> Option<i16> {
        loop {
            if let Some(sample) = self.buffer.samples().get(self.sample_index) {
                self.sample_index += 1;
                return Some(*sample);
            }
            if !self.fill_buffer() {
                return None;
            }
        }
    }
}

impl Source for M4aSource {
    fn current_frame_len(&self) -> Option<usize> {
        Some(self.buffer.samples().len())
    }

    fn channels(&self) -> u16 {
        self.spec.channels.count() as u16
    }

    fn sample_rate(&self) -> u32 {
        self.spec.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let time = Time::new(
            pos.as_secs(),
            f64::from(pos.subsec_nanos()) / 1_000_000_000.0,
        );
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|err| SeekError::Other(Box::new(err)))?;

        self.decoder.reset();
        // Старый буфер больше не соответствует позиции: следующий `next()`
        // обязан прочитать пакет заново.
        self.sample_index = self.buffer.samples().len();

        // Демуксер мог остановиться раньше запрошенной точки — пропускаем
        // лишние кадры так же, как это делает штатный декодер rodio.
        let mut samples_to_pass = seeked.required_ts.saturating_sub(seeked.actual_ts);
        if samples_to_pass == 0 {
            return Ok(());
        }

        let packet = loop {
            let candidate = match self.format.next_packet() {
                Ok(packet) => packet,
                Err(_) => return Ok(()),
            };
            if u64::from(candidate.dur()) > samples_to_pass {
                break candidate;
            }
            samples_to_pass -= u64::from(candidate.dur());
        };

        if let Ok(decoded) = self.decoder.decode(&packet) {
            let spec = decoded.spec().to_owned();
            self.buffer = Self::make_buffer(decoded, &spec);
            self.spec = spec;
            self.sample_index = samples_to_pass as usize * self.channels() as usize;
        }

        Ok(())
    }
}

/// Контейнеры, которые Symphonia ISO/MP4 умеет демуксировать.
pub fn handles_extension(extension: &str) -> bool {
    matches!(
        extension.to_ascii_lowercase().as_str(),
        "m4a" | "mp4" | "m4p" | "m4b" | "m4r" | "mov"
    )
}

fn time_to_duration(Time { seconds, frac }: Time) -> Duration {
    let nanos = (frac.clamp(0.0, 1.0) * 1_000_000_000.0).round() as u32;
    if nanos >= 1_000_000_000 {
        Duration::new(seconds + 1, 0)
    } else {
        Duration::new(seconds, nanos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use symphonia::core::io::MediaSource;

    fn temp_file(name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "endless_dream_m4a_{}_{name}",
            std::process::id()
        ));
        let mut file = File::create(&path).unwrap();
        file.write_all(bytes).unwrap();
        path
    }

    /// Регрессия на корень бага: Symphonia должна видеть реальную длину
    /// файла. Именно `byte_len() == None` ломал фрагментированные M4A.
    #[test]
    fn file_reports_its_length_to_symphonia() {
        let path = temp_file("len.bin", b"0123456789");
        let file = File::open(&path).unwrap();
        let expected = file.metadata().unwrap().len();
        assert_eq!(MediaSource::byte_len(&file), Some(expected));
        let _ = std::fs::remove_file(&path);
    }

    /// Битый MP4 не должен приводить к панике в аудиопотоке.
    #[test]
    fn malformed_mp4_returns_error() {
        let path = temp_file("broken.m4a", b"not an mp4 at all");
        let result = M4aSource::new(File::open(&path).unwrap(), "m4a");
        assert!(result.is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn detects_mp4_containers_case_insensitively() {
        for extension in ["m4a", "M4A", "mp4", "m4p", "m4b", "m4r", "mov"] {
            assert!(handles_extension(extension), "{extension}");
        }
        for extension in ["mp3", "flac", "wav", "ogg", "aac", ""] {
            assert!(!handles_extension(extension), "{extension}");
        }
    }

    #[test]
    fn converts_symphonia_time_to_duration() {
        assert_eq!(
            time_to_duration(Time::new(12, 0.5)),
            Duration::from_millis(12_500)
        );
        assert_eq!(time_to_duration(Time::new(3, 0.0)), Duration::from_secs(3));
    }
}
