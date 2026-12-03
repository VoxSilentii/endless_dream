//! Общие кастомные виджеты, нарисованные вручную через `Painter`.
//!
//! Модуль — потомок `ui`, поэтому использует палитру и `PlayMode`
//! родительского модуля. Наружу элементы открыты только для `ui` и его
//! дочерних модулей (`pub(super)`).

use super::{
    ACCENT, BORDER, LAVENDER, MUTED_TEXT, PLAY_BTN_BG, PLAY_BTN_BG_HOVER, PRIMARY_TEXT, PlayMode,
    TRANSPORT_BG, TRANSPORT_BG_HOVER,
};
use crate::i18n::tr;
use eframe::egui;

/// Линейная интерполяция между двумя Color32 (поканально), t ∈ [0, 1].
/// Используется для плавного hover-перехода фона квадратных кнопок.
pub(super) fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp_channel =
        |from: u8, to: u8| -> u8 { (from as f32 + (to as f32 - from as f32) * t).round() as u8 };
    egui::Color32::from_rgb(
        lerp_channel(a.r(), b.r()),
        lerp_channel(a.g(), b.g()),
        lerp_channel(a.b(), b.b()),
    )
}

pub(super) fn thin_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    desired_size: egui::Vec2,
    scale: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::click_and_drag());

    let (min, max) = (*range.start(), *range.end());
    let span = (max - min).max(f32::EPSILON);

    if response.dragged() || response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let t = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
            *value = min + t * span;
        }
    }

    let t = ((*value - min) / span).clamp(0.0, 1.0);

    let line_y = rect.center().y;
    let line_h = 3.0 * scale;
    let track = egui::Rect::from_min_max(
        egui::pos2(rect.left(), line_y - line_h / 2.0),
        egui::pos2(rect.right(), line_y + line_h / 2.0),
    );

    ui.painter().rect_filled(
        track,
        egui::CornerRadius::same(0),
        if response.hovered() {
            egui::Color32::from_rgb(56, 47, 104)
        } else {
            egui::Color32::from_rgb(40, 35, 74)
        },
    );

    if t > 0.0 {
        let filled = egui::Rect::from_min_max(
            track.min,
            egui::pos2(rect.left() + rect.width() * t, track.max.y),
        );
        ui.painter()
            .rect_filled(filled, egui::CornerRadius::same(0), ACCENT);
    }

    // Ползунок виден всегда; при наведении становится светлее.
    let handle_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + rect.width() * t, line_y),
        egui::vec2(3.0 * scale, 11.0 * scale),
    );
    ui.painter().rect_filled(
        handle_rect,
        egui::CornerRadius::same(0),
        if response.hovered() || response.dragged() {
            PRIMARY_TEXT
        } else {
            LAVENDER
        },
    );

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    response
}

pub(super) fn play_pause_button(ui: &mut egui::Ui, playing: bool, size: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());

    let hover_t =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.15);
    let press_t = ui.ctx().animate_bool_with_time(
        response.id.with("press"),
        response.is_pointer_button_down_on(),
        0.08,
    );

    let bg = lerp_color(PLAY_BTN_BG, PLAY_BTN_BG_HOVER, hover_t);
    let inset = 1.5_f32 * (size / 48.0) * press_t;
    let btn_rect = rect.shrink(inset);
    let radius = egui::CornerRadius::same(3);
    let painter = ui.painter();

    painter.rect_filled(btn_rect, radius, bg);
    painter.rect_stroke(
        btn_rect,
        radius,
        egui::Stroke::new(1.0_f32 * (size / 48.0), LAVENDER),
        egui::StrokeKind::Inside,
    );

    let icon_color = egui::Color32::from_rgb(240, 245, 255);
    let center = btn_rect.center();
    let pixel = (size * 0.075).round().max(3.0 * (size / 48.0));

    if playing {
        // Две одинаковые вертикальные полосы: 2 пикселя шириной, 7 высотой.
        let bar_width = pixel * 2.0;
        let bar_height = pixel * 7.0;
        let gap = pixel * 1.5;
        let total_width = bar_width * 2.0 + gap;
        let left = center.x - total_width * 0.5;
        let top = center.y - bar_height * 0.5;

        for bar_index in 0..2 {
            let x = left + bar_index as f32 * (bar_width + gap);
            let bar_rect =
                egui::Rect::from_min_size(egui::pos2(x, top), egui::vec2(bar_width, bar_height));
            painter.rect_filled(bar_rect, egui::CornerRadius::ZERO, icon_color);
        }
    } else {
        // 7x7 растровая маска: ровный треугольник с остриём вправо.
        // Все ряды имеют общую левую грань и симметрично сужаются кверху/вниз.
        const PLAY_TRIANGLE: [usize; 7] = [1, 3, 5, 7, 5, 3, 1];
        let grid_width = pixel * 7.0;
        let grid_height = pixel * 7.0;
        let left = center.x - grid_width * 0.5;
        let top = center.y - grid_height * 0.5;

        for (row, width) in PLAY_TRIANGLE.iter().enumerate() {
            for col in 0..*width {
                let pixel_rect = egui::Rect::from_min_size(
                    egui::pos2(left + col as f32 * pixel, top + row as f32 * pixel),
                    egui::vec2(pixel, pixel),
                );
                painter.rect_filled(pixel_rect, egui::CornerRadius::ZERO, icon_color);
            }
        }
    }

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let label = if playing {
        tr("Pause", "Пауза")
    } else {
        tr("Play", "Воспроизвести")
    };
    response.on_hover_text(label).clicked()
}

pub(super) fn skip_button(ui: &mut egui::Ui, forward: bool, size: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());

    let hover_t =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.15);

    // При наведении увеличиваем только отрисованную кнопку вокруг её центра;
    // занимаемое в layout место остаётся неизменным.
    let hover_scale = 1.0 + 0.06 * hover_t;
    let visual_rect = egui::Rect::from_center_size(rect.center(), rect.size() * hover_scale);

    // Второстепенные кнопки темнее главной: акцент остаётся за Play/Pause.
    let bg = lerp_color(TRANSPORT_BG, TRANSPORT_BG_HOVER, hover_t);
    let painter = ui.painter();
    let radius = egui::CornerRadius::same(3);

    painter.rect_filled(visual_rect, radius, bg);
    painter.rect_stroke(
        visual_rect,
        radius,
        egui::Stroke::new(1.0_f32 * (size / 40.0), BORDER),
        egui::StrokeKind::Inside,
    );

    // Треугольник и вертикальная черта образуют симметричную skip-иконку.
    // Вся группа рассчитывается как один габарит и точно центрируется.
    // Пиксельная стрелка: набор вертикальных полос разной высоты,
    // которые вместе образуют ступенчатый треугольник.
    let color = LAVENDER;
    let unit = (size * 0.08).max(1.5);
    let icon_w = 7.0 * unit;
    let icon_h = 7.0 * unit;
    let origin_x = rect.center().x - icon_w * 0.5;
    let origin_y = rect.center().y - icon_h * 0.5;

    let draw_px = |cx: f32, cy: f32, w: f32, h: f32| {
        let r = egui::Rect::from_min_size(
            egui::pos2(origin_x + cx * unit, origin_y + cy * unit),
            egui::vec2(w * unit, h * unit),
        );
        painter.rect_filled(r, egui::CornerRadius::ZERO, color);
    };

    if forward {
        draw_px(0.0, 0.0, 2.0, 7.0);
        draw_px(2.0, 1.0, 1.0, 5.0);
        draw_px(3.0, 2.0, 1.0, 3.0);
        draw_px(4.0, 3.0, 1.0, 1.0);
        draw_px(5.0, 0.0, 2.0, 7.0);
    } else {
        draw_px(0.0, 0.0, 2.0, 7.0);
        draw_px(5.0, 0.0, 2.0, 7.0);
        draw_px(4.0, 1.0, 1.0, 5.0);
        draw_px(3.0, 2.0, 1.0, 3.0);
        draw_px(2.0, 3.0, 1.0, 1.0);
    }

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let label = if forward {
        tr("Next track", "Следующий трек")
    } else {
        tr("Previous track", "Предыдущий трек")
    };
    response.on_hover_text(label).clicked()
}

pub(super) fn repeat_button(ui: &mut egui::Ui, mode: PlayMode, size: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());

    let hover_t =
        ui.ctx()
            .animate_bool_with_time(response.id.with("hover"), response.hovered(), 0.15);
    let bg = lerp_color(TRANSPORT_BG, TRANSPORT_BG_HOVER, hover_t);
    let painter = ui.painter();
    let radius = egui::CornerRadius::same(3);
    painter.rect_filled(rect, radius, bg);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.0_f32 * (size / 40.0), BORDER),
        egui::StrokeKind::Inside,
    );

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let color = if mode == PlayMode::Normal {
        MUTED_TEXT
    } else {
        LAVENDER
    };
    let pixel = (size * 0.0625).max(1.8 * (size / 32.0));
    let grid_size = 11.0 * pixel;
    let left = rect.center().x - grid_size * 0.5;
    let top = rect.center().y - grid_size * 0.5;

    // Две встречные стрелки: верхняя направлена вправо, нижняя — влево.
    // Координаты — ячейки сетки 11x11; обходим их напрямую без heap-аллокаций.
    let draw_pixel = |x: usize, y: usize| {
        let cell_rect = egui::Rect::from_min_size(
            egui::pos2(left + x as f32 * pixel, top + y as f32 * pixel),
            egui::vec2(pixel, pixel),
        );
        painter.rect_filled(cell_rect, egui::CornerRadius::ZERO, color);
    };

    // Верхняя стрелка (>).
    for y in 2..=7 {
        draw_pixel(2, y);
    }
    for x in 2..=8 {
        draw_pixel(x, 2);
    }
    draw_pixel(8, 1);
    draw_pixel(9, 2);
    draw_pixel(8, 3);

    // Нижняя стрелка (<).
    for y in 3..=8 {
        draw_pixel(8, y);
    }
    for x in 2..=8 {
        draw_pixel(x, 8);
    }
    draw_pixel(2, 7);
    draw_pixel(1, 8);
    draw_pixel(2, 9);

    if mode == PlayMode::RepeatOne {
        // Пиксельная цифра 1, 3x5, в свободном центре рамки.
        const ONE: [[bool; 3]; 5] = [
            [false, true, false],
            [true, true, false],
            [false, true, false],
            [false, true, false],
            [true, true, true],
        ];
        let number_pixel = (pixel * 0.9).max(1.0);
        let number_w = number_pixel * 3.0;
        let number_h = number_pixel * 5.0;
        let number_left = rect.center().x - number_w * 0.5;
        let number_top = rect.center().y - number_h * 0.5;

        for row in 0..5 {
            for col in 0..3 {
                if ONE[row][col] {
                    let digit_pixel = egui::Rect::from_min_size(
                        egui::pos2(
                            number_left + col as f32 * number_pixel,
                            number_top + row as f32 * number_pixel,
                        ),
                        egui::vec2(number_pixel, number_pixel),
                    );
                    painter.rect_filled(digit_pixel, egui::CornerRadius::ZERO, color);
                }
            }
        }
    }

    response.on_hover_text(mode.tooltip()).clicked()
}

pub(super) fn draw_music_note_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
) {
    let unit = (size / 12.0).max(1.0);

    // Сдвигаем всю иконку влево, чтобы она была визуально по центру.
    // Без этого штиль и флажок уводят ноту вправо.
    let offset = center - egui::vec2(unit * 1.0, 0.0);

    // Вертикальный штиль и верхняя флажковая часть.
    let stem = egui::Rect::from_min_size(
        offset + egui::vec2(unit * 2.0, -unit * 5.0),
        egui::vec2(unit * 1.5, unit * 8.0),
    );
    painter.rect_filled(stem, egui::CornerRadius::ZERO, color);

    let flag_top = egui::Rect::from_min_size(
        offset + egui::vec2(unit * 3.5, -unit * 5.0),
        egui::vec2(unit * 4.0, unit * 1.5),
    );
    let flag_mid = egui::Rect::from_min_size(
        offset + egui::vec2(unit * 5.0, -unit * 3.5),
        egui::vec2(unit * 2.5, unit * 1.5),
    );
    painter.rect_filled(flag_top, egui::CornerRadius::ZERO, color);
    painter.rect_filled(flag_mid, egui::CornerRadius::ZERO, color);

    // Квадратная головка ноты.
    let head = egui::Rect::from_min_size(
        offset + egui::vec2(-unit * 3.5, unit * 1.5),
        egui::vec2(unit * 5.0, unit * 3.0),
    );
    painter.rect_filled(head, egui::CornerRadius::ZERO, color);
}

pub(super) fn draw_trash_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
) {
    let unit = (size / 10.0).max(1.0);

    let lid = egui::Rect::from_min_size(
        center + egui::vec2(-unit * 4.0, -unit * 4.0),
        egui::vec2(unit * 8.0, unit * 1.2),
    );
    let handle = egui::Rect::from_min_size(
        center + egui::vec2(-unit * 1.5, -unit * 5.5),
        egui::vec2(unit * 3.0, unit * 1.2),
    );
    let body = egui::Rect::from_min_size(
        center + egui::vec2(-unit * 3.0, -unit * 2.2),
        egui::vec2(unit * 6.0, unit * 6.5),
    );

    painter.rect_filled(lid, egui::CornerRadius::ZERO, color);
    painter.rect_filled(handle, egui::CornerRadius::ZERO, color);
    painter.rect_stroke(
        body,
        egui::CornerRadius::ZERO,
        egui::Stroke::new(1.2_f32 * (size / 14.0).max(0.5), color),
        egui::StrokeKind::Middle,
    );

    for offset in [-unit * 1.2, 0.0, unit * 1.2] {
        let rib = egui::Rect::from_min_size(
            egui::pos2(center.x + offset - unit * 0.35, center.y - unit * 1.0),
            egui::vec2(unit * 0.7, unit * 4.3),
        );
        painter.rect_filled(rib, egui::CornerRadius::ZERO, color);
    }
}

/// Иконка динамика для ползунка громкости.
pub(super) fn draw_speaker_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    size: f32,
    color: egui::Color32,
) {
    let unit = size / 14.0;
    // Корпус и раструб.
    painter.rect_filled(
        egui::Rect::from_center_size(
            center + egui::vec2(-4.5 * unit, 0.0),
            egui::vec2(3.0 * unit, 3.6 * unit),
        ),
        egui::CornerRadius::ZERO,
        color,
    );
    let horn = vec![
        center + egui::vec2(-3.0 * unit, -1.8 * unit),
        center + egui::vec2(1.5 * unit, -5.0 * unit),
        center + egui::vec2(1.5 * unit, 5.0 * unit),
        center + egui::vec2(-3.0 * unit, 1.8 * unit),
    ];
    painter.add(egui::Shape::convex_polygon(horn, color, egui::Stroke::NONE));
    // Две дуги звука — короткие штрихи.
    for (offset, length) in [(3.2_f32, 2.4_f32), (5.2, 3.6)] {
        painter.line_segment(
            [
                center + egui::vec2(offset * unit, -length * 0.5 * unit),
                center + egui::vec2((offset + 0.9) * unit, 0.0),
            ],
            egui::Stroke::new(1.2 * unit, color),
        );
        painter.line_segment(
            [
                center + egui::vec2((offset + 0.9) * unit, 0.0),
                center + egui::vec2(offset * unit, length * 0.5 * unit),
            ],
            egui::Stroke::new(1.2 * unit, color),
        );
    }
}
