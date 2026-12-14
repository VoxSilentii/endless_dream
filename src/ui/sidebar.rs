//! Боковая панель: название приложения, добавление музыки и плейлисты.
//!
//! Модуль — потомок `ui`, поэтому видит приватные поля `MusicPlayerApp`.
//! Наружу открыт только `render_sidebar`; кнопки и иконки — его детали.

use super::MusicPlayerApp;
use super::widgets::lerp_color;
use super::{ACCENT, BORDER, LAVENDER, MUTED_TEXT, PRIMARY_TEXT, SIDEBAR_BG};
use crate::i18n::tr;
use eframe::egui;

impl MusicPlayerApp {
    /// Левый сайдбар: название приложения и кнопки выбора музыкальных файлов.
    pub(super) fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let scale = self.applied_ui_scale.clamp(0.5, 2.0);
        // ~22% ширины окна, как в референсе, но с разумными пределами.
        // Верхняя граница не даёт сайдбару занять больше 45% окна на
        // маленьком экране при крупном масштабе — иначе таблице не остаётся
        // места, а кнопки сайдбара начинают обрезаться.
        let sidebar_width = (ui.available_width() * 0.22)
            .clamp(190.0 * scale, 360.0 * scale)
            .min(ui.available_width() * 0.45);
        let panel_response = egui::Panel::left("sidebar")
            .exact_size(sidebar_width)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(SIDEBAR_BG)
                    .inner_margin(egui::Margin {
                        left: (18.0 * scale) as i8,
                        right: (14.0 * scale) as i8,
                        top: (18.0 * scale) as i8,
                        bottom: (14.0 * scale) as i8,
                    }),
            )
            .show_inside(ui, |ui| {
                // Шестерёнка закреплена внизу и не участвует в прокрутке:
                // при крупном масштабе и низком окне весь остальной контент
                // сайдбара прокручивается, а кнопка настроек всегда видна.
                let content_rect = ui.available_rect_before_wrap();
                let gear_size = (24.0 * scale).max(24.0);
                let gear_gap = 8.0 * scale;
                let scroll_bottom =
                    (content_rect.bottom() - gear_size - gear_gap).max(content_rect.top());
                let scroll_rect = egui::Rect::from_min_max(
                    content_rect.min,
                    egui::pos2(content_rect.right(), scroll_bottom),
                );

                ui.scope_builder(egui::UiBuilder::new().max_rect(scroll_rect), |scroll_ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("sidebar_scroll")
                        .auto_shrink([false, false])
                        .show(scroll_ui, |ui| {
                            ui.set_width(ui.available_width());
                            // На крупном масштабе текст растёт, а вертикальные
                            // отступы — только до 1.25×: иначе на стандартном
                            // окне список плейлистов уезжает под сгиб.
                            let vscale = scale.min(1.25);
                            ui.spacing_mut().item_spacing.y = 4.0 * vscale;

                            ui.label(
                                egui::RichText::new("Endless\nDream")
                                    .size(27.0)
                                    .line_height(Some(26.0 * vscale))
                                    .color(PRIMARY_TEXT),
                            );
                            ui.add_space(4.0 * vscale);
                            ui.label(
                                egui::RichText::new(tr("Music player", "Музыкальный плеер"))
                                    .size(12.5)
                                    .color(MUTED_TEXT),
                            );

                            ui.add_space(20.0 * vscale);

                            let button_width = ui.available_width();

                            if sidebar_button(
                                ui,
                                SidebarIcon::Folder,
                                tr("Choose folder", "Выбрать папку"),
                                button_width,
                                scale,
                            ) {
                                self.choose_directory();
                            }

                            ui.add_space(4.0 * vscale);

                            if sidebar_button(
                                ui,
                                SidebarIcon::Plus,
                                tr("Add files", "Добавить файлы"),
                                button_width,
                                scale,
                            ) {
                                self.choose_files();
                            }

                            ui.add_space(4.0 * vscale);

                            if sidebar_button(
                                ui,
                                SidebarIcon::Youtube,
                                tr("YouTube", "YouTube"),
                                button_width,
                                scale,
                            ) {
                                self.youtube.open();
                            }

                            ui.add_space(14.0 * vscale);

                            // Тонкий разделитель между файлами и плейлистами.
                            let (divider_rect, _) = ui.allocate_exact_size(
                                egui::vec2(button_width, 1.0),
                                egui::Sense::hover(),
                            );
                            ui.painter().hline(
                                divider_rect.x_range(),
                                divider_rect.center().y,
                                egui::Stroke::new(1.0_f32, BORDER),
                            );

                            ui.add_space(12.0 * vscale);
                            if self.is_scanning {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(
                                        egui::RichText::new(tr("Scanning...", "Сканирование..."))
                                            .size(13.0)
                                            .color(MUTED_TEXT),
                                    );
                                });
                            } else {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} {}",
                                        tr("Tracks in playlist:", "Треков в плейлисте:"),
                                        self.tracks.len()
                                    ))
                                    .color(MUTED_TEXT)
                                    .size(12.5),
                                );
                            }
                            ui.add_space(6.0 * vscale);

                            self.render_playlist_list(ui, scale);
                        });
                });

                // Шестерёнка закреплена в самом низу сайдбара.
                let gear_rect = egui::Rect::from_min_size(
                    egui::pos2(content_rect.left(), content_rect.bottom() - gear_size),
                    egui::vec2(content_rect.width(), gear_size),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(gear_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |gear_ui| {
                        if sidebar_gear_button(gear_ui, scale) {
                            self.show_settings = true;
                        }
                    },
                );
            });

        self.sidebar_rect = panel_response.response.rect;
    }
}

/// Иконка для кнопок сайдбара.
#[derive(Clone, Copy)]
enum SidebarIcon {
    Folder,
    Plus,
    Youtube,
}

fn sidebar_button(
    ui: &mut egui::Ui,
    icon: SidebarIcon,
    label: &str,
    width: f32,
    scale: f32,
) -> bool {
    let height = 32.0 * scale;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());

    let hover_t = ui.ctx().animate_value_with_time(
        response.id.with("sidebar_hover"),
        if response.hovered() { 1.0 } else { 0.0 },
        0.14,
    );
    let button_bg = lerp_color(
        egui::Color32::from_rgb(23, 26, 54),
        egui::Color32::from_rgb(44, 36, 92),
        hover_t,
    );
    let radius = egui::CornerRadius::same(3);
    ui.painter().rect_filled(rect, radius, button_bg);
    ui.painter().rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.0_f32, BORDER),
        egui::StrokeKind::Inside,
    );
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let icon_color = LAVENDER;
    let icon_center = rect.left_center() + egui::vec2(14.0 * scale, 0.0);
    draw_sidebar_icon(ui.painter(), icon, icon_center, 13.0 * scale, icon_color);

    let text_color = PRIMARY_TEXT;
    let label_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 30.0 * scale, rect.top()),
        egui::pos2(rect.right() - 6.0 * scale, rect.bottom()),
    );
    // Текст должен оставаться в одну строку: подбираем размер шрифта
    // по ширине доступной области, но не меньше разумного минимума.
    let min_font = (10.0 * scale).max(9.0);
    let max_font = 18.0 * scale;
    let mut font_size = max_font;
    let mut galley = ui.painter().layout(
        label.to_string(),
        egui::FontId::proportional(font_size),
        text_color,
        f32::INFINITY,
    );
    while galley.size().x > label_rect.width() && font_size > min_font {
        font_size = (font_size - 1.0).max(min_font);
        galley = ui.painter().layout(
            label.to_string(),
            egui::FontId::proportional(font_size),
            text_color,
            f32::INFINITY,
        );
    }
    let text_pos = egui::pos2(
        label_rect.left(),
        label_rect.center().y - galley.size().y * 0.5,
    );
    ui.painter()
        .with_clip_rect(label_rect)
        .galley(text_pos, galley, text_color);

    response.clicked()
}

fn draw_sidebar_icon(
    painter: &egui::Painter,
    icon: SidebarIcon,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
) {
    match icon {
        SidebarIcon::Folder => {
            let tab = egui::Rect::from_min_size(
                center + egui::vec2(-size * 0.5, -size * 0.55),
                egui::vec2(size * 0.5, size * 0.22),
            );
            painter.rect_filled(tab, egui::CornerRadius::ZERO, color);

            let body = egui::Rect::from_min_size(
                center + egui::vec2(-size * 0.5, -size * 0.3),
                egui::vec2(size, size * 0.75),
            );
            painter.rect_stroke(
                body,
                egui::CornerRadius::ZERO,
                egui::Stroke::new(1.4_f32 * (size / 13.0), color),
                egui::StrokeKind::Middle,
            );
        }
        SidebarIcon::Plus => {
            let body = egui::Rect::from_center_size(center, egui::vec2(size * 0.95, size * 0.95));
            painter.rect_stroke(
                body,
                egui::CornerRadius::ZERO,
                egui::Stroke::new(1.3_f32 * (size / 13.0), color),
                egui::StrokeKind::Middle,
            );
            painter.line_segment(
                [
                    center + egui::vec2(-size * 0.22, 0.0),
                    center + egui::vec2(size * 0.22, 0.0),
                ],
                egui::Stroke::new(1.4_f32 * (size / 13.0), color),
            );
            painter.line_segment(
                [
                    center + egui::vec2(0.0, -size * 0.22),
                    center + egui::vec2(0.0, size * 0.22),
                ],
                egui::Stroke::new(1.4_f32 * (size / 13.0), color),
            );
        }
        SidebarIcon::Youtube => {
            // Скруглённый прямоугольник с треугольником «play» внутри.
            let body = egui::Rect::from_center_size(center, egui::vec2(size, size * 0.72));
            painter.rect_filled(body, egui::CornerRadius::same(2), color);
            let triangle = vec![
                center + egui::vec2(-size * 0.12, -size * 0.18),
                center + egui::vec2(-size * 0.12, size * 0.18),
                center + egui::vec2(size * 0.2, 0.0),
            ];
            painter.add(egui::Shape::convex_polygon(
                triangle,
                SIDEBAR_BG,
                egui::Stroke::NONE,
            ));
        }
    }
}

/// Кнопка-шестерёнка настроек в самом низу сайдбара. Без скруглений, в
/// едином стиле с остальными кастомными виджетами (рисуется через Painter).
fn sidebar_gear_button(ui: &mut egui::Ui, scale: f32) -> bool {
    let size = 24.0 * scale;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let hover_t = ui.ctx().animate_value_with_time(
        response.id.with("sidebar_gear_hover"),
        if response.hovered() { 1.0 } else { 0.0 },
        0.14,
    );
    let color = lerp_color(MUTED_TEXT, ACCENT, hover_t);

    draw_gear_icon(ui.painter(), rect.center(), size * 0.8, color);

    response
        .on_hover_text(tr("Settings", "Настройки"))
        .clicked()
}

fn draw_gear_icon(painter: &egui::Painter, center: egui::Pos2, size: f32, color: egui::Color32) {
    let cell = size / 14.0;
    let bg = SIDEBAR_BG;
    let paint_rect = |x: f32, y: f32, w: f32, h: f32, fill: egui::Color32| {
        let rect = egui::Rect::from_center_size(
            center + egui::vec2(x * cell, y * cell),
            egui::vec2(w * cell, h * cell),
        );
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
    };

    // 4 прямых зубца (более длинные)
    paint_rect(0.0, -5.0, 2.0, 3.0, color);
    paint_rect(0.0, 5.0, 2.0, 3.0, color);
    paint_rect(-5.0, 0.0, 3.0, 2.0, color);
    paint_rect(5.0, 0.0, 3.0, 2.0, color);

    // 4 угловых зубца (смещены наружу)
    for sx in [-1.0_f32, 1.0] {
        for sy in [-1.0_f32, 1.0] {
            paint_rect(sx * 3.6, sy * 3.6, 2.2, 2.2, color);
        }
    }
    // Кольцо (больше, с выраженным «провалом» — фон виден между зубцами и кольцом)
    paint_rect(0.0, 0.0, 6.6, 6.6, color);
    paint_rect(0.0, 0.0, 3.0, 3.0, bg);
    paint_rect(0.0, 0.0, 1.4, 1.4, color);
    paint_rect(0.0, 0.0, 0.5, 0.5, bg);
}
