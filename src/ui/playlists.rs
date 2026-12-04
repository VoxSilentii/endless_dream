//! Плейлисты: переключение, создание, удаление и список в сайдбаре.
//!
//! Модуль — потомок `ui`, поэтому работает с приватными полями
//! `MusicPlayerApp`. Активный плейлист материализован в `tracks` и
//! `missing_playlist_paths`, остальные живут только списком путей.
//!
//! Инвариант: перед сменой плейлиста живые треки записываются обратно в
//! `playlists[active_playlist]` (`stash_active_paths`). Сохранение на диск
//! от этого не зависит — снимок всегда собирает пути активного из `tracks`.

use super::MusicPlayerApp;
use crate::audio::AudioCommand;
use crate::i18n::tr;
use crate::state::{self, Playlist, next_playlist_name};
use eframe::egui;
use std::path::PathBuf;
use std::sync::mpsc;
use std::thread;

/// Подсветка активного плейлиста: тёмно-синий в тон рамкам, а не
/// стандартный ярко-синий egui.
const SELECTED_BG: egui::Color32 = egui::Color32::from_rgb(26, 36, 58);

impl MusicPlayerApp {
    /// Пока идёт восстановление или сканирование, менять состав плейлистов
    /// нельзя: иначе результат придёт в уже другой плейлист.
    fn playlists_locked(&self) -> bool {
        self.restore_receiver.is_some() || self.is_scanning
    }

    /// Записывает живые треки активного плейлиста в его сохранённый список.
    fn stash_active_paths(&mut self) {
        let mut paths: Vec<PathBuf> = self.tracks.iter().map(|track| track.path.clone()).collect();
        paths.extend(self.missing_playlist_paths.iter().cloned());
        if let Some(playlist) = self.playlists.get_mut(self.active_playlist) {
            playlist.track_paths = paths;
        }
    }

    /// Сбрасывает всё, что относится к загруженному плейлисту, и глушит звук.
    ///
    /// `Stop`, а не `Pause`: после смены плейлиста текущий индекс не имеет
    /// смысла, и продолжать играть «трек из старого списка» нельзя.
    fn stop_and_clear_loaded(&mut self) {
        self.audio.send(AudioCommand::Stop);
        self.current_track = None;
        self.selected_track = None;
        self.seek_value = 0.0;
        self.seek_dragging = false;
        self.error_streak.reset();
        self.tracks.clear();
        self.missing_playlist_paths.clear();
        self.saved_playlist_paths.clear();
    }

    /// Запускает фоновое чтение тегов плейлиста `index`.
    pub(super) fn start_restore(&mut self, index: usize) {
        let paths = self
            .playlists
            .get(index)
            .map(|playlist| playlist.track_paths.clone())
            .unwrap_or_default();
        self.saved_playlist_paths = paths.clone();
        self.restore_receiver = None;

        if paths.is_empty() {
            return;
        }

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            // По одному треку: список наполняется сразу, первый кадр не ждёт
            // чтения тегов всей библиотеки.
            state::for_each_restored_track(&paths, |track| {
                let _ = tx.send(track);
            });
        });
        self.restore_receiver = Some(rx);
    }

    /// Переключает активный плейлист. Во время загрузки переключение
    /// игнорируется (в UI кнопки на этот момент выключены).
    pub(super) fn switch_playlist(&mut self, index: usize) {
        if self.playlists_locked() || index >= self.playlists.len() || index == self.active_playlist
        {
            return;
        }

        self.stash_active_paths();
        // Фиксируем старый плейлист до смены: если приложение упадёт во
        // время чтения нового, на диске останется целый старый список.
        self.save_state_now();

        self.stop_and_clear_loaded();
        self.active_playlist = index;
        let name = self.playlists[index].name.clone();
        self.start_restore(index);
        self.status = format!("{} {name}", tr("Playlist:", "Плейлист:"));
        // Если плейлист пуст, восстановления не будет — фиксируем смену
        // активного индекса сразу. Во время загрузки вызов сам себя пропустит.
        self.save_state_if_changed();
    }

    /// Создаёт пустой плейлист с уникальным автоименем и сразу открывает его.
    pub(super) fn create_playlist(&mut self) {
        if self.playlists_locked() {
            return;
        }

        self.stash_active_paths();
        let name = next_playlist_name(&self.playlists);
        self.playlists.push(Playlist::new(name, Vec::new()));
        let index = self.playlists.len() - 1;
        // switch_playlist сам сохранит список: новый плейлист уже в нём.
        self.switch_playlist(index);
    }

    /// Удаляет плейлист. Активный заменяется соседним; последний в списке
    /// заменяется пустым плейлистом по умолчанию.
    pub(super) fn delete_playlist(&mut self, index: usize) {
        if self.playlists_locked() || index >= self.playlists.len() {
            return;
        }

        self.stash_active_paths();
        // Если удаляется плейлист, который сейчас переименовывают, окно
        // нужно закрыть; если раньше — сдвинуть индекс вместе со списком.
        if let Some(renaming) = self.renaming_playlist {
            if renaming == index {
                self.renaming_playlist = None;
            } else if renaming > index {
                self.renaming_playlist = Some(renaming - 1);
            }
        }
        self.playlists.remove(index);

        if self.playlists.is_empty() {
            self.playlists.push(Playlist::empty());
            self.active_playlist = 0;
            self.stop_and_clear_loaded();
            self.status = tr("Playlist deleted", "Плейлист удалён").to_string();
            self.save_state_if_changed();
            return;
        }

        let was_active = index == self.active_playlist;
        self.active_playlist =
            active_after_delete(self.active_playlist, index, self.playlists.len());

        if was_active {
            self.stop_and_clear_loaded();
            let name = self.playlists[self.active_playlist].name.clone();
            self.start_restore(self.active_playlist);
            self.status = format!("{} {name}", tr("Playlist:", "Плейлист:"));
            self.save_state_if_changed();
        } else {
            self.save_state_if_changed();
        }
    }

    /// Список плейлистов в сайдбаре: клик — переключение, правый клик —
    /// переименование или удаление, кнопка снизу — создание.
    pub(super) fn render_playlist_list(&mut self, ui: &mut egui::Ui, scale: f32) {
        let locked = self.playlists_locked();
        let mut switch_to = None;
        let mut delete_index = None;
        let mut rename_index = None;
        let mut create = false;

        ui.label(
            egui::RichText::new(tr("Playlists", "Плейлисты"))
                .size(14.0 * scale)
                .color(super::MUTED_TEXT),
        );

        // Стандартный синий egui не подходит к палитре плеера.
        let previous_selection = ui.visuals().selection;
        ui.visuals_mut().selection.bg_fill = SELECTED_BG;
        ui.visuals_mut().selection.stroke = egui::Stroke::NONE;

        // Список рисуется без собственной прокрутки: внешняя прокрутка
        // сайдбара (см. render_sidebar) уже ограничивает высоту, а шестерёнка
        // закреплена вне её. Так вложенные scroll-области не конфликтуют.
        ui.spacing_mut().item_spacing.y = 2.0 * scale;
        for (index, playlist) in self.playlists.iter().enumerate() {
            let selected = index == self.active_playlist;
            // У активного списка живые треки точнее сохранённых путей:
            // недоступные файлы входят в общий счётчик.
            let count = if selected {
                self.tracks.len() + self.missing_playlist_paths.len()
            } else {
                playlist.track_paths.len()
            };
            let label = format!("{}  ({count})", playlist.name);
            let text_color = if selected {
                super::PRIMARY_TEXT
            } else {
                super::MUTED_TEXT
            };

            let response = ui.add_enabled(
                !locked,
                egui::Button::selectable(
                    selected,
                    egui::RichText::new(label)
                        .size(14.0 * scale)
                        .color(text_color),
                )
                .truncate(),
            );
            if response.clicked() {
                switch_to = Some(index);
            }
            response.context_menu(|ui| {
                if ui.button(tr("Rename", "Переименовать")).clicked() {
                    rename_index = Some(index);
                    ui.close();
                }
                if ui
                    .button(tr("Delete playlist", "Удалить плейлист"))
                    .clicked()
                {
                    delete_index = Some(index);
                    ui.close();
                }
            });
        }

        ui.visuals_mut().selection = previous_selection;

        ui.add_space(4.0 * scale);
        if ui
            .add_enabled(
                !locked,
                egui::Button::new(
                    egui::RichText::new(tr("+ Playlist", "+ Плейлист")).size(15.0 * scale),
                ),
            )
            .clicked()
        {
            create = true;
        }

        if self.restore_receiver.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    egui::RichText::new(tr("Loading...", "Загрузка..."))
                        .size(13.0 * scale)
                        .color(super::MUTED_TEXT),
                );
            });
        }

        // Действия применяются после обхода списка: во время цикла
        // `self.playlists` занят неизменяемым заимствованием.
        if create {
            self.create_playlist();
        }
        if let Some(index) = switch_to {
            self.switch_playlist(index);
        }
        if let Some(index) = delete_index {
            self.delete_playlist(index);
        }
        if let Some(index) = rename_index {
            self.begin_rename(index);
        }

        self.render_rename_window(ui.ctx());
    }

    fn begin_rename(&mut self, index: usize) {
        if self.playlists_locked() {
            return;
        }
        let Some(playlist) = self.playlists.get(index) else {
            return;
        };
        self.rename_buffer = playlist.name.clone();
        self.renaming_playlist = Some(index);
        self.rename_focus_pending = true;
    }

    fn commit_rename(&mut self, index: usize) {
        let name = self.rename_buffer.trim().to_string();
        if !name.is_empty()
            && let Some(playlist) = self.playlists.get_mut(index)
        {
            playlist.name = name;
        }
        self.renaming_playlist = None;
        self.rename_buffer.clear();
        self.save_state_if_changed();
    }

    /// Небольшое окно переименования. Отдельное окно, а не inline-правка:
    /// список перестраивается каждый кадр, и TextEdit внутри него терял бы
    /// фокус при появлении/исчезновении соседних строк.
    fn render_rename_window(&mut self, ctx: &egui::Context) {
        let Some(index) = self.renaming_playlist else {
            return;
        };
        if index >= self.playlists.len() {
            self.renaming_playlist = None;
            return;
        }

        let scale = self.ui_scale().clamp(0.5, 2.0);
        let mut commit = false;
        let mut cancel = false;
        let mut open = true;

        egui::Window::new(tr("Rename playlist", "Переименовать плейлист"))
            .id(egui::Id::new("rename_playlist_window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .frame(Self::settings_window_frame(scale))
            .show(ctx, |ui| {
                let response = ui.add(
                    egui::TextEdit::singleline(&mut self.rename_buffer)
                        .desired_width(260.0 * scale)
                        .hint_text(tr("Playlist name", "Название плейлиста")),
                );
                if self.rename_focus_pending {
                    response.request_focus();
                    self.rename_focus_pending = false;
                }
                if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    commit = true;
                }

                ui.add_space(8.0 * scale);
                ui.horizontal(|ui| {
                    let can_save = !self.rename_buffer.trim().is_empty();
                    if ui
                        .add_enabled(can_save, egui::Button::new(tr("Save", "Сохранить")))
                        .clicked()
                    {
                        commit = true;
                    }
                    if ui.button(tr("Cancel", "Отмена")).clicked() {
                        cancel = true;
                    }
                });
            });

        if commit {
            self.commit_rename(index);
        } else if cancel || !open {
            self.renaming_playlist = None;
            self.rename_buffer.clear();
        }
    }
}

/// Индекс активного плейлиста после удаления `index` из `remaining` элементов.
///
/// `remaining` всегда ≥ 1: пустой список обрабатывается вызывающим отдельно.
fn active_after_delete(active: usize, index: usize, remaining: usize) -> usize {
    if index < active {
        active - 1
    } else if index == active {
        // Удалили активный: открываем соседа, который встал на его место,
        // а если это был последний — предыдущий.
        active.min(remaining - 1)
    } else {
        active
    }
}

#[cfg(test)]
mod tests {
    use super::active_after_delete;

    #[test]
    fn active_index_survives_deleting_another_playlist() {
        // Удалили плейлист до активного — он сдвигается на один влево.
        assert_eq!(active_after_delete(2, 0, 2), 1);
        // Удалили активный — открывается сосед справа (или последний).
        assert_eq!(active_after_delete(1, 1, 2), 1);
        assert_eq!(active_after_delete(2, 2, 2), 1);
        // Удалили после активного — индекс не меняется.
        assert_eq!(active_after_delete(0, 2, 2), 0);
    }
}
