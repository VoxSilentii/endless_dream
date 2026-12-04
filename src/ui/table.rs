//! Таблица музыкальной библиотеки поверх пиксельной сцены.
//!
//! Модуль — потомок `ui`, поэтому видит приватные поля `MusicPlayerApp`.
//! Сцена и её кэш остаются в родительском модуле: таблица только просит
//! готовые текстуры через `ensure_scene_textures`.

use super::MusicPlayerApp;
use super::scene;
use super::widgets::draw_trash_icon;
use super::{ACCENT, BG, HEADER_LINE, MUTED_TEXT, PRIMARY_TEXT};
use crate::i18n::tr;
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use std::time::Instant;

impl MusicPlayerApp {
    pub(super) fn render_track_table(&mut self, ui: &mut egui::Ui) {
        let mut clicked_index: Option<usize> = None;
        let mut double_clicked_index: Option<usize> = None;
        let mut delete_index: Option<usize> = None;

        let scale = self.applied_ui_scale.clamp(0.5, 2.0);
        let scene_size = ui.available_size();
        let (scene_texture, moon_texture) = self.ensure_scene_textures(ui.ctx(), scene_size);
        let current_track = self.current_track;
        let selected_track = self.selected_track;
        let restoring = self.restore_receiver.is_some();
        // Заимствование, а не клонирование: Vec<Track> не копируется ни разу
        // за кадр, даже при больших библиотеках.
        let tracks = &self.tracks;
        let cover_textures = &mut self.cover_textures;
        let cover_loader = &mut self.cover_loader;
        let panel_response = egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG)
                    .stroke(egui::Stroke::NONE)
                    .inner_margin(egui::Margin::ZERO),
            )
            .show_inside(ui, |ui| {
                let scene_rect = ui.max_rect();
                // Космическая сцена: один раз собранная пиксельная текстура,
                // растянутая по центральной области с nearest-neighbor.
                ui.painter().image(
                    scene_texture.id(),
                    scene_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );

                // Слои: фон со звёздами, мерцание, облака, затем луна поверх
                // облаков, затем метеоры и интерфейс.
                let time = ui.ctx().input(|i| i.time);
                scene::paint_sky_behind_moon(ui.painter(), scene_rect, time, scale);
                ui.painter().image(
                    moon_texture.id(),
                    scene_rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
                scene::paint_shooting_stars(ui.painter(), scene_rect, time, scale);

                if tracks.is_empty() {
                    // Затемнение под текстом, чтобы он читался на звёздах.
                    let text_anchor = egui::pos2(
                        scene_rect.center().x,
                        scene_rect.top() + scene_rect.height() * 0.18,
                    );
                    if restoring {
                        ui.painter().text(
                            text_anchor,
                            egui::Align2::CENTER_CENTER,
                            tr("Loading library…", "Загрузка библиотеки…"),
                            egui::FontId::proportional(20.0),
                            MUTED_TEXT,
                        );
                    } else {
                        ui.painter().text(
                            text_anchor,
                            egui::Align2::CENTER_CENTER,
                            tr("Playlist is empty", "Плейлист пуст"),
                            egui::FontId::proportional(24.0),
                            PRIMARY_TEXT,
                        );
                        ui.painter().text(
                            text_anchor + egui::vec2(0.0, 28.0 * scale),
                            egui::Align2::CENTER_CENTER,
                            tr(
                                "Choose a folder or add files on the left",
                                "Выберите папку или добавьте файлы слева",
                            ),
                            egui::FontId::proportional(15.0),
                            MUTED_TEXT,
                        );
                    }
                    return;
                }

                // Таблица поверх сцены: полупрозрачная подложка сохраняет
                // читаемость, но не прячет луну и звёзды полностью.
                ui.painter().rect_filled(
                    scene_rect,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_rgba_unmultiplied(8, 9, 29, 190),
                );

                // Переопределяем визуал только внутри scope — глобальный стиль
                // из main.rs не трогаем.
                ui.scope(|ui| {
                    ui.visuals_mut().selection.bg_fill = egui::Color32::from_white_alpha(10);
                    ui.visuals_mut().selection.stroke =
                        egui::Stroke::new(0.0_f32, egui::Color32::TRANSPARENT);
                    ui.visuals_mut().widgets.hovered.weak_bg_fill =
                        egui::Color32::from_white_alpha(6);
                    ui.visuals_mut().widgets.hovered.bg_fill = egui::Color32::from_white_alpha(6);

                    // Колонки имеют фиксированные размеры; визуальные линии-разделители
                    // egui_extras скрываем, чтобы оставалась только наша линия под заголовками.
                    ui.visuals_mut().widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
                    ui.visuals_mut().widgets.hovered.bg_stroke = egui::Stroke::NONE;
                    ui.visuals_mut().widgets.active.bg_stroke = egui::Stroke::NONE;

                    // egui 0.34 по умолчанию рисует «плавающий» скроллбар:
                    // он выезжает при наведении и сам гаснет, когда курсор
                    // уходит. В таблице нужен постоянный непрозрачный ползунок.
                    let mut scroll_style = egui::style::ScrollStyle::solid();
                    scroll_style.foreground_color = true;
                    ui.spacing_mut().scroll = scroll_style;

                    let scrollbar_reserve = ui.spacing().scroll.bar_inner_margin
                        + ui.spacing().scroll.bar_width
                        + ui.spacing().scroll.bar_outer_margin
                        + 8.0;
                    let raw_available_table_width =
                        (ui.available_width() - scrollbar_reserve).max(0.0);
                    // Округляем доступную ширину вниз до целого пункта и используем
                    // её в расчётах и ID таблицы. Так ширины пересчитываются при
                    // resize, а округление оставляет небольшой запас справа.
                    let available_table_width = raw_available_table_width.floor();

                    // В таблице шесть колонок и пять промежутков. На крайне
                    // узком окне промежутки тоже уменьшаются, чтобы сами они
                    // не вытесняли содержимое за границу.
                    let desired_spacing = ui.spacing().item_spacing.x;
                    let table_spacing = desired_spacing.min(available_table_width / 6.0);
                    ui.spacing_mut().item_spacing.x = table_spacing;
                    let gaps_width = table_spacing * 5.0;
                    let columns_budget = (available_table_width - gaps_width).max(0.0);

                    let compact_scale = (columns_budget / 372.0).clamp(0.0, 1.0);
                    // Обложка растёт вместе с масштабом интерфейса, иначе на
                    // увеличенном шрифте она выглядит крошечной в высокой строке.
                    let cover_column_width = (44.0 * scale).clamp(42.0, 64.0) * compact_scale;
                    // Длительность тоже растёт: иначе на крупном шрифте
                    // «06:51» и заголовок «Время» превращаются в «06…».
                    let duration_column_width = (48.0 * scale * compact_scale.max(0.5)).max(50.0);
                    let delete_column_width = 30.0 * compact_scale;

                    let title_min_width = 80.0 * compact_scale;
                    let artist_min_width = 80.0 * compact_scale;
                    let album_min_width = 80.0 * compact_scale;

                    let fixed_width =
                        cover_column_width + duration_column_width + delete_column_width;
                    let text_width_budget = (columns_budget - fixed_width).max(0.0);
                    // Название больше не забирает весь остаток: иначе между
                    // коротким названием и колонкой исполнителя остаётся
                    // огромная дыра. Делим бюджет примерно поровну, чуть
                    // больше отдавая названию.
                    let title_column_width = (text_width_budget * 0.34).max(title_min_width);
                    let meta_budget = (text_width_budget - title_column_width).max(0.0);
                    let artist_column_width = (meta_budget * 0.5)
                        .max(artist_min_width)
                        .max(album_min_width);
                    let album_column_width =
                        (meta_budget - artist_column_width).max(album_min_width);

                    let table_width_key = available_table_width as i64;
                    ui.push_id(("track_table_fit_v3", table_width_key), |ui| {
                        let header_line_painter = ui.painter().clone();

                        TableBuilder::new(ui)
                            .striped(false)
                            .auto_shrink([false, false])
                            .sense(egui::Sense::click())
                            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                            .column(Column::initial(cover_column_width).resizable(false))
                            .column(Column::initial(title_column_width).resizable(false))
                            .column(
                                Column::initial(artist_column_width)
                                    .at_least(artist_min_width)
                                    .resizable(false),
                            )
                            .column(
                                Column::initial(album_column_width)
                                    .at_least(album_min_width)
                                    .resizable(false),
                            )
                            // Длительность и удаление имеют рассчитанные фиксированные ширины.
                            .column(Column::initial(duration_column_width).resizable(false))
                            .column(Column::initial(delete_column_width).resizable(false))
                            .header(30.0 * scale, |mut header| {
                                header.col(|_ui| {});
                                header.col(|ui| {
                                    ui.add(
                                        egui::Label::new(table_header_text(
                                            tr("Title", "Название"),
                                            scale,
                                        ))
                                        .truncate(),
                                    );
                                });
                                header.col(|ui| {
                                    ui.add(
                                        egui::Label::new(table_header_text(
                                            tr("Artist", "Исполнитель"),
                                            scale,
                                        ))
                                        .truncate(),
                                    );
                                });
                                header.col(|ui| {
                                    ui.add(
                                        egui::Label::new(table_header_text(
                                            tr("Album", "Альбом"),
                                            scale,
                                        ))
                                        .truncate(),
                                    );
                                });
                                header.col(|ui| {
                                    ui.add(
                                        egui::Label::new(table_header_text(
                                            tr("Time", "Время"),
                                            scale,
                                        ))
                                        .truncate(),
                                    );
                                });
                                header.col(|_ui| {});

                                let header_rect = header.response().rect;
                                header_line_painter.hline(
                                    header_rect.x_range(),
                                    header_rect.bottom() - 1.0,
                                    egui::Stroke::new(1.0_f32, HEADER_LINE),
                                );
                            })
                            .body(|body| {
                                body.rows(40.0 * scale, tracks.len(), |mut row| {
                                    let index = row.index();
                                    let track = &tracks[index];

                                    let is_current = current_track == Some(index);
                                    let is_selected = selected_track == Some(index);
                                    row.set_selected(is_selected);

                                    row.col(|ui| {
                                        ui.style_mut().interaction.selectable_labels = false;
                                        ui.with_layout(
                                            egui::Layout::centered_and_justified(
                                                egui::Direction::LeftToRight,
                                            ),
                                            |ui| {
                                                // Сначала ищем без клонирования пути — на каждом кадре это экономит аллокации.
                                                let cover_handle = cover_textures
                                                    .get(&track.path)
                                                    .and_then(|(tex, _)| tex.clone());

                                                // Обложку читает и декодирует фоновый поток:
                                                // на UI-потоке это подвешивало прокрутку.
                                                if cover_handle.is_none()
                                                    && !cover_textures.contains_key(&track.path)
                                                    && !cover_loader.is_in_flight(&track.path)
                                                {
                                                    cover_loader.request(&track.path);
                                                }

                                                // Обновляем время последнего доступа (для LRU).
                                                if let Some((_, last_access)) =
                                                    cover_textures.get_mut(&track.path)
                                                {
                                                    *last_access = Instant::now();
                                                }

                                                let cover_size = (32.0 * scale).min(
                                                    (cover_column_width - 4.0 * compact_scale)
                                                        .max(1.0),
                                                );
                                                if let Some(texture) = cover_handle.as_ref() {
                                                    ui.add_sized(
                                                        egui::vec2(cover_size, cover_size),
                                                        egui::Image::new((
                                                            texture.id(),
                                                            egui::vec2(cover_size, cover_size),
                                                        )),
                                                    );
                                                } else {
                                                    let fallback = format!("{:02}", index + 1);
                                                    ui.label(
                                                        egui::RichText::new(fallback)
                                                            .size(
                                                                13.0 * scale
                                                                    * compact_scale.max(0.1),
                                                            )
                                                            .color(if is_current {
                                                                ACCENT
                                                            } else {
                                                                MUTED_TEXT
                                                            }),
                                                    );
                                                }
                                            },
                                        );
                                    });

                                    row.col(|ui| {
                                        ui.style_mut().interaction.selectable_labels = false;
                                        let text = egui::RichText::new(&track.title)
                                            .size(15.0 * scale)
                                            .color(if is_current { ACCENT } else { PRIMARY_TEXT });
                                        ui.add(egui::Label::new(text).truncate());
                                    });

                                    row.col(|ui| {
                                        ui.style_mut().interaction.selectable_labels = false;
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&track.artist)
                                                    .size(14.0 * scale * compact_scale.max(0.1))
                                                    .color(MUTED_TEXT),
                                            )
                                            .truncate(),
                                        );
                                    });

                                    row.col(|ui| {
                                        ui.style_mut().interaction.selectable_labels = false;
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&track.album)
                                                    .size(14.0 * scale * compact_scale.max(0.1))
                                                    .color(MUTED_TEXT),
                                            )
                                            .truncate(),
                                        );
                                    });

                                    row.col(|ui| {
                                        ui.style_mut().interaction.selectable_labels = false;
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(track.duration_string())
                                                    .size(14.0 * scale * compact_scale.max(0.1))
                                                    .color(MUTED_TEXT),
                                            )
                                            .truncate(),
                                        );
                                    });

                                    row.col(|ui| {
                                        ui.with_layout(
                                            egui::Layout::centered_and_justified(
                                                egui::Direction::LeftToRight,
                                            ),
                                            |ui| {
                                                let icon_size =
                                                    14.0 * scale * compact_scale.max(0.1);
                                                let hit_size =
                                                    22.0 * scale * compact_scale.max(0.1);
                                                let (delete_rect, delete_button) = ui
                                                    .allocate_exact_size(
                                                        egui::vec2(hit_size, hit_size),
                                                        egui::Sense::click(),
                                                    );
                                                draw_trash_icon(
                                                    ui.painter(),
                                                    delete_rect.center(),
                                                    icon_size,
                                                    if delete_button.hovered() {
                                                        ACCENT
                                                    } else {
                                                        MUTED_TEXT
                                                    },
                                                );
                                                if delete_button.clicked() {
                                                    delete_index = Some(index);
                                                }
                                                delete_button.on_hover_text(tr(
                                                    "Remove track from playlist",
                                                    "Удалить трек из плейлиста",
                                                ));
                                            },
                                        );
                                    });

                                    let response = row.response();
                                    if response.hovered() {
                                        response
                                            .ctx
                                            .set_cursor_icon(egui::CursorIcon::PointingHand);
                                        let row_painter =
                                            response.ctx.layer_painter(response.layer_id);
                                        row_painter.rect_stroke(
                                            response.rect.shrink(0.5 * scale),
                                            egui::CornerRadius::ZERO,
                                            egui::Stroke::new(
                                                1.0_f32 * scale,
                                                egui::Color32::from_rgba_unmultiplied(
                                                    0, 150, 255, 82,
                                                ),
                                            ),
                                            egui::StrokeKind::Middle,
                                        );
                                    }
                                    if response.clicked() {
                                        clicked_index = Some(index);
                                    }
                                    if response.double_clicked() {
                                        double_clicked_index = Some(index);
                                    }
                                });
                            });
                    });
                });
            });

        self.central_rect = panel_response.response.rect;

        const MAX_COVERS: usize = 200;
        while self.cover_textures.len() > MAX_COVERS {
            let oldest_key = self
                .cover_textures
                .iter()
                .min_by_key(|(_, (_, last_access))| *last_access)
                .map(|(k, _)| k.clone());

            match oldest_key {
                Some(k) => {
                    self.cover_textures.remove(&k);
                }
                None => break,
            }
        }
        // Все заимствования таблицы завершены — теперь можно менять self.
        if let Some(index) = delete_index {
            self.delete_track(index);
            return;
        }

        if let Some(index) = clicked_index {
            self.selected_track = Some(index);
        }
        if let Some(index) = double_clicked_index {
            // Ручной запуск начинает серию ошибок заново.
            self.error_streak.on_manual_start();
            self.play_track(index);
        }
    }
}

/// Текст заголовка таблицы; использует Pixelify Sans из семейства Proportional.
/// Заголовок колонки таблицы. Размер растёт вместе с интерфейсом, но
/// чуть меньше строк: заголовки не должны спорить с содержимым.
fn table_header_text(label: &str, scale: f32) -> egui::RichText {
    egui::RichText::new(label)
        .size(14.0 * scale)
        .color(MUTED_TEXT)
}
