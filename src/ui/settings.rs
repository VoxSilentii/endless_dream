//! Окно настроек и предупреждение о работе в трее.
//!
//! Модуль — потомок `ui`, поэтому работает с приватными полями
//! `MusicPlayerApp`. Фрейм окна используется и переименованием плейлиста.

use super::MusicPlayerApp;
use super::{BORDER, PRIMARY_TEXT, SIDEBAR_BG};
use crate::i18n::{self, tr};
use eframe::egui;

impl MusicPlayerApp {
    /// Тёмный фрейм для модальных окон (настройки, предупреждения) — вместо
    /// стандартного светло-серого egui::Window.
    pub(super) fn settings_window_frame(scale: f32) -> egui::Frame {
        egui::Frame::NONE
            .fill(SIDEBAR_BG)
            .stroke(egui::Stroke::new(1.0_f32, BORDER))
            .inner_margin(egui::Margin::symmetric(
                (16.0 * scale) as i8,
                (12.0 * scale) as i8,
            ))
    }

    /// Окно настроек и предупреждение об ОЗУ при включении трея.
    /// Обычные (немодальные) egui::Window, открываются по клику на шестерёнку.
    pub(super) fn render_settings_window(&mut self, ctx: &egui::Context) {
        // Затемнение фона под модальными окнами.
        if self.show_settings || self.pending_tray_warning {
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Middle,
                egui::Id::new("settings_dim_backdrop"),
            ))
            .rect_filled(
                ctx.content_rect(),
                egui::CornerRadius::ZERO,
                egui::Color32::from_rgba_unmultiplied(0, 0, 0, 160),
            );
        }

        if self.show_settings {
            let mut open = true;
            let mut close_clicked = false;
            egui::Window::new(tr("Settings", "Настройки"))
                .collapsible(false)
                .resizable(false)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .frame(Self::settings_window_frame(self.ui_scale()))
                .open(&mut open)
                .show(ctx, |ui| {
                    let v = ui.visuals_mut();
                    v.override_text_color = Some(PRIMARY_TEXT);

                    // Цвета текста и иконок для всех состояний
                    v.widgets.noninteractive.fg_stroke.color = PRIMARY_TEXT;
                    v.widgets.inactive.fg_stroke.color = PRIMARY_TEXT;
                    v.widgets.hovered.fg_stroke.color = PRIMARY_TEXT;
                    v.widgets.active.fg_stroke.color = PRIMARY_TEXT;

                    // Фон кнопок (чтобы текст не сливался с фоном приложения)
                    v.widgets.inactive.bg_fill = egui::Color32::from_rgb(45, 45, 45);
                    v.widgets.hovered.bg_fill = egui::Color32::from_rgb(60, 60, 60);
                    v.widgets.active.bg_fill = egui::Color32::from_rgb(70, 70, 70);

                    // Фон для чекбоксов (галочки)
                    v.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(45, 45, 45);
                    v.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(60, 60, 60);
                    v.widgets.active.weak_bg_fill = egui::Color32::from_rgb(70, 70, 70);

                    ui.horizontal_wrapped(|ui| {
                        ui.label(tr("Language:", "Язык:"));
                        for lang in i18n::Lang::ALL {
                            let selected = i18n::current() == lang;
                            if ui.selectable_label(selected, lang.native_name()).clicked()
                                && !selected
                            {
                                i18n::set(lang);
                                self.save_state_now();
                            }
                        }
                    });
                    ui.add_space(8.0);

                    let mut enabled = self.tray_enabled;
                    if ui
                        .checkbox(&mut enabled, tr("Minimize to tray", "Сворачивать в трей"))
                        .changed()
                    {
                        if enabled {
                            // Сразу не включаем — сначала предупреждение.
                            self.pending_tray_warning = true;
                        } else {
                            self.tray_enabled = false;
                        }
                    }

                    ui.add_space(8.0);
                    if ui.button(tr("Close", "Закрыть")).clicked() {
                        close_clicked = true;
                    }
                });

            if !open || close_clicked {
                self.show_settings = false;
            }
        }

        if self.pending_tray_warning {
            egui::Window::new(tr("Warning", "Внимание"))
                .collapsible(false)
                .resizable(false)
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .frame(Self::settings_window_frame(self.ui_scale()))
                .show(ctx, |ui| {
                    let v = ui.visuals_mut();
                    v.override_text_color = Some(PRIMARY_TEXT);

                    v.widgets.noninteractive.fg_stroke.color = PRIMARY_TEXT;
                    v.widgets.inactive.fg_stroke.color = PRIMARY_TEXT;
                    v.widgets.hovered.fg_stroke.color = PRIMARY_TEXT;
                    v.widgets.active.fg_stroke.color = PRIMARY_TEXT;

                    v.widgets.inactive.bg_fill = egui::Color32::from_rgb(45, 45, 45);
                    v.widgets.hovered.bg_fill = egui::Color32::from_rgb(60, 60, 60);
                    v.widgets.active.bg_fill = egui::Color32::from_rgb(70, 70, 70);

                    v.widgets.inactive.weak_bg_fill = egui::Color32::from_rgb(45, 45, 45);
                    v.widgets.hovered.weak_bg_fill = egui::Color32::from_rgb(60, 60, 60);
                    v.widgets.active.weak_bg_fill = egui::Color32::from_rgb(70, 70, 70);

                    ui.label(tr(
                        "When minimized to tray, the player keeps running in the \
                         background. Memory usage may increase. Continue?",
                        "При сворачивании в трей плеер не закрывается, а остаётся \
                         работать в фоне. Потребление ОЗУ может возрасти. \
                         Продолжить?",
                    ));
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(tr("Yes", "Да")).clicked() {
                            self.tray_enabled = true;
                            // Иконки могло не быть (создание при старте не
                            // удалось) — создаём на лету.
                            if !self.ensure_tray() {
                                // Молча закрываться при крестике — худший
                                // вариант: объясняем, почему прятать некуда.
                                rfd::MessageDialog::new()
                                    .set_level(rfd::MessageLevel::Warning)
                                    .set_title("Endless Dream")
                                    .set_description(tr(
                                        "Could not create the tray icon: Windows returned \
                                         \"Access denied\" (error 5). This happens when the \
                                         program runs with reduced integrity (Low IL) — for \
                                         example, the .exe is in a folder marked as Low or \
                                         the app runs inside a sandbox. While there is no \
                                         icon, the close button closes the window.",
                                        "Не удалось создать иконку трея: Windows ответила \
                                         «Отказано в доступе» (ошибка 5). Так бывает, \
                                         когда программа запущена с пониженной \
                                         целостностью (Low IL) — например, .exe лежит в \
                                         папке, помеченной как Low, или запущен внутри \
                                         песочницы. Пока иконки нет, крестик закрывает окно.",
                                    ))
                                    .show();
                            }
                            self.pending_tray_warning = false;
                            self.save_state_if_changed();
                        }
                        if ui.button(tr("Cancel", "Отмена")).clicked() {
                            self.pending_tray_warning = false;
                        }
                    });
                });
        }
    }
}
