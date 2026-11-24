//! Компактная панель управления из трея.
//!
//! Одиночный клик по иконке открывает небольшое frameless-окно поверх
//! остальных: название текущего трека и кнопки Prev / Play-Pause / Next.
//! Главное окно при этом не разворачивается — это делает двойной клик.
//!
//! Панель — immediate-viewport egui, а не второй экземпляр приложения:
//! тот же `egui::Context`, тот же UI-поток, никакой синхронизации состояния
//! между процессами. Позиция берётся из прямоугольника иконки трея,
//! который Windows отдаёт в событии клика. Если прямоугольник недоступен
//! или панель не помещается над иконкой, она прижимается к краю экрана
//! (сверху/снизу от иконки).

use super::MusicPlayerApp;
use crate::audio::AudioState;
use eframe::egui;

/// Размер панели в логических точках.
const PANEL_WIDTH: f32 = 280.0;
const PANEL_HEIGHT: f32 = 118.0;
/// Отступ от иконки трея.
const PANEL_GAP: f32 = 8.0;

impl MusicPlayerApp {
    /// Пересчитывает позицию панели из физического прямоугольника иконки.
    ///
    /// Если платформа не отдала размер иконки (на некоторых Linux-треях
    /// прямоугольник пустой), показываем панель у правого нижнего угла
    /// монитора — как обычный flyout из системного трея.
    pub(super) fn open_tray_panel(&mut self, ctx: &egui::Context, x: f64, y: f64, w: f64, h: f64) {
        let ppp = ctx.pixels_per_point().max(0.5);
        let monitor = ctx.input(|i| i.viewport().monitor_size);

        if w <= 0.0 || h <= 0.0 {
            let pos = match monitor {
                Some(size) => egui::pos2(
                    (size.x - PANEL_WIDTH - 16.0).max(0.0),
                    (size.y - PANEL_HEIGHT - 48.0).max(0.0),
                ),
                None => egui::pos2(16.0, 16.0),
            };
            self.tray_panel_pos = pos;
            self.show_tray_panel = true;
            self.tray_panel_was_focused = false;
            return;
        }

        let icon_center_x = ((x + w * 0.5) / ppp as f64) as f32;
        let icon_top = (y / ppp as f64) as f32;
        let icon_bottom = ((y + h) / ppp as f64) as f32;

        let mut pos = egui::pos2(
            icon_center_x - PANEL_WIDTH * 0.5,
            icon_top - PANEL_HEIGHT - PANEL_GAP,
        );
        // Иконка у верхнего края (таскбар сверху) — показываем панель под ней.
        if pos.y < 0.0 {
            pos.y = icon_bottom + PANEL_GAP;
        }
        pos.x = pos.x.max(0.0);
        pos.y = pos.y.max(0.0);

        // Не выпускаем панель за правый/нижний край монитора.
        if let Some(size) = monitor {
            pos.x = pos.x.min((size.x - PANEL_WIDTH).max(0.0));
            pos.y = pos.y.min((size.y - PANEL_HEIGHT).max(0.0));
        }

        self.tray_panel_pos = pos;
        self.show_tray_panel = true;
        self.tray_panel_was_focused = false;
    }

    /// Синхронизирует пункт Play/Pause и подсказку иконки с аудиосостоянием.
    /// Вызывается каждый тик; `Tray::update_status` сам отсекает повторы.
    pub(super) fn sync_tray_status(&mut self, audio_state: &AudioState) {
        let play_pause_text = if audio_state.is_playing {
            "Pause"
        } else {
            "Play"
        };
        let tooltip = self.current_track_label();
        let Some(tray) = self.tray.as_mut() else {
            return;
        };
        tray.update_status(play_pause_text, &tooltip);
    }

    /// «Artist — Title», как в панели управления окна. Если ничего не
    /// выбрано — название приложения (пустой tooltip выглядел бы сломанным).
    fn current_track_label(&self) -> String {
        match self.current_track.and_then(|index| self.tracks.get(index)) {
            Some(track) if track.artist.is_empty() => track.title.clone(),
            Some(track) => format!("{} — {}", track.artist, track.title),
            None => "Endless Dream".to_owned(),
        }
    }

    /// Рисует панель, пока она открыта.
    ///
    /// `show_viewport_immediate` создаёт отдельное нативное окно на время
    /// вызова. Если бэкенд не умеет несколько viewport'ов (embed-режим),
    /// egui отрисует панель поверх главного окна — это приемлемый fallback.
    pub(super) fn render_tray_panel(&mut self, ctx: &egui::Context) {
        if !self.show_tray_panel {
            return;
        }

        let audio_state = self.audio.get_state();
        let mut close = false;
        let mut play_pause = false;
        let mut next = false;
        let mut prev = false;
        let mut was_focused = self.tray_panel_was_focused;

        // Фокус запрашиваем только пока панель его ни разу не получала:
        // иначе with_active перетягивал бы фокус каждый кадр и автозакрытие
        // по потере фокуса никогда не срабатывало бы.
        let builder = egui::ViewportBuilder::default()
            .with_title("Endless Dream")
            .with_inner_size([PANEL_WIDTH, PANEL_HEIGHT])
            .with_position(self.tray_panel_pos)
            .with_decorations(false)
            .with_resizable(false)
            .with_taskbar(false)
            .with_close_button(false)
            .with_always_on_top()
            .with_active(!was_focused);

        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("endless_dream_tray_panel"),
            builder,
            |ctx, _class| {
                // Панель закрывается по потере фокуса (клик вне её) и Escape.
                let focused = ctx.input(|i| i.viewport().focused);
                if focused == Some(true) {
                    was_focused = true;
                } else if was_focused && focused == Some(false) {
                    close = true;
                }
                if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    close = true;
                }

                egui::Area::new(egui::Id::new("tray_panel_root"))
                    .fixed_pos(egui::Pos2::ZERO)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        let panel_size = ctx.content_rect().size();
                        ui.set_min_size(panel_size);
                        ui.set_max_size(panel_size);

                        egui::Frame::NONE
                            .fill(super::SIDEBAR_BG)
                            .stroke(egui::Stroke::new(1.0_f32, super::BORDER))
                            .inner_margin(egui::Margin::symmetric(12, 10))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);

                                let title = self
                                    .current_track
                                    .and_then(|index| self.tracks.get(index))
                                    .map(|track| track.title.as_str())
                                    .unwrap_or("Ничего не играет");
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(title)
                                            .size(14.0)
                                            .color(super::PRIMARY_TEXT),
                                    )
                                    .truncate(),
                                );

                                let artist = self
                                    .current_track
                                    .and_then(|index| self.tracks.get(index))
                                    .map(|track| track.artist.as_str())
                                    .unwrap_or("");
                                if !artist.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(artist)
                                                .size(12.0)
                                                .color(super::MUTED_TEXT),
                                        )
                                        .truncate(),
                                    );
                                }

                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    if super::skip_button(ui, false, 32.0) {
                                        prev = true;
                                    }
                                    if super::play_pause_button(ui, audio_state.is_playing, 40.0) {
                                        play_pause = true;
                                    }
                                    if super::skip_button(ui, true, 32.0) {
                                        next = true;
                                    }
                                });
                            });
                    });
            },
        );

        self.tray_panel_was_focused = was_focused;

        // Команды применяем после закрытия viewport-замыкания: внутри него
        // `self` уже заимствован на отрисовку.
        if play_pause {
            self.play_pause(&audio_state);
        }
        if prev {
            self.error_streak = 0;
            self.prev_track();
        }
        if next {
            self.error_streak = 0;
            self.next_track();
        }

        if close {
            self.show_tray_panel = false;
            self.tray_panel_was_focused = false;
        }
    }
}
