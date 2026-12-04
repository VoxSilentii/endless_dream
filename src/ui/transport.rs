//! Нижняя панель плеера: обложка, информация о треке, транспорт и громкость.
//!
//! Модуль — потомок `ui`, поэтому работает с приватными полями
//! `MusicPlayerApp`. Наружу открыт только `render_control_panel`.

use super::MusicPlayerApp;
use super::widgets::{
    draw_music_note_icon, draw_speaker_icon, play_pause_button, repeat_button, skip_button,
    thin_slider,
};
use super::{BORDER, ERROR_TEXT, LAVENDER, MUTED_TEXT, PRIMARY_TEXT, SURFACE};
use crate::audio::{AudioCommand, AudioState};
use crate::i18n::tr;
use crate::library::format_duration;
use eframe::egui;
use egui::emath::GuiRounding;
use std::time::{Duration, Instant};

impl MusicPlayerApp {
    /// Ширина группы транспорта: три малые кнопки, центральная и зазоры.
    fn transport_group_width(layout_scale: f32) -> f32 {
        let small = 40.0 * layout_scale;
        let big = 56.0 * layout_scale;
        let gap = 10.0 * layout_scale;
        small * 3.0 + big + gap * 3.0
    }

    /// Левая зона плеера: обложка, название, исполнитель и строка перемотки.
    /// Используется и в однорядной панели, и в верхнем ряду компактной.
    fn paint_track_info(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        layout_scale: f32,
        cover_texture: Option<egui::TextureHandle>,
        audio_state: &AudioState,
    ) {
        // Округляем до пикселей: дробные границы зон egui подсвечивает
        // отладочной линией «Unaligned».
        let rect = rect.round_ui();
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |left| {
                let content_height = left.available_height().max(1.0);

                // Обложка занимает не больше трети левой зоны: при сужении
                // она сжимается первой, чтобы название не превращалось в
                // огрызок из нескольких букв.
                let cover_size = (84.0 * layout_scale)
                    .min(content_height)
                    .min((left.available_width() * 0.30).max(1.0));

                if let Some(texture) = &cover_texture {
                    let (rect, _) = left.allocate_exact_size(
                        egui::vec2(cover_size, cover_size),
                        egui::Sense::hover(),
                    );
                    left.painter().image(
                        texture.id(),
                        rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                } else {
                    let (cover_rect, _) = left.allocate_exact_size(
                        egui::vec2(cover_size, cover_size),
                        egui::Sense::hover(),
                    );
                    left.painter().rect_filled(
                        cover_rect,
                        egui::CornerRadius::same(3),
                        egui::Color32::from_rgb(24, 26, 58),
                    );
                    draw_music_note_icon(
                        left.painter(),
                        cover_rect.center(),
                        26.0 * layout_scale,
                        LAVENDER,
                    );
                }

                left.add_space((10.0 * layout_scale).min(left.available_width().max(0.0)));
                let info_width = left.available_width().max(1.0);

                left.allocate_ui_with_layout(
                    egui::vec2(info_width, content_height),
                    egui::Layout::top_down(egui::Align::LEFT).with_main_align(egui::Align::Center),
                    |info| {
                        info.set_max_width(info_width);
                        info.spacing_mut().item_spacing.y = 2.0 * layout_scale;

                        let (title, artist) = self
                            .current_track
                            .and_then(|index| self.tracks.get(index))
                            .map(|track| (track.title.clone(), track.artist.clone()))
                            .unwrap_or_else(|| {
                                (
                                    tr("No track selected", "Трек не выбран").to_string(),
                                    String::new(),
                                )
                            });

                        info.add(
                            egui::Label::new(
                                egui::RichText::new(&title)
                                    .size(15.0 * layout_scale)
                                    .color(PRIMARY_TEXT),
                            )
                            .truncate(),
                        );

                        // Ошибка важнее исполнителя: audio_state.error
                        // живёт до следующего Play, поэтому видно, почему тишина.
                        if let Some(error) = &audio_state.error {
                            info.add(
                                egui::Label::new(
                                    egui::RichText::new(error)
                                        .size(11.0 * layout_scale)
                                        .color(ERROR_TEXT),
                                )
                                .truncate(),
                            );
                        } else if !artist.is_empty() {
                            info.add(
                                egui::Label::new(
                                    egui::RichText::new(&artist)
                                        .size(12.0 * layout_scale)
                                        .color(MUTED_TEXT),
                                )
                                .truncate(),
                            );
                        }

                        info.add_space(2.0 * layout_scale);

                        // Время и перемотка.
                        info.horizontal(|time_ui| {
                            time_ui.spacing_mut().item_spacing.x = 3.0 * layout_scale;
                            let row_width = time_ui.available_width();
                            let gap = 3.0 * layout_scale;
                            let time_width = (34.0 * layout_scale).min((row_width * 0.22).max(1.0));
                            let duration_width = time_width;
                            time_ui.add_sized(
                                egui::vec2(time_width, 13.0 * layout_scale),
                                egui::Label::new(
                                    egui::RichText::new(format_duration(audio_state.position))
                                        .size(10.0 * layout_scale)
                                        .color(MUTED_TEXT),
                                ),
                            );

                            // Пока аудиопоток не обработал Play, duration
                            // ещё может быть нулевой. Берём метаданные
                            // текущего трека как запасное значение, чтобы
                            // ползунок не мигал и не исчезал.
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
                            if duration_secs > 0.0 {
                                let slider_width =
                                    (row_width - time_width - duration_width - gap * 2.0).max(1.0);

                                if !self.seek_dragging {
                                    let seek_cooldown_active = self
                                        .last_seek_time
                                        .map(|last| last.elapsed() < Duration::from_millis(500))
                                        .unwrap_or(false);
                                    if !seek_cooldown_active {
                                        self.seek_value = audio_state
                                            .position
                                            .as_secs_f32()
                                            .clamp(0.0, duration_secs);
                                    }
                                }

                                let response = thin_slider(
                                    time_ui,
                                    &mut self.seek_value,
                                    0.0..=duration_secs,
                                    egui::vec2(slider_width, 13.0 * layout_scale),
                                    layout_scale,
                                );
                                self.seek_dragging = response.dragged();
                                if response.drag_stopped() || response.clicked() {
                                    self.audio.send(AudioCommand::Seek(Duration::from_secs_f32(
                                        self.seek_value.clamp(0.0, duration_secs),
                                    )));
                                    self.last_seek_time = Some(Instant::now());
                                    self.seek_dragging = false;
                                }

                                time_ui.add_sized(
                                    egui::vec2(duration_width, 13.0 * layout_scale),
                                    egui::Label::new(
                                        egui::RichText::new(format_duration(duration))
                                            .size(10.0 * layout_scale)
                                            .color(MUTED_TEXT),
                                    ),
                                );
                            } else {
                                time_ui.add_sized(
                                    egui::vec2(duration_width, 13.0 * layout_scale),
                                    egui::Label::new(
                                        egui::RichText::new("—:—")
                                            .size(10.0 * layout_scale)
                                            .color(MUTED_TEXT),
                                    ),
                                );
                            }
                        });
                    },
                );
            },
        );
    }

    /// Транспорт: всегда центрируется относительно переданного прямоугольника,
    /// поэтому кнопки не уезжают при изменении ширины соседних зон.
    fn paint_transport(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        layout_scale: f32,
        is_playing: bool,
    ) {
        let rect = rect.round_ui();
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |center| {
                // Без этого egui добавляет стандартные зазоры между кнопками
                // сверх рассчитанной ширины группы, и транспорт смещается
                // вправо на половину этой лишней ширины.
                center.spacing_mut().item_spacing.x = 0.0;

                let small = 40.0 * layout_scale;
                let big = 56.0 * layout_scale;
                let gap = 10.0 * layout_scale;
                let group_width = Self::transport_group_width(layout_scale);
                center.add_space(((rect.width() - group_width) * 0.5).max(0.0));

                if skip_button(center, false, small) {
                    self.error_streak.on_manual_start();
                    self.prev_track();
                }
                center.add_space(gap);

                if play_pause_button(center, is_playing, big) {
                    // Ручное действие пользователя — начинаем счёт
                    // ошибок заново (внутри play_pause).
                    self.error_streak.on_manual_start();
                    let audio_state = self.audio.get_state();
                    self.play_pause(&audio_state);
                }
                center.add_space(gap);

                if skip_button(center, true, small) {
                    // Ручное переключение сбрасывает серию ошибок;
                    // авто-переключение (advance_after_finish) — нет.
                    self.error_streak.on_manual_start();
                    self.next_track();
                }
                center.add_space(gap);

                if repeat_button(center, self.play_mode, small) {
                    self.play_mode = self.play_mode.next();
                }
            },
        );
    }

    /// Громкость, прижатая к правому краю своей зоны.
    fn paint_volume(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        layout_scale: f32,
        show_percent: bool,
        max_slider: f32,
    ) {
        let mut rect = rect.round_ui();
        // Небольшой отступ слева: динамик и ползунок не должны визуально
        // прилипать к кнопке повтора. Справа зона остаётся прижатой к краю.
        let left_inset = (14.0 * layout_scale).min(rect.width() * 0.2);
        rect.min.x += left_inset;
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
            |right| {
                right.spacing_mut().item_spacing.x = 0.0;

                let icon_size = 14.0 * layout_scale;
                let percent_width = if show_percent {
                    36.0 * layout_scale
                } else {
                    0.0
                };
                let gap = 6.0 * layout_scale;
                let fixed = icon_size + percent_width + gap * 2.0;
                let slider_width = (rect.width() - fixed).clamp(8.0, max_slider);

                if show_percent {
                    right.add_sized(
                        egui::vec2(percent_width, 13.0 * layout_scale),
                        egui::Label::new(
                            egui::RichText::new(format!(
                                "{}%",
                                (self.volume * 100.0).round() as i32
                            ))
                            .size(10.0 * layout_scale)
                            .color(MUTED_TEXT),
                        ),
                    );
                    right.add_space(gap);
                }

                let response = thin_slider(
                    right,
                    &mut self.volume,
                    0.0..=1.0,
                    egui::vec2(slider_width, 13.0 * layout_scale),
                    layout_scale,
                );
                if response.dragged() || response.clicked() {
                    self.audio.send(AudioCommand::SetVolume(self.volume));
                }
                right.add_space(gap);

                let (icon_rect, _) = right
                    .allocate_exact_size(egui::vec2(icon_size, icon_size), egui::Sense::hover());
                draw_speaker_icon(
                    right.painter(),
                    icon_rect.center(),
                    12.0 * layout_scale,
                    MUTED_TEXT,
                );
            },
        );
    }

    /// Нижняя панель: обложка и информация о треке, транспорт по центру и
    /// громкость справа. При нехватке ширины переходит в два ряда.
    pub(super) fn render_control_panel(&mut self, ui: &mut egui::Ui) {
        let audio_state = self.audio.get_state();
        let scale = self.applied_ui_scale.clamp(0.5, 2.0);
        // Обложка берётся из ленивого кэша таблицы: читать теги файла прямо
        // здесь (UI-поток) нельзя, на больших файлах это секунды.
        let cover_texture = self
            .current_track
            .and_then(|index| self.tracks.get(index))
            .and_then(|track| self.cover_textures.get(&track.path))
            .and_then(|(texture, _)| texture.clone());

        // Размеры панели считаем до её создания: центральная область уже
        // известна, поэтому заранее выбираем режим и общий масштаб.
        let area_width = ui.available_width().max(1.0);
        let area_height = ui.available_height().max(1.0);

        // Масштаб, при котором панель ещё умещается в один ряд.
        let one_row_scale = scale
            .min((area_width / 760.0).max(0.55))
            .min((area_height / 420.0).max(0.55))
            .max(0.55);
        // Если ради одного ряда пришлось бы заметно уменьшить шрифт
        // относительно остального окна — переходим к двум рядам.
        let compact = area_width < 620.0;
        let layout_scale = if compact {
            scale
                .min((area_width / 430.0).max(0.55))
                .min((area_height / 420.0).max(0.55))
                .max(0.55)
        } else {
            one_row_scale
        };

        // Высота тоже зависит от масштаба: на максимальном ui_scale панель
        // не раздувается до трети окна, а остаётся компактной.
        let panel_height = if compact {
            // Два ряда: высота = поля + два ряда под транспорт и текст,
            // поэтому кнопки не обрезаются даже при крупном масштабе.
            (150.0 * layout_scale).clamp(118.0, 190.0)
        } else {
            // Один ряд: хватает высоты обложки и строки перемотки, без
            // прежнего запаса «на громкость под текстом».
            (112.0 * layout_scale).clamp(88.0, 170.0)
        };

        let panel_response = egui::Panel::bottom("control_panel")
            .exact_size(panel_height)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(SURFACE)
                    .stroke(egui::Stroke::new(1.0_f32, BORDER))
                    .corner_radius(egui::CornerRadius::same(4))
                    .inner_margin(egui::Margin {
                        left: (20.0 * layout_scale) as i8,
                        right: (20.0 * layout_scale) as i8,
                        top: (13.0 * layout_scale) as i8,
                        bottom: (12.0 * layout_scale) as i8,
                    }),
            )
            .show_inside(ui, |ui| {
                let content = ui.available_rect_before_wrap();

                if compact {
                    // Два ряда: сверху — обложка и текст на всю ширину,
                    // снизу — транспорт по центру, громкость справа.
                    let gap_y = 8.0 * layout_scale;
                    let info_height = ((content.height() - gap_y) * 0.5).max(1.0);
                    let info_rect = egui::Rect::from_min_size(
                        content.min,
                        egui::vec2(content.width(), info_height),
                    );
                    self.paint_track_info(
                        ui,
                        info_rect,
                        layout_scale,
                        cover_texture.clone(),
                        &audio_state,
                    );

                    let controls_rect = egui::Rect::from_min_max(
                        egui::pos2(content.left(), info_rect.bottom() + gap_y),
                        content.max,
                    );
                    self.paint_transport(ui, controls_rect, layout_scale, audio_state.is_playing);

                    // Громкость занимает свободную половину справа от
                    // транспорта, поэтому не наезжает на центральные кнопки.
                    let free_right =
                        ((content.width() - Self::transport_group_width(layout_scale)) * 0.5)
                            .max(0.0);
                    let volume_width = free_right.min(190.0 * layout_scale).max(1.0);
                    let right_rect = egui::Rect::from_min_size(
                        egui::pos2(content.right() - volume_width, controls_rect.top()),
                        egui::vec2(volume_width, controls_rect.height()),
                    );
                    self.paint_volume(ui, right_rect, layout_scale, false, 140.0 * layout_scale);
                } else {
                    // Один ряд: слева и справа ровно по половине свободного
                    // места, транспорт — точно по центру панели.
                    let group_width = Self::transport_group_width(layout_scale);
                    let side_width = ((content.width() - group_width) * 0.5).max(1.0);

                    let left_rect = egui::Rect::from_min_size(
                        content.min,
                        egui::vec2(side_width, content.height()),
                    );
                    let center_rect = egui::Rect::from_min_size(
                        egui::pos2(left_rect.right(), content.top()),
                        egui::vec2(group_width, content.height()),
                    );
                    let right_rect = egui::Rect::from_min_size(
                        egui::pos2(center_rect.right(), content.top()),
                        egui::vec2(side_width, content.height()),
                    );

                    self.paint_track_info(
                        ui,
                        left_rect,
                        layout_scale,
                        cover_texture.clone(),
                        &audio_state,
                    );
                    self.paint_transport(ui, center_rect, layout_scale, audio_state.is_playing);
                    self.paint_volume(ui, right_rect, layout_scale, true, 200.0 * layout_scale);
                }

                ui.advance_cursor_after_rect(content);
            });

        self.control_panel_rect = panel_response.response.rect;
    }
}
