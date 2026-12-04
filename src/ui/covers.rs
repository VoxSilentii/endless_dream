//! Фоновое чтение и декодирование обложек.
//!
//! Раньше обложка читалась и декодировалась прямо в `render_track_table`
//! (до четырёх штук за кадр). `read_cover` заново разбирает файл, а
//! декодирование JPEG/PNG занимает миллисекунды, поэтому прокрутка большого
//! плейлиста дёргалась, пока кэш не заполнится. Теперь это делает отдельный
//! поток, а UI-поток только загружает готовые пиксели в текстуру.

use super::MusicPlayerApp;
use crate::library;
use eframe::egui;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

const COVER_SIDE: u32 = 64;

/// Сколько обложек держать в очереди. Без лимита быстрая прокрутка ставила
/// бы в очередь всю библиотеку.
const MAX_IN_FLIGHT: usize = 24;
/// Сколько готовых текстур загружать за кадр.
const MAX_UPLOADS_PER_FRAME: usize = 4;
/// Если воркер ещё работает, просим следующий кадр, иначе обложка появится
/// только после следующего действия пользователя.
const REPAINT_WHILE_LOADING: Duration = Duration::from_millis(50);

/// Готовые пиксели миниатюры. Текстуру создаёт UI-поток: воркер не трогает
/// `egui::Context`.
pub(super) struct CoverImage {
    size: [usize; 2],
    rgba: Vec<u8>,
}

impl CoverImage {
    fn into_texture(self, ctx: &egui::Context) -> egui::TextureHandle {
        let color_image = egui::ColorImage::from_rgba_unmultiplied(self.size, &self.rgba);
        ctx.load_texture("track_cover", color_image, egui::TextureOptions::NEAREST)
    }
}

/// Очередь запросов и результатов. Живёт всё время работы приложения.
pub(super) struct CoverLoader {
    requests: Sender<PathBuf>,
    results: Receiver<(PathBuf, Option<CoverImage>)>,
    in_flight: HashSet<PathBuf>,
}

impl CoverLoader {
    pub(super) fn new() -> Self {
        let (requests, request_rx) = mpsc::channel::<PathBuf>();
        let (result_tx, results) = mpsc::channel();

        thread::spawn(move || {
            for path in request_rx {
                let image = load_cover(&path);
                if result_tx.send((path, image)).is_err() {
                    break;
                }
            }
        });

        Self {
            requests,
            results,
            in_flight: HashSet::new(),
        }
    }

    pub(super) fn is_in_flight(&self, path: &Path) -> bool {
        self.in_flight.contains(path)
    }

    /// Ставит путь в очередь, если он ещё не запрошен и очередь не полна.
    pub(super) fn request(&mut self, path: &Path) {
        if self.in_flight.len() >= MAX_IN_FLIGHT || !self.in_flight.insert(path.to_path_buf()) {
            return;
        }
        if self.requests.send(path.to_path_buf()).is_err() {
            self.in_flight.remove(path);
        }
    }

    /// Забирает готовые обложки (не больше лимита за кадр).
    pub(super) fn drain(&mut self) -> Vec<(PathBuf, Option<CoverImage>)> {
        let mut ready = Vec::new();
        while ready.len() < MAX_UPLOADS_PER_FRAME {
            match self.results.try_recv() {
                Ok((path, image)) => {
                    self.in_flight.remove(&path);
                    ready.push((path, image));
                }
                Err(_) => break,
            }
        }
        ready
    }

    fn has_pending(&self) -> bool {
        !self.in_flight.is_empty()
    }
}

impl MusicPlayerApp {
    /// Переносит готовые обложки в текстуры и просит следующий кадр, пока
    /// воркер не закончил. Вызывается раз за кадр до отрисовки таблицы.
    pub(super) fn update_covers(&mut self, ctx: &egui::Context) {
        for (path, image) in self.cover_loader.drain() {
            let texture = image.map(|image| image.into_texture(ctx));
            self.cover_textures.insert(path, (texture, Instant::now()));
        }
        if self.cover_loader.has_pending() {
            ctx.request_repaint_after(REPAINT_WHILE_LOADING);
        }
    }
}

fn load_cover(path: &Path) -> Option<CoverImage> {
    let bytes = library::read_cover(path)?;
    if !library::cover_size_is_allowed(bytes.len()) {
        eprintln!(
            "{} {} > {}",
            crate::i18n::tr("Cover skipped:", "Обложка пропущена:"),
            bytes.len(),
            library::MAX_COVER_BYTES
        );
        return None;
    }

    let decoded = image::load_from_memory(&bytes).ok()?;
    // Сжатые байты больше не нужны: освобождаем до тяжёлого resize.
    drop(bytes);
    let tiny = image::imageops::resize(
        &decoded,
        COVER_SIDE,
        COVER_SIDE,
        image::imageops::FilterType::Nearest,
    );
    Some(CoverImage {
        size: [tiny.width() as usize, tiny.height() as usize],
        rgba: tiny.into_raw(),
    })
}

#[cfg(test)]
mod tests {
    use super::COVER_SIDE;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Luma, LumaA, Rgb, Rgba};
    use std::io::Cursor;

    fn encode(image: &DynamicImage, format: ImageFormat) -> Vec<u8> {
        let mut encoded = Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, format)
            .expect("encode test image");
        encoded.into_inner()
    }

    fn old_path(bytes: &[u8]) -> Vec<u8> {
        let decoded = image::load_from_memory(bytes).expect("decode test image");
        let rgba = decoded.to_rgba8();
        image::imageops::resize(
            &rgba,
            COVER_SIDE,
            COVER_SIDE,
            image::imageops::FilterType::Nearest,
        )
        .into_raw()
    }

    fn new_path(bytes: &[u8]) -> Vec<u8> {
        let decoded = image::load_from_memory(bytes).expect("decode test image");
        image::imageops::resize(
            &decoded,
            COVER_SIDE,
            COVER_SIDE,
            image::imageops::FilterType::Nearest,
        )
        .into_raw()
    }

    fn assert_same(name: &str, bytes: &[u8]) {
        assert_eq!(
            old_path(bytes),
            new_path(bytes),
            "resize output differs for {name}"
        );
    }

    #[test]
    fn resize_on_dynamic_image_matches_rgba_path() {
        let width = 96;
        let height = 67;

        let rgb8 = DynamicImage::ImageRgb8(ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([(x * 37) as u8, (y * 53) as u8, ((x + y) * 29) as u8])
        }));
        assert_same("RGB8 JPEG", &encode(&rgb8, ImageFormat::Jpeg));

        let rgba8 = DynamicImage::ImageRgba8(ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([
                (x * 41) as u8,
                (y * 59) as u8,
                ((x + y) * 31) as u8,
                if (x + y) % 3 == 0 { 128 } else { 255 },
            ])
        }));
        assert_same("RGBA8 PNG", &encode(&rgba8, ImageFormat::Png));

        let luma8 = DynamicImage::ImageLuma8(ImageBuffer::from_fn(width, height, |x, y| {
            Luma([((x * 13 + y * 7) % 256) as u8])
        }));
        assert_same("Luma8 PNG", &encode(&luma8, ImageFormat::Png));

        let luma_a8 = DynamicImage::ImageLumaA8(ImageBuffer::from_fn(width, height, |x, y| {
            LumaA([
                ((x * 17 + y * 11) % 256) as u8,
                if (x + y) % 2 == 0 { 96 } else { 255 },
            ])
        }));
        assert_same("LumaA8 PNG", &encode(&luma_a8, ImageFormat::Png));

        let rgb16 = DynamicImage::ImageRgb16(ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([
                ((x * 1000) % 65536) as u16,
                ((y * 1500) % 65536) as u16,
                (((x + y) * 700) % 65536) as u16,
            ])
        }));
        assert_same("RGB16 PNG", &encode(&rgb16, ImageFormat::Png));

        let rgba16 = DynamicImage::ImageRgba16(ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([
                ((x * 900) % 65536) as u16,
                ((y * 1300) % 65536) as u16,
                (((x + y) * 600) % 65536) as u16,
                if (x + y) % 4 == 0 { 32768 } else { 65535 },
            ])
        }));
        assert_same("RGBA16 PNG", &encode(&rgba16, ImageFormat::Png));

        let rgb32f = DynamicImage::ImageRgb32F(ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([
                x as f32 / width as f32,
                y as f32 / height as f32,
                (x + y) as f32 / (width + height) as f32,
            ])
        }));
        assert_same("RGB32F OpenEXR", &encode(&rgb32f, ImageFormat::OpenExr));

        let rgba32f = DynamicImage::ImageRgba32F(ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([
                x as f32 / width as f32,
                y as f32 / height as f32,
                (x + y) as f32 / (width + height) as f32,
                if (x + y) % 3 == 0 { 0.5 } else { 1.0 },
            ])
        }));
        assert_same("RGBA32F OpenEXR", &encode(&rgba32f, ImageFormat::OpenExr));
    }
}
