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

const MAX_COVER_BYTES: usize = 8 * 1024 * 1024;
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
    if bytes.len() > MAX_COVER_BYTES {
        eprintln!(
            "{} {} > {MAX_COVER_BYTES}",
            crate::i18n::tr("Cover skipped:", "Обложка пропущена:"),
            bytes.len()
        );
        return None;
    }

    let decoded = image::load_from_memory(&bytes).ok()?;
    let rgba = decoded.to_rgba8();
    let tiny = image::imageops::resize(
        &rgba,
        COVER_SIDE,
        COVER_SIDE,
        image::imageops::FilterType::Nearest,
    );
    Some(CoverImage {
        size: [tiny.width() as usize, tiny.height() as usize],
        rgba: tiny.into_raw(),
    })
}
