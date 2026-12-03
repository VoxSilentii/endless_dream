// ui.rs
use crate::TrayHandle;
use crate::audio::{AudioCommand, AudioController, AudioState};
use crate::i18n::{self, tr};
use crate::library::{
    self as library, SUPPORTED_AUDIO_EXT, Track, format_duration, scan_directory,
};
use crate::state::{self, Playlist};
use crate::{TrayMenuIds, TrayRequest, TrayRequests};
use eframe::egui;
use egui::emath::GuiRounding;
use egui_extras::{Column, TableBuilder};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod covers;
mod persistence;
mod playback;
mod playlists;
mod scene;
mod tray_panel;

pub(crate) use tray_panel::{TrayPanel, TrayPanelState};

// ---------- Лестница масштаба интерфейса ----------
/// Минимальный масштаб интерфейса.
const UI_SCALE_MIN: f32 = 0.8;
/// Максимальный масштаб интерфейса.
const UI_SCALE_MAX: f32 = 2.0;
/// Шаг лестницы масштаба.
const UI_SCALE_STEP: f32 = 0.05;
/// Число ступеней: 0.80, 0.85, …, 2.00 (25 значений).
const UI_SCALE_STEP_COUNT: u16 = 25;

/// Сколько ждём после последнего применённого шага зума, прежде чем один
/// раз пересобрать пиксельную сцену под итоговый размер. Нужно, чтобы серия
/// быстрых изменений масштаба не пересобирала сцену на каждом шаге.
const SCENE_SETTLE_MS: u64 = 350;

/// Масштаб по индексу ступени. Целочисленная формула не накапливает
/// погрешность float при последовательных нажатиях.
fn ui_scale_from_step(step: u16) -> f32 {
    let step = step.min(UI_SCALE_STEP_COUNT - 1);
    (800 + step as u32 * 50) as f32 / 1000.0
}

/// Ближайшая ступень для произвольного (в том числе старого дробного)
/// масштаба. Значения вне диапазона и NaN нормализуются к границам/1.0.
fn ui_scale_step_from_scale(scale: f32) -> u16 {
    if !scale.is_finite() {
        return ui_scale_step_from_scale(1.0);
    }
    let clamped = scale.clamp(UI_SCALE_MIN, UI_SCALE_MAX);
    let index = ((clamped - UI_SCALE_MIN) / UI_SCALE_STEP + 0.5).floor();
    (index as u16).min(UI_SCALE_STEP_COUNT - 1)
}

// ---------- Космическая палитра (по референсу) ----------
/// Глубокий фон окна: Midnight Indigo.
const BG: egui::Color32 = egui::Color32::from_rgb(8, 9, 29);
/// Поверхности: сайдбар, нижняя панель, карточки.
const SURFACE: egui::Color32 = egui::Color32::from_rgb(16, 19, 43);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(98, 69, 232);
const ACCENT_HOVER: egui::Color32 = egui::Color32::from_rgb(122, 92, 255);
const LAVENDER: egui::Color32 = egui::Color32::from_rgb(165, 139, 255);
/// Панель управления немного отделена от основного фона.
const SIDEBAR_BG: egui::Color32 = SURFACE;
const MUTED_TEXT: egui::Color32 = egui::Color32::from_rgb(138, 131, 178);
const PRIMARY_TEXT: egui::Color32 = egui::Color32::from_rgb(226, 220, 255);
const BORDER: egui::Color32 = egui::Color32::from_rgb(44, 38, 80);
/// Текст ошибки в панели управления (например, «файл слишком большой»).
const ERROR_TEXT: egui::Color32 = egui::Color32::from_rgb(255, 120, 140);
/// Тонкая линия-разделитель под заголовками таблицы треков.
const HEADER_LINE: egui::Color32 = BORDER;

// ---------- Цвета квадратных кнопок транспорта ----------
const PLAY_BTN_BG: egui::Color32 = ACCENT;
const PLAY_BTN_BG_HOVER: egui::Color32 = ACCENT_HOVER;
/// Фон второстепенных кнопок транспорта.
const TRANSPORT_BG: egui::Color32 = egui::Color32::from_rgb(24, 24, 52);
const TRANSPORT_BG_HOVER: egui::Color32 = egui::Color32::from_rgb(38, 34, 78);

/// Режим повтора воспроизведения.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayMode {
    Normal,
    RepeatAll,
    RepeatOne,
}

impl PlayMode {
    fn next(self) -> Self {
        match self {
            PlayMode::Normal => PlayMode::RepeatAll,
            PlayMode::RepeatAll => PlayMode::RepeatOne,
            PlayMode::RepeatOne => PlayMode::Normal,
        }
    }

    fn tooltip(self) -> &'static str {
        match self {
            PlayMode::Normal => tr(
                "No repeat — click to repeat the playlist",
                "Без повтора — нажмите, чтобы включить повтор плейлиста",
            ),
            PlayMode::RepeatAll => tr(
                "Repeat playlist — click to repeat one track",
                "Повтор плейлиста — нажмите для повтора одного трека",
            ),
            PlayMode::RepeatOne => tr(
                "Repeat one track — click to turn repeat off",
                "Повтор одного трека — нажмите, чтобы выключить повтор",
            ),
        }
    }
}

/// Главное приложение.
pub struct MusicPlayerApp {
    audio: AudioController,

    tracks: Vec<Track>,

    /// Все плейлисты. Активный материализован в `tracks`; копия его путей
    /// в `playlists[active_playlist]` может отставать и обновляется при
    /// сохранении и смене плейлиста.
    playlists: Vec<Playlist>,
    active_playlist: usize,

    selected_track: Option<usize>,
    current_track: Option<usize>,

    status: String,
    volume: f32,

    /// Держит системный трей живым (на Linux — GTK-поток, на остальных платформах — TrayIcon).
    tray: Option<TrayHandle>,
    /// Ступень масштаба интерфейса, изменяемого сочетанием Ctrl + колесо
    /// мыши. Целое число вместо f32 исключает накопление погрешности.
    ui_scale_step: u16,
    /// Последняя папка из диалога выбора файлов/папки (запоминается в state.json).
    last_opened_dir: Option<PathBuf>,

    // Канал получения результата фонового сканирования.
    scan_receiver: Option<Receiver<Result<Vec<Track>, String>>>,
    is_scanning: bool,

    // Состояние перемотки.
    seek_value: f32,
    seek_dragging: bool,
    last_seek_time: Option<Instant>,

    // Режим повтора.
    play_mode: PlayMode,

    /// Когда в последний раз инициировали смену трека (вручную или
    /// автоматически). Нужно, чтобы авто-переключение по окончании трека
    /// не срабатывало повторно, пока аудио-поток ещё не успел обновить
    /// состояние (он опрашивается раз в ~100мс).
    last_track_switch: Instant,

    /// Сколько треков подряд завершились ошибкой. Нужно, чтобы плейлист из
    /// битых файлов не крутился бесконечно в RepeatAll.
    error_streak: u32,

    /// Ленивая GPU-кэш-таблица миниатюр для видимых строк плейлиста.
    /// В HashMap также храним None, чтобы не перечитывать файл без обложки.
    /// Кэш обложек с ограничением размера (LRU).
    /// Ключ — путь к файлу, значение — текстура (или None) и время последнего доступа.
    cover_textures: HashMap<PathBuf, (Option<egui::TextureHandle>, Instant)>,
    /// Фоновое чтение и декодирование обложек: UI-поток только грузит
    /// готовые пиксели в текстуру.
    cover_loader: covers::CoverLoader,
    /// Какой плейлист сейчас переименовывается (индекс в `playlists`).
    renaming_playlist: Option<usize>,
    /// Черновик имени в окне переименования.
    rename_buffer: String,
    /// В первом кадре окна переименования поставить фокус в поле.
    rename_focus_pending: bool,
    wake_ctx: Arc<Mutex<Option<egui::Context>>>,
    /// Запросы из трея (меню и клики по иконке), применяются в update() на UI-потоке.
    tray_requests: TrayRequests,
    /// Состояние компактной панели управления из трея, общее с её viewport'ом.
    tray_panel: TrayPanel,

    /// Кэш пиксельной космической сцены главного окна. Пересобирается только
    /// при изменении пропорций центральной области.
    scene_texture: Option<egui::TextureHandle>,
    /// Отдельный слой луны с прозрачным фоном: рисуется поверх облаков.
    moon_texture: Option<egui::TextureHandle>,
    scene_key: (u32, u32),

    /// Включено ли сворачивание в трей по крестику (настраивается пользователем).
    tray_enabled: bool,
    /// Открыто ли окно настроек.
    show_settings: bool,

    /// Нужно ли показать предупреждение о ЦП перед включением трея.
    pending_tray_warning: bool,

    /// Накопленная необработанная дельта зума (в лог-шкале).
    pending_zoom: f32,

    /// Последний применённый ui_scale (чтобы не пересчитывать стиль каждый кадр).
    last_ui_scale: f32,
    /// Масштаб, реально применённый к интерфейсу.
    applied_ui_scale: f32,
    /// Ступень, реально применённая к интерфейсу.
    applied_ui_scale_step: u16,
    /// Когда применить отложенное изменение зума, если колесо остановилось.
    zoom_apply_at: Option<Instant>,
    /// Текущий жест зума начат с зажатым Ctrl: при отпускании применяем сразу.
    zoom_gesture_ctrl: bool,
    /// До какого момента не пересобирать пиксельную сцену: во время зума
    /// она остаётся растянутой из старой текстуры, а пересобирается один раз
    /// после остановки. Рендер сцены в debug-сборке занимает ~130 мс.
    scene_hold_until: Option<Instant>,
    /// Базовый стиль из main.rs (до масштабирования).
    base_style: egui::Style,
    /// Захвачен ли базовый стиль из main.rs (один раз).
    base_style_captured: bool,

    /// Точный прямоугольник сайдбара для отрисовки линий.
    /// Берётся из response.rect, который вернул сам Panel::show_inside —
    /// то есть это реальные координаты egui, а не вычисленные вручную.
    sidebar_rect: egui::Rect,
    /// Точный прямоугольник нижней панели управления (для разделительной линии).
    control_panel_rect: egui::Rect,
    /// Точный прямоугольник центральной области (для диагностики/закрытия щели).
    central_rect: egui::Rect,
    /// Канал фонового восстановления треков из прошлой сессии — не блокирует
    /// первый кадр. См. `MusicPlayerApp::new()` и `update_restore()`.
    restore_receiver: Option<Receiver<Track>>,
    /// Пути из state.json, пока восстановление не закончилось. Нужны, чтобы
    /// выход в этот момент не сохранил плейлист частично.
    saved_playlist_paths: Vec<PathBuf>,
    /// Пути из прошлой сессии, которые не прочитались (диск отключён, файл
    /// недоступен). Сохраняются обратно, чтобы такие треки не пропали.
    missing_playlist_paths: Vec<PathBuf>,
    /// Когда в последний раз пробовали сделать периодическое сохранение.
    last_periodic_save: Instant,
    /// Хэш последнего УЖЕ сохранённого состояния — чтобы периодическое
    /// сохранение не писало на диск, если ничего не изменилось.
    last_saved_signature: u64,
    /// Взведён, когда пользователь выбрал «Выход» в трее: следующий
    /// close_requested не должен сворачиваться в трей, а должен реально
    /// закрыть окно (иначе выйти через меню трея при включённом
    /// tray_enabled было бы невозможно).
    quitting: bool,
    /// Крестик нажат, закрытие отменено (трей включён) — но прятать окно
    /// нужно не в этом же кадре, а в следующем (см. комментарий в `ui()`).
    pending_hide_to_tray: bool,
    /// Иконка окна. Ставим её сами, не полагаясь на eframe: см.
    /// `MusicPlayerApp::ui()` и `apply_window_icon()` в main.rs.
    window_icon: Option<egui::IconData>,
    /// Иконка уже применена к окну — повторять каждый кадр не нужно.
    icon_applied: bool,
    /// ID пунктов меню трея. Нужны обработчику меню в main.rs; заполняются
    /// при создании трея (при старте или на лету при включении галочки).
    menu_item_ids: Arc<Mutex<Option<TrayMenuIds>>>,
}

impl MusicPlayerApp {
    /// Целевой масштаб интерфейса в виде f32 — только для расчёта UI.
    fn ui_scale(&self) -> f32 {
        ui_scale_from_step(self.ui_scale_step)
    }

    /// Применяет ступень масштаба: обновляет реально используемый масштаб и
    /// замораживает пересборку сцены до окончания серии изменений.
    fn apply_ui_scale_step(&mut self, step: u16, ctx: &egui::Context) {
        let step = step.min(UI_SCALE_STEP_COUNT - 1);
        self.applied_ui_scale_step = step;
        self.applied_ui_scale = ui_scale_from_step(step);
        self.scene_hold_until = Some(Instant::now() + Duration::from_millis(SCENE_SETTLE_MS));
        self.zoom_apply_at = None;
        self.zoom_gesture_ctrl = false;
        ctx.request_repaint();
    }

    pub fn new(
        tray: Option<TrayHandle>,
        tray_requests: TrayRequests,
        wake_ctx: Arc<Mutex<Option<egui::Context>>>,
        window_icon: Option<egui::IconData>,
        menu_item_ids: Arc<Mutex<Option<TrayMenuIds>>>,
        tray_panel: TrayPanel,
    ) -> Self {
        // Быстрая синхронная загрузка (крошечный JSON) — а вот сами треки
        // восстанавливаем асинхронно ниже: read_track() читает теги КАЖДОГО
        // файла, и на большой библиотеке это не должно блокировать первый кадр.
        let saved_state = state::load_state();

        // Язык из сохранения; в main он уже выставлен до создания трея, но
        // здесь повторяем — так `MusicPlayerApp::new` самодостаточен.
        if let Some(saved) = saved_state.as_ref() {
            i18n::set(i18n::Lang::from_code(&saved.language));
        }

        // Список путей прошлой сессии держим до конца восстановления:
        // пока треки не прочитаны, сохранять `tracks` нельзя (см.
        // `finalize_restore` и `save_state_now`).
        //
        // Загружаем только активный плейлист: остальные остаются набором
        // путей и читаются при переключении. Это дешевле, чем читать теги
        // всех плейлистов на старте.
        let (playlists, active_playlist) = saved_state
            .as_ref()
            .map(|saved| saved.normalized_playlists())
            .unwrap_or_else(|| (vec![Playlist::empty()], 0));

        // Позицию панели трея берём из сохранения: если её таскали, расчёт
        // по иконке больше не нужен.
        if let Some(pos) = saved_state.as_ref().and_then(|saved| saved.tray_panel_pos)
            && let Some(mut state) = lock_or_log!(tray_panel, "состояние панели трея")
        {
            state.pos = egui::pos2(pos[0], pos[1]);
            state.moved = true;
        }

        // Старый state.json мог хранить дробный масштаб — сразу приводим его
        // к ближайшей ступени лестницы.
        let initial_ui_scale_step = saved_state
            .as_ref()
            .map(|saved| ui_scale_step_from_scale(saved.ui_scale))
            .unwrap_or_else(|| ui_scale_step_from_scale(1.0));

        let mut app = Self {
            audio: AudioController::new(),

            tracks: Vec::new(),

            playlists,
            active_playlist,

            selected_track: None,
            current_track: None,

            status: String::new(),
            volume: saved_state
                .as_ref()
                .map(|s| s.volume)
                .unwrap_or(state::DEFAULT_VOLUME),
            tray,
            ui_scale_step: initial_ui_scale_step,
            applied_ui_scale: ui_scale_from_step(initial_ui_scale_step),
            applied_ui_scale_step: initial_ui_scale_step,
            scene_hold_until: None,
            zoom_apply_at: None,
            zoom_gesture_ctrl: false,
            last_opened_dir: saved_state
                .as_ref()
                .and_then(|saved| saved.last_opened_dir.clone()),

            scan_receiver: None,
            is_scanning: false,

            seek_value: 0.0,
            seek_dragging: false,
            last_seek_time: None,

            play_mode: PlayMode::Normal,
            // Не `Instant::now() - Duration`: на системах с малым uptime
            // такое вычитание может выйти за пределы представления Instant
            // и запаниковать при старте.
            last_track_switch: Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now),
            error_streak: 0,

            cover_textures: HashMap::new(),
            cover_loader: covers::CoverLoader::new(),
            renaming_playlist: None,
            rename_buffer: String::new(),
            rename_focus_pending: false,
            wake_ctx,
            tray_requests,
            tray_panel,
            scene_texture: None,
            moon_texture: None,
            scene_key: (0, 0),

            tray_enabled: saved_state
                .as_ref()
                .map(|s| s.tray_enabled)
                .unwrap_or(false),
            show_settings: false,
            pending_tray_warning: false,
            pending_zoom: 0.0,
            last_ui_scale: 1.0,
            base_style: egui::Style::default(),
            base_style_captured: false,
            sidebar_rect: egui::Rect::NOTHING,
            control_panel_rect: egui::Rect::NOTHING,
            central_rect: egui::Rect::NOTHING,

            restore_receiver: None,
            saved_playlist_paths: Vec::new(),
            missing_playlist_paths: Vec::new(),
            last_periodic_save: Instant::now(),
            last_saved_signature: 0,
            quitting: false,
            pending_hide_to_tray: false,
            window_icon,
            icon_applied: false,
            menu_item_ids,
        };

        // Восстанавливаем только активный плейлист и тем же путём, что и
        // обычное переключение: один механизм вместо двух копий.
        app.start_restore(app.active_playlist);

        // Синхронизируем аудиопоток с сохранённой громкостью, иначе
        // аудио-поток стартует с дефолтным 0.7, а ползунок показывает
        // сохранённое значение — и громкость меняется только после
        // первого движения ползунка.
        let initial_volume = saved_state
            .as_ref()
            .map(|s| s.volume)
            .unwrap_or(state::DEFAULT_VOLUME);
        app.audio.send(AudioCommand::SetVolume(initial_volume));

        // Панель трея получает прямой канал к аудиопотоку: перетаскивание
        // ползунка громкости не должно зависеть от того, проснулось ли
        // главное окно.
        if let Some(mut state) = lock_or_log!(app.tray_panel, "состояние панели трея")
        {
            state.audio = Some(app.audio.command_tx.clone());
        }

        app
    }

    // ---------- Воспроизведение ----------

    /// Удаляет трек из плейлиста и корректирует индексы текущего/выбранного трека.
    fn delete_track(&mut self, index: usize) {
        if index >= self.tracks.len() {
            return;
        }

        let removed_current = self.current_track == Some(index);
        let removed_selected = self.selected_track == Some(index);
        let removed_path = self.tracks[index].path.clone();
        self.cover_textures.remove(&removed_path);

        if removed_current {
            self.audio.send(AudioCommand::Stop);
        }

        self.tracks.remove(index);

        self.current_track = match self.current_track {
            Some(_) if removed_current => None,
            Some(current) if current > index => Some(current - 1),
            other => other,
        };

        self.selected_track = match self.selected_track {
            Some(_) if removed_selected => None,
            Some(selected) if selected > index => Some(selected - 1),
            other => other,
        };

        self.status = tr("Track removed from playlist", "Трек удалён из плейлиста").to_string();
        // Плейлист изменился — сразу фиксируем, не дожидаясь таймера.
        self.save_state_if_changed();
    }

    // ---------- Выбор файлов/папок ----------

    /// Папка, с которой открывать диалог: последняя выбранная, иначе папка
    /// первого трека плейлиста. Несуществующие пути пропускаем.
    fn dialog_start_dir(&self) -> Option<PathBuf> {
        self.last_opened_dir
            .as_ref()
            .filter(|dir| dir.is_dir())
            .cloned()
            .or_else(|| {
                self.tracks
                    .first()
                    .and_then(|track| track.path.parent())
                    .filter(|dir| dir.is_dir())
                    .map(|dir| dir.to_path_buf())
            })
    }

    /// Запоминает папку, выбранную в диалоге, и сразу пишет её в state.json.
    fn remember_opened_dir(&mut self, dir: &Path) {
        self.last_opened_dir = Some(dir.to_path_buf());
        self.save_state_if_changed();
    }

    /// Выбор папки через системный диалог.
    fn choose_directory(&mut self) {
        if self.is_scanning {
            return;
        }

        let mut dialog = rfd::FileDialog::new()
            .set_title(tr("Choose a music folder", "Выберите папку с музыкой"));
        if let Some(dir) = self.dialog_start_dir() {
            dialog = dialog.set_directory(dir);
        }

        if let Some(directory) = dialog.pick_folder() {
            self.remember_opened_dir(&directory);
            self.start_scan(directory);
        }
    }

    /// Выбор отдельных аудиофайлов через системный диалог (с фильтром).
    fn choose_files(&mut self) {
        // Результат сканирования заменит плейлист целиком и сотрёт добавленное.
        if self.is_scanning {
            return;
        }

        let mut dialog = rfd::FileDialog::new()
            .set_title(tr("Choose audio files", "Выберите аудиофайлы"))
            .add_filter(tr("Audio", "Аудио"), SUPPORTED_AUDIO_EXT);
        if let Some(dir) = self.dialog_start_dir() {
            dialog = dialog.set_directory(dir);
        }

        if let Some(paths) = dialog.pick_files() {
            if let Some(parent) = paths.first().and_then(|path| path.parent()) {
                self.remember_opened_dir(parent);
            }
            self.add_files(paths);
        }
    }

    /// Добавляет выбранные файлы в конец текущего плейлиста, не затирая старые.
    fn add_files(&mut self, paths: Vec<PathBuf>) {
        // Пользователь уже выбрал файлы: докатывать старый плейлист в текущую
        // сессию не нужно, но недосчитанные пути прошлой сессии сохраняем —
        // иначе они пропадут из state.json навсегда.
        self.finalize_restore();
        self.restore_receiver = None;
        let mut added = 0usize;
        let mut rejected_unsupported = 0usize;
        let mut rejected_broken = 0usize;

        for path in paths {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !SUPPORTED_AUDIO_EXT.contains(&ext.as_str()) {
                rejected_unsupported += 1;
                continue;
            }

            match library::read_track(&path) {
                Ok(track) => {
                    // Дубликат — либо тот же файл (путь совпадает), либо
                    // другой файл с теми же тегами (название/исполнитель/
                    // альбом/длительность). Такие треки пропускаем.
                    if self.tracks.iter().any(|t| {
                        t.path == track.path
                            || (t.title == track.title
                                && t.artist == track.artist
                                && t.album == track.album
                                && t.duration == track.duration)
                    }) {
                        continue;
                    }

                    // Файл стал доступен — убираем его из недоступных, чтобы
                    // не сохранить один путь дважды.
                    self.missing_playlist_paths
                        .retain(|missing| missing != &track.path);
                    self.tracks.push(track);
                    added += 1;
                }
                Err(_) => {
                    rejected_broken += 1;
                }
            }
        }

        self.status = match (added, rejected_unsupported, rejected_broken) {
            (0, 0, 0) => tr("Could not add files", "Не удалось добавить файлы").to_string(),
            (a, 0, 0) => format!("{} {a}", tr("Files added:", "Добавлено файлов:")),
            (a, u, 0) => format!(
                "{} {a}, {} {u}",
                tr("Added:", "Добавлено:"),
                tr("skipped (not audio):", "отклонено (не аудио):")
            ),
            (a, 0, b) => format!(
                "{} {a}, {} {b}",
                tr("Added:", "Добавлено:"),
                tr("skipped (broken):", "отклонено (битые):")
            ),
            (a, u, b) => format!(
                "{} {a}, {} {u}, {} {b}",
                tr("Added:", "Добавлено:"),
                tr("skipped (format):", "отклонено (формат):"),
                tr("skipped (broken):", "отклонено (битые):")
            ),
        };

        // Плейлист изменился — сразу пишем state.json, не дожидаясь 30 секунд
        // и не полагаясь на закрытие окна.
        self.save_state_if_changed();
    }

    /// Запуск сканирования в отдельном потоке.
    fn start_scan(&mut self, directory: PathBuf) {
        // Сканирование заменит плейлист целиком — фоновое восстановление
        // старого списка больше не нужно. Недосчитанные пути держим до
        // успешного результата: если сканирование упадёт, плейлист цел.
        self.finalize_restore();
        self.restore_receiver = None;

        let (tx, rx) = mpsc::channel();

        self.scan_receiver = Some(rx);
        self.is_scanning = true;

        self.status = tr("Scanning library...", "Сканирование библиотеки...").to_string();

        thread::spawn(move || {
            let result = scan_directory(&directory);
            let _ = tx.send(result);
        });
    }

    /// Проверка результата сканирования.
    fn update_scan(&mut self) {
        let result = self
            .scan_receiver
            .as_ref()
            .map(|receiver| receiver.try_recv());

        match result {
            Some(Ok(scan_result)) => {
                self.scan_receiver = None;
                self.is_scanning = false;

                match scan_result {
                    Ok(tracks) => {
                        let count = tracks.len();

                        self.tracks = tracks;
                        self.cover_textures.clear();
                        self.selected_track = None;
                        self.current_track = None;
                        // Новый плейлист заменил старый целиком: недоступные
                        // пути прошлой сессии больше не нужны.
                        self.missing_playlist_paths.clear();
                        // Старый трек в новом списке отсутствует — без Stop
                        // он играл бы без строки и без автоперехода.
                        self.audio.send(AudioCommand::Stop);

                        self.status =
                            format!("{} {count}", tr("Tracks loaded:", "Загружено треков:"));
                        // Новый плейлист сразу сохраняем: раньше запись
                        // ждала 30-секундного таймера или закрытия окна.
                        self.save_state_if_changed();
                    }
                    Err(err) => {
                        self.status =
                            format!("{} {err}", tr("Scan error:", "Ошибка сканирования:"));
                    }
                }
            }
            Some(Err(mpsc::TryRecvError::Empty)) => {}
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.scan_receiver = None;
                self.is_scanning = false;
                self.status = tr(
                    "Scan thread failed",
                    "Поток сканирования завершился с ошибкой",
                )
                .to_string();
            }
            None => {}
        }
    }
    /// Проверка результата фонового восстановления треков из прошлой сессии.
    /// Отдельный канал от сканирования — не мешает обычному выбору папки.
    fn update_restore(&mut self) {
        if self.restore_receiver.is_none() {
            return;
        }

        let mut finished = false;

        if let Some(receiver) = &self.restore_receiver {
            loop {
                match receiver.try_recv() {
                    Ok(track) => {
                        self.tracks.push(track);
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        finished = true;
                        break;
                    }
                }
            }
        }

        if finished {
            self.restore_receiver = None;
            self.finalize_restore();
            // Сразу фиксируем восстановленный список на диске.
            self.save_state_if_changed();
            if !self.tracks.is_empty() {
                self.status = format!(
                    "{} {}",
                    tr("Tracks loaded:", "Загружено треков:"),
                    self.tracks.len()
                );
            }
        }
    }

    /// Подводит итог восстановлению: пути прошлой сессии, которые так и не
    /// стали треками, запоминаем как недоступные и возвращаем при сохранении.
    fn finalize_restore(&mut self) {
        if self.saved_playlist_paths.is_empty() {
            return;
        }

        let restored: HashSet<&Path> = self
            .tracks
            .iter()
            .map(|track| track.path.as_path())
            .collect();
        let missing: Vec<PathBuf> = self
            .saved_playlist_paths
            .iter()
            .filter(|path| !restored.contains(path.as_path()))
            .cloned()
            .collect();

        self.missing_playlist_paths.extend(missing);
        self.saved_playlist_paths.clear();
    }

    // ---------- Отрисовка ----------

    /// Левый сайдбар: название приложения и кнопки выбора музыкальных файлов.
    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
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

    /// Создаёт иконку трея, если её ещё нет.
    ///
    /// Трей создаётся при старте независимо от галочки, но создание может
    /// не удаться (нет прав в текущей среде) — тогда при включении галочки
    /// и при закрытии окна пробуем создать её заново.
    /// Возвращает, есть ли иконка после попытки.
    fn ensure_tray(&mut self) -> bool {
        if self.tray.is_some() {
            return true;
        }

        let (tray, menu_ids) = crate::create_tray();
        if let Some(ids) = menu_ids
            && let Some(mut slot) = lock_or_log!(self.menu_item_ids, "ID меню трея")
        {
            *slot = Some(ids);
        }
        self.tray = tray;
        self.tray.is_some()
    }

    /// Тёмный фрейм для модальных окон (настройки, предупреждения) — вместо
    /// стандартного светло-серого egui::Window.
    fn settings_window_frame(scale: f32) -> egui::Frame {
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
    fn render_settings_window(&mut self, ctx: &egui::Context) {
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

    /// Кэш пиксельной космической сцены. Текстуры пересобираются только при
    /// изменении пропорций области, а не каждый кадр.
    fn ensure_scene_textures(
        &mut self,
        ctx: &egui::Context,
        size: egui::Vec2,
    ) -> (egui::TextureHandle, egui::TextureHandle) {
        let aspect = (size.y / size.x.max(1.0)).clamp(0.2, 1.6);
        // Квантуем высоту по 32 пикселя: при зуме пропорции меняются на
        // считанные пиксели, и без квантования сцена пересобиралась бы на
        // каждом шаге масштаба — это заметный рывок.
        let height =
            (((scene::SCENE_WIDTH as f32 * aspect) / 32.0).round() * 32.0).max(128.0) as u32;
        let key = (scene::SCENE_WIDTH, height);
        if self.scene_texture.is_none() || self.scene_key != key {
            // Во время серии изменений масштаба сцену не пересобираем: она
            // растягивается из готовой текстуры (пиксель-арт это переживает),
            // а рендер откладывается до конца серии. Иначе каждый шаг
            // масштаба стоит ~130 мс в debug-сборке.
            //
            // Серия считается незавершённой, пока запланирован ещё один
            // шаг зума (zoom_apply_at) или не истёк settle-таймер после
            // последнего применённого шага. Когда оба условия спадают,
            // ниже выполняется ровно одна пересборка под точный key.
            let now = Instant::now();
            let zoom_pending = self.zoom_apply_at.is_some_and(|deadline| now < deadline);
            let hold_active = self.scene_hold_until.is_some_and(|until| now < until);
            if self.scene_texture.is_some() && (zoom_pending || hold_active) {
                if let Some(until) = self.scene_hold_until {
                    ctx.request_repaint_after(until.saturating_duration_since(now));
                } else if zoom_pending {
                    // Применение зума само запланирует перерисовку; просим
                    // кадр, чтобы не ждать следующего ввода.
                    ctx.request_repaint();
                }
                return (
                    self.scene_texture
                        .as_ref()
                        .expect("scene texture checked above")
                        .clone(),
                    self.moon_texture
                        .as_ref()
                        .expect("scene texture checked above")
                        .clone(),
                );
            }
            self.scene_hold_until = None;

            let image = scene::render_space_scene(height);
            self.scene_texture =
                Some(ctx.load_texture("space_scene", image, egui::TextureOptions::NEAREST));
            let moon = scene::render_moon(height);
            self.moon_texture =
                Some(ctx.load_texture("space_moon", moon, egui::TextureOptions::NEAREST));
            self.scene_key = key;
        }
        (
            self.scene_texture
                .as_ref()
                .expect("сцена создаётся в этой же функции")
                .clone(),
            self.moon_texture
                .as_ref()
                .expect("луна создаётся в этой же функции")
                .clone(),
        )
    }

    fn render_track_table(&mut self, ui: &mut egui::Ui) {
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
            self.error_streak = 0;
            self.play_track(index);
        }
    }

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
                    self.error_streak = 0;
                    self.prev_track();
                }
                center.add_space(gap);

                if play_pause_button(center, is_playing, big) {
                    // Ручное действие пользователя — начинаем счёт
                    // ошибок заново (внутри play_pause).
                    self.error_streak = 0;
                    let audio_state = self.audio.get_state();
                    self.play_pause(&audio_state);
                }
                center.add_space(gap);

                if skip_button(center, true, small) {
                    // Ручное переключение сбрасывает серию ошибок;
                    // авто-переключение (advance_after_finish) — нет.
                    self.error_streak = 0;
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
    fn render_control_panel(&mut self, ui: &mut egui::Ui) {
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

    /// Глобальные горячие клавиши плеера.
    ///
    /// Вызывается из `ui()` после `check_track_finished` и до отрисовки
    /// панелей. `consume_key` выкупает события из `InputState`, поэтому
    /// сфокусированные виджеты их уже не получат — двойного срабатывания
    /// (например, Space на сфокусированной кнопке) не будет.
    fn handle_hotkeys(&mut self, ctx: &egui::Context, audio_state: &AudioState) {
        // В текстовом поле (поиск, имя плейлиста) клавиши принадлежат полю.
        // Проверяем именно TextEdit, а не любой фокус: после клика по строке
        // таблицы фокус тоже есть, но Space/Del должны работать.
        if ctx.text_edit_focused() {
            return;
        }

        // В открытых настройках/предупреждении не перехватываем Space:
        // иначе нельзя будет активировать кнопки с клавиатуры.
        if self.show_settings || self.pending_tray_warning {
            return;
        }

        // Space: play/pause. Повтор игнорируем — иначе удержание клавиши
        // будет многократно переключать воспроизведение.
        if consume_key(ctx, egui::Modifiers::NONE, egui::Key::Space, false) {
            self.play_pause(audio_state);
        }

        // Ctrl+←/→: предыдущий/следующий трек. Повтор разрешён: удержание
        // стрелки удобно листает треки.
        if consume_key(ctx, egui::Modifiers::COMMAND, egui::Key::ArrowLeft, true) {
            self.error_streak = 0;
            self.prev_track();
        }
        if consume_key(ctx, egui::Modifiers::COMMAND, egui::Key::ArrowRight, true) {
            self.error_streak = 0;
            self.next_track();
        }

        // Ctrl+↑/↓: громкость шагом 5%. На диск не пишем каждый кадр —
        // это сделает штатный 30-секундный таймер или выход.
        let mut volume_delta = 0.0_f32;
        if consume_key(ctx, egui::Modifiers::COMMAND, egui::Key::ArrowUp, true) {
            volume_delta += 0.05;
        }
        if consume_key(ctx, egui::Modifiers::COMMAND, egui::Key::ArrowDown, true) {
            volume_delta -= 0.05;
        }
        if volume_delta != 0.0 {
            self.volume = (self.volume + volume_delta).clamp(0.0, 1.0);
            self.audio.send(AudioCommand::SetVolume(self.volume));
        }

        // Delete: удалить выбранный трек. Повтор игнорируем, чтобы удержание
        // клавиши не удаляло треки пачкой.
        if consume_key(ctx, egui::Modifiers::NONE, egui::Key::Delete, false)
            && let Some(index) = self.selected_track
        {
            self.delete_track(index);
        }
    }
}

/// Выкупает из очереди событий нажатие клавиши с нужными модификаторами.
///
/// В отличие от `InputState::consume_key`, умеет игнорировать key-repeat:
/// событие всё равно удаляется из очереди (чтобы не досталось виджетам),
/// но `true` возвращается только для первого нажатия, если `allow_repeat`
/// выключен.
fn consume_key(
    ctx: &egui::Context,
    modifiers: egui::Modifiers,
    key: egui::Key,
    allow_repeat: bool,
) -> bool {
    ctx.input_mut(|input| {
        let mut triggered = false;

        input.events.retain(|event| {
            let egui::Event::Key {
                key: event_key,
                pressed: true,
                repeat,
                modifiers: event_modifiers,
                ..
            } = event
            else {
                return true;
            };

            if *event_key != key || !event_modifiers.matches_logically(modifiers) {
                return true;
            }

            // Событие всегда выкупаем, чтобы оно не досталось виджетам.
            if allow_repeat || !*repeat {
                triggered = true;
            }
            false
        });

        triggered
    })
}

impl eframe::App for MusicPlayerApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Панель трея прозрачная и рисует только карточки. Главное окно
        // закрашивает весь кадр своим фоном, поэтому альфа ему не мешает.
        [0.0, 0.0, 0.0, 0.0]
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // Иконка окна (и кнопки на панели задач). eframe ставит её только
        // когда окно активно (GetActiveWindow), а при запуске из терминала
        // окно открывается без фокуса — тогда кнопка остаётся с пустой
        // иконкой. Ставим сами по PID; повторяем, пока окно не появится.
        #[cfg(target_os = "windows")]
        if !self.icon_applied
            && let Some(icon) = &self.window_icon
        {
            self.icon_applied = crate::apply_window_icon(icon);
        }
        #[cfg(not(target_os = "windows"))]
        {
            self.icon_applied = true;
        }

        // Гасим белые tooltip'ы: тёмный фон в стиле приложения.
        // В egui 0.34 tooltip берёт цвета из Style::visuals, но не все
        // переопределения из main.rs долетают до него (Frame::popup
        // использует отдельные поля). Меняем глобальный стиль на кадр.
        ctx.global_style_mut(|style| {
            style.visuals.extreme_bg_color = egui::Color32::from_rgb(10, 10, 15); // SIDEBAR_BG
            style.visuals.window_fill = egui::Color32::from_rgb(10, 10, 15);
            style.visuals.window_stroke =
                egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(35, 43, 65)); // BORDER
            style.visuals.widgets.noninteractive.fg_stroke.color =
                egui::Color32::from_rgb(225, 235, 250); // PRIMARY_TEXT
            style.visuals.widgets.inactive.fg_stroke.color = egui::Color32::from_rgb(225, 235, 250);
        });

        ui.painter().rect_filled(
            ui.max_rect(),
            egui::CornerRadius::ZERO,
            egui::Color32::from_rgb(10, 10, 15),
        );

        if !self.base_style_captured {
            self.base_style = (*ctx.global_style()).clone();
            self.base_style_captured = true;
        }

        if let Some(mut wake_ctx) = lock_or_log!(self.wake_ctx, "wake_ctx") {
            *wake_ctx = Some(ctx.clone());
        }

        let tray_requests = lock_or_log!(self.tray_requests, "запросы трея")
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        let mut want_show = false;
        let mut want_quit = false;
        let mut want_play_pause = false;
        let mut want_next = false;
        let mut want_prev = false;
        for request in tray_requests {
            match request {
                TrayRequest::Show => want_show = true,
                TrayRequest::Quit => want_quit = true,
                TrayRequest::PlayPause => want_play_pause = true,
                TrayRequest::Next => want_next = true,
                TrayRequest::Prev => want_prev = true,
                TrayRequest::SetVolume(volume) => {
                    // Звук уже применён напрямую из панели трея (там же, где
                    // двигается ползунок). Здесь только синхронизируем
                    // громкость главного окна для слайдера и сохранения,
                    // чтобы после отпускания не проигрывать очередь старых
                    // значений в аудиопоток.
                    self.volume = volume.clamp(0.0, 1.0);
                }
                TrayRequest::ShowPanel {
                    x,
                    y,
                    width,
                    height,
                } => self.open_tray_panel(&ctx, x, y, width, height),
            }
        }
        // Двойной клик разворачивает окно и не должен оставлять панель висеть.
        if want_show {
            self.close_tray_panel();
        }

        // Крестик: состояние фиксируем сразу, до скрытия в трей или выхода.
        // Если трей включён, но иконки нет (не удалось создать при старте),
        // пробуем создать её ещё раз — без иконки прятать окно некуда.
        let close_requested = ctx.input(|i| i.viewport().close_requested());
        if close_requested && !self.quitting {
            if self.tray_enabled {
                self.ensure_tray();
            }
            self.save_state_now();
            if self.tray_enabled && self.tray.is_some() {
                // ВАЖНО: CancelClose и Visible(false) нельзя отправлять одним
                // пакетом в кадре, который реагирует на только что пришедшее
                // системное событие закрытия — на некоторых бэкендах (winit)
                // Visible(false) в этом случае теряется, и окно остаётся
                // открытым, будто клика не было (чаще всего это видно именно
                // на первом закрытии после старта, пока очередь viewport-команд
                // ещё не "устоялась"). Поэтому в этом кадре только отменяем
                // закрытие, а прячем окно уже на СЛЕДУЮЩЕМ кадре.
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.pending_hide_to_tray = true;
                ctx.request_repaint();
            }
        }

        if self.pending_hide_to_tray {
            self.pending_hide_to_tray = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        if want_show {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        if want_quit {
            self.quitting = true;
            self.save_state_now();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        self.render_settings_window(&ctx);

        let zoom_delta = ctx.input(|i| i.zoom_delta());
        if zoom_delta != 1.0 {
            let ctrl_held = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
            self.zoom_gesture_ctrl |= ctrl_held;
            self.pending_zoom += zoom_delta.ln();
            let step_ln = 1.05_f32.ln();
            let steps = (self.pending_zoom / step_ln).trunc();
            if steps != 0.0 {
                let target = (i32::from(self.ui_scale_step) + steps as i32)
                    .clamp(0, i32::from(UI_SCALE_STEP_COUNT) - 1);
                self.ui_scale_step = target as u16;
                self.pending_zoom -= steps * step_ln;
                // Стиль не пересобираем на каждом шаге колеса: каждый новый
                // размер шрифта навсегда оставляет глифы в font atlas epaint.
                // Копим жест и применяем его после паузы или по отпусканию Ctrl.
                self.zoom_apply_at = Some(Instant::now() + Duration::from_millis(150));
                ctx.request_repaint_after(Duration::from_millis(150));
            }
        }

        if self.ui_scale_step != self.applied_ui_scale_step {
            let ctrl_held = ctx.input(|i| i.modifiers.ctrl || i.modifiers.command);
            let ctrl_released = self.zoom_gesture_ctrl && !ctrl_held;
            let now = Instant::now();
            let deadline_passed = self.zoom_apply_at.map_or(true, |deadline| now >= deadline);
            if ctrl_released || deadline_passed {
                let step = self.ui_scale_step;
                self.apply_ui_scale_step(step, &ctx);
            } else if let Some(deadline) = self.zoom_apply_at {
                ctx.request_repaint_after(deadline.saturating_duration_since(now));
            }
        }
        self.update_scan();
        self.update_restore();
        self.update_covers(&ctx);

        if self.last_periodic_save.elapsed() >= Duration::from_secs(30) {
            self.save_state_if_changed();
            self.last_periodic_save = Instant::now();
        }

        let audio_state = self.audio.get_state();

        // Команды из трея выполняем на UI-потоке теми же методами, что и
        // кнопки окна: системный обработчик только положил запрос в очередь.
        if want_play_pause {
            self.play_pause(&audio_state);
        }
        if want_prev {
            self.error_streak = 0;
            self.prev_track();
        }
        if want_next {
            self.error_streak = 0;
            self.next_track();
        }

        if let Some(error) = &audio_state.error {
            self.status = error.clone();
        }
        self.check_track_finished(&audio_state);

        // Меню и подсказка иконки обновляются только при реальном изменении
        // текста (сравнение внутри Tray::update_status).
        self.sync_tray_status(&ctx, &audio_state);

        // Горячие клавиши обрабатываем после авто-переключения трека,
        // но до отрисовки панелей: consume_key выкупает события, поэтому
        // сфокусированные виджеты их уже не увидят.
        self.handle_hotkeys(&ctx, &audio_state);

        // Правка А: пересчитываем стиль только при изменении ui_scale,
        // а не каждый кадр. base_style — кастомный стиль из main.rs.
        if (self.applied_ui_scale - self.last_ui_scale).abs() > 0.0001 {
            let s = self.applied_ui_scale;
            let mut style = self.base_style.clone();
            for font in style.text_styles.values_mut() {
                font.size *= s;
            }
            style.spacing.item_spacing *= s;
            style.spacing.button_padding *= s;
            style.spacing.interact_size *= s;
            style.spacing.slider_width *= s;
            ctx.set_global_style(style);
            self.last_ui_scale = s;
        }
        self.render_sidebar(ui);
        self.render_control_panel(ui);
        self.render_track_table(ui);
        self.render_tray_panel(&ctx);

        let (visible, minimized) = ctx.input(|i| {
            let vp = i.viewport();
            (vp.visible().unwrap_or(true), vp.minimized.unwrap_or(false))
        });

        let window_shown = visible && !minimized;

        // Анимация неба должна идти в темпе дисплея: при 20 FPS облако на
        // медленных скоростях успевало «замереть» на 2–3 кадра и потом
        // прыгнуть на пиксель — это и читалось как рывок. 16 мс даёт ~60 FPS,
        // а сцена и луна остаются закэшированными, так что лишней работы нет.
        // 1 с — окно скрыто; панель трея обновляется по событиям.
        let repaint_delay = if self.tray_panel_open() {
            Duration::from_millis(200)
        } else if !window_shown {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(33)
        };
        ctx.request_repaint_after(repaint_delay);

        use egui::emath::GuiRounding as _;

        let ppp = ctx.pixels_per_point();
        // Ширина в 1 физический пиксель на любом DPI (1.0, 1.25, 1.5, 2.0...).
        let hairline = 1.0 / ppp;
        let line_stroke = egui::Stroke::new(hairline, BORDER);

        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("paint_lines"),
        ));

        if self.sidebar_rect != egui::Rect::NOTHING {
            let split_x = self.sidebar_rect.right().round_to_pixel_center(ppp);
            painter.vline(split_x, self.sidebar_rect.y_range(), line_stroke);
            if self.central_rect != egui::Rect::NOTHING {
                let gap_left = self.sidebar_rect.right();
                let gap_right = self.central_rect.left();
                if gap_right - gap_left > 0.5 {
                    let gap = egui::Rect::from_min_max(
                        egui::pos2(gap_left, self.sidebar_rect.top()),
                        egui::pos2(gap_right, self.sidebar_rect.bottom()),
                    );
                    painter.rect_filled(gap, egui::CornerRadius::ZERO, SIDEBAR_BG);
                }
            }
        }

        // Внешний контур окна: тонкая фиолетовая рамка со скруглением.
        // Нижняя панель рисует собственную границу, поэтому линию над ней
        // не дублируем.
        let outer = ctx.content_rect().shrink(0.5 / ppp);
        painter.rect_stroke(
            outer,
            egui::CornerRadius::same(4),
            egui::Stroke::new(1.0_f32, BORDER),
            egui::StrokeKind::Inside,
        );
    }

    /// Штатное завершение (крестик без трея, выход ОС): сохраняем состояние,
    /// не полагаясь только на 30-секундный таймер и `Drop`.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_state_now();
    }
}
impl Drop for MusicPlayerApp {
    fn drop(&mut self) {
        // Пишем только если состояние действительно изменилось с прошлого
        // сохранения (периодического, при сворачивании в трей или выходе).
        self.save_state_if_changed();
    }
}
// ================= Кастомные виджеты (Painter) =================

/// Стабильный целочисленный hash для детерминированного псевдослучайного фона.
/// Не требует rand и не создаёт новых значений между кадрами.
#[allow(dead_code)]
fn pixel_hash(mut value: u32) -> u32 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7FEB_352D);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846C_A68B);
    value ^= value >> 16;
    value
}

#[allow(dead_code)]
fn hash_unit(value: u32) -> f32 {
    (pixel_hash(value) & 0x00FF_FFFF) as f32 / 16_777_215.0
}
/// Рисует пиксельные звёзды, облака и комету.
#[allow(dead_code)]
fn paint_pixel_stars(painter: &egui::Painter, rect: egui::Rect, time: f64) {
    const STAR_COUNT: u32 = 76;

    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }

    // ---------- КОЛЛЕКЦИЯ ОБЛАКОВ ----------
    // 1 = тень/внутренняя тёмная, 2 = тело, 3 = кромка (светлая обводка),
    // 4 = дымка/дырки, 5 = яркий блик

    // 1. Большое панорамное облако с нижними клубами и рефлексной обводкой
    const CLOUD_1: &[&str] = &[
        "......................................................5555555555555555..................................",
        "...................................................5555555555555555555555...............................",
        "..................................................55544444444444444444445555............................",
        "................55555555.........................55544444444433333444444445555..........................",
        ".............55555555555555.........55555555....55444444443333333333344444445555........................",
        "...........555444444444444555.....555555555555555444444333333222223333334444445555......................",
        "........555444444444444444445555554444444444444444443333332222222222233333344444555.....................",
        "......555444444333333444444444444444333333444444443333322222222222222222333333444555....................",
        "....554444433333333333334444444333333333333333333333222222222222222222222233333344555...................",
        "...55444333333222222333333333333322222223333333333222222222222333333322222222333344555..................",
        "..5444333332222222222223333333222222222222233333222222222222333333333322222222233344555.................",
        ".544333322222222222222222222222222222222222222222222222222222222222222222222222223334455................",
        "5433332222222222222222222222222222222222222222222222222222222222222222222222222222233445................",
        "4333222222222222222333333322222222222222333333332222222222222222222222222222222222223345................",
        "322222222222222223333333333322222222223333333333332222222222222222222222222222222222234.................",
        "312222222222222222222222222222222222222222222222222222222222222222222222222222222222213.................",
        ".4312222222222222111222222222222221111222222222222222211112222222222222211112222222134..................",
        "...431122222222111331112222222211133111222222222222111331112222222222111331112221134....................",
        ".....4311122211134..4311122211134....4311122222211134....43111222211134....4311134......................",
        "........4333334........4333334..........4333333334..........43333334....................................",
    ];

    // 2. Вихревое облако с чёткой светлой окантовкой нижних дуг
    const CLOUD_2: &[&str] = &[
        "...............55555555555555.....................................",
        "............55544444444444444555..................................",
        "..........554443333333333333344455................................",
        "........5544332222244444422222334455..............................",
        ".......544332222244333333442222233445.............................",
        "......5433222222332222222233222223345............555555555........",
        ".....54322222222222225555222222222345.........555444444444555.....",
        ".....54322222222222254444522222223345.......5544433333333344455...",
        "......543322222222224333342222223345......55443322224444222233445.",
        ".......5443322222222233332222233445.....55443322224433334422223345",
        "......55444333222222222222223344555....544332222223322223322222234",
        "....55443333333322222222223333334455..5433222222222222222222222234",
        "..5544332222444422222222222222222334554322222222222222222222222234",
        ".54332222244333344222222222222222223443222222222222222222222222234",
        "543222222233222233222222222222222222222222222222222222222222222345",
        "43222222222222222222222222222222222222222222222222222222222222345.",
        "3122222222222222222222222222222222222222222222222222222222222134..",
        ".4312222222211122222222222211112222222222211122222222222222134....",
        "...431122211133111222222211133111222222211133111222222221134......",
        ".....4333334....431112211134...431112211134...431112211134........",
        "...................433334.........433334.........433334...........",
    ];

    // 3. Длинная капля с обведённым хвостом и нижними клубами
    const CLOUD_3: &[&str] = &[
        ".......5555555555555..............................................",
        ".....555444444444444555...........................................",
        "...5544433333333333344455.........................................",
        "..55443322224444442222334455......................................",
        ".544332222443333334422223344555...................................",
        "54332222223322222233222222333445555555555555555555555.............",
        "4322222222222222222222222222333444444444444444444444455555........",
        "32222222222222222222222222222223333333333333333333333444445555....",
        "32222222222244444442222222222222222222244444444422222233334444555.",
        "312222222224333333342222222222222222224333333333422222222233334445",
        ".43122222223222222232222222222222222223222222222322222222222222334",
        "...431122222222111222222222211112222222222111122222222211112222134",
        ".....4311122211134311222221113331122222111333112222211133311134...",
        "........4333334.....43333334.....43333334.....43333334............",
    ];

    // 4. Двойная лента со сдвигом и мягкой подсветкой дна
    const CLOUD_4: &[&str] = &[
        "......................5555555555555555555555555...........",
        "...................5554444444444444444444444444555........",
        "....5555555555555554433333333333333333333333333444555.....",
        "..55444444444444444322222244444444442222222222223344455...",
        ".5433333333333333332222224333333333342222222222222333445..",
        "54322222444444222222222223222222222232222222222222222334..",
        "43222224333333422222222222222222222222222222222222222213..",
        "3122222222222222222222222222222222222222222222222222134...",
        ".431222222111222222222111122222222111133333333333334......",
        "...4311211133111222211133311122211134.....................",
        ".....43334.....433334......433334.........................",
    ];

    let all_clouds: [&[&str]; 4] = [CLOUD_1, CLOUD_2, CLOUD_3, CLOUD_4];

    // (y_ratio, pixel_size, speed, phase, cloud_index)
    let cloud_layers = [
        (0.05_f32, 0.9_f32, 3.0_f64, 0.00_f64, 0), // CLOUD_1 — огромное сверху
        (0.35_f32, 1.8_f32, 5.0_f64, 0.35_f64, 1), // CLOUD_2 — вихревое
        (0.60_f32, 2.2_f32, 4.0_f64, 0.70_f64, 2), // CLOUD_3 — капля
        (0.85_f32, 2.6_f32, 6.5_f64, 0.15_f64, 3), // CLOUD_4 — двойная лента
    ];

    for (y_ratio, pixel_size, speed, phase, cloud_idx) in cloud_layers {
        let mask = all_clouds[cloud_idx];
        let grid_w = mask[0].len();
        let cloud_width = grid_w as f32 * pixel_size;

        let x = rect.left()
            + (time * speed + phase * rect.width() as f64)
                .rem_euclid(rect.width() as f64 + cloud_width as f64) as f32;

        let y = rect.top() + rect.height() * y_ratio;

        for (row, line) in mask.iter().enumerate() {
            let bytes = line.as_bytes();
            let mut col = 0;

            while col < bytes.len() {
                let ch = bytes[col];
                let color = match ch {
                    b'1' => egui::Color32::from_rgba_unmultiplied(10, 15, 25, 40),
                    b'2' => egui::Color32::from_rgba_unmultiplied(35, 40, 70, 70),
                    b'3' => egui::Color32::from_rgba_unmultiplied(60, 65, 110, 80),
                    b'4' => egui::Color32::from_rgba_unmultiplied(70, 50, 100, 60),
                    b'5' => egui::Color32::from_rgba_unmultiplied(130, 140, 200, 100),
                    _ => {
                        col += 1;
                        continue;
                    }
                };

                let start = col;
                while col < bytes.len() && bytes[col] == ch {
                    col += 1;
                }
                // ...
                let run_len = col - start;

                let px = x + start as f32 * pixel_size;
                let py = y + row as f32 * pixel_size;
                let w = run_len as f32 * pixel_size;

                if px + w < rect.left() || px > rect.right() {
                    continue;
                }

                painter.rect_filled(
                    egui::Rect::from_min_size(egui::pos2(px, py), egui::vec2(w, pixel_size)),
                    egui::CornerRadius::ZERO,
                    color,
                );
            }
        }
    }

    // ---------- ЗВЁЗДЫ ----------
    for index in 0..STAR_COUNT {
        let hash = pixel_hash(index.wrapping_add(0x9E37_79B9));
        let nx = (hash & 0xFFFF) as f32 / 65_535.0;
        let ny = ((hash >> 16) & 0xFFFF) as f32 / 65_535.0;
        let size = if hash % 5 == 0 {
            3.0_f32
        } else if hash % 3 == 0 {
            2.0_f32
        } else {
            1.0_f32
        };

        let phase = time as f32 * 0.42 + index as f32 * 1.731 + hash_unit(hash) * 10.0;
        let alpha = (30.0_f32 + phase.sin() * 10.0_f32).round() as u8;
        let (red, green, blue) = match hash % 3 {
            0 => (112, 176, 255),
            1 => (255, 255, 255),
            _ => (180, 140, 255),
        };
        let color = egui::Color32::from_rgba_unmultiplied(red, green, blue, alpha);

        let x = rect.left() + nx * (rect.width() - size).max(0.0);
        let y = rect.top() + ny * (rect.height() - size).max(0.0);
        let star_rect = egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(size, size));
        painter.rect_filled(star_rect, egui::CornerRadius::ZERO, color);
    }

    // ---------- КОМЕТА ----------
    paint_pixel_comet(painter, rect, time);
}
/// Возвращает номер цикла и прогресс полёта активной кометы.
/// Сдвиг запуска в каждом восьмисекундном слоте — от 0 до 1 секунды,
/// поэтому интервалы между появлениями составляют примерно от 7 до 9 секунд.
#[allow(dead_code)]
fn pixel_comet_progress(time: f64) -> Option<(u32, f32)> {
    const SLOT_SECONDS: f64 = 8.0;
    const FLIGHT_SECONDS: f32 = 1.05;

    if time < 0.0 {
        return None;
    }

    let cycle = (time / SLOT_SECONDS).floor() as u32;
    let in_slot = (time - cycle as f64 * SLOT_SECONDS) as f32;
    let seed = cycle.wrapping_add(0xA511_E9B3);
    let launch_delay = hash_unit(seed);
    let elapsed = in_slot - launch_delay;

    if elapsed < 0.0 || elapsed > FLIGHT_SECONDS {
        None
    } else {
        Some((cycle, (elapsed / FLIGHT_SECONDS).clamp(0.0, 1.0)))
    }
}

/// Один короткий метеор за цикл, летящий по диагонали вниз-вправо.
#[allow(dead_code)]
fn paint_pixel_comet(painter: &egui::Painter, rect: egui::Rect, time: f64) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }

    let (cycle, progress) = match pixel_comet_progress(time) {
        Some(state) => state,
        None => return,
    };
    let seed = cycle.wrapping_add(0xA511_E9B3);
    let start_x_norm = 0.04 + hash_unit(seed ^ 0x68BC_21EB) * 0.72;
    let start_y_norm = 0.02 + hash_unit(seed ^ 0x02E5_BE93) * 0.18;
    let travel_x_norm = 0.16 + hash_unit(seed ^ 0x967A_889B) * 0.22;
    let travel_y_norm = 1.12 - start_y_norm;

    let travel = egui::vec2(rect.width() * travel_x_norm, rect.height() * travel_y_norm);
    let head = egui::pos2(
        rect.left() + rect.width() * start_x_norm + travel.x * progress,
        rect.top() + rect.height() * start_y_norm + travel.y * progress,
    );

    // Хвост расположен позади головы по диагонали движения; каждый сегмент —
    // отдельный чёткий квадрат с постепенно уменьшающейся прозрачностью.
    let trail = [
        (0.014_f32, 2.0_f32, 105_u8),
        (0.029_f32, 2.0_f32, 82_u8),
        (0.044_f32, 1.5_f32, 58_u8),
        (0.059_f32, 1.5_f32, 38_u8),
        (0.066_f32, 1.0_f32, 24_u8),
    ];

    for (distance, size, alpha) in trail {
        let center = head - travel * distance;
        let pixel = egui::Rect::from_center_size(center, egui::vec2(size, size));
        painter.rect_filled(
            pixel,
            egui::CornerRadius::ZERO,
            egui::Color32::from_rgba_unmultiplied(80, 175, 255, alpha),
        );
    }

    let head_rect = egui::Rect::from_center_size(head, egui::vec2(3.0, 3.0));
    painter.rect_filled(
        head_rect,
        egui::CornerRadius::ZERO,
        egui::Color32::from_rgba_unmultiplied(205, 235, 255, 210),
    );
    let core_rect = egui::Rect::from_center_size(head, egui::vec2(1.0, 1.0));
    painter.rect_filled(core_rect, egui::CornerRadius::ZERO, egui::Color32::WHITE);
}

/// Текст заголовка таблицы; использует Pixelify Sans из семейства Proportional.
/// Заголовок колонки таблицы. Размер растёт вместе с интерфейсом, но
/// чуть меньше строк: заголовки не должны спорить с содержимым.
fn table_header_text(label: &str, scale: f32) -> egui::RichText {
    egui::RichText::new(label)
        .size(14.0 * scale)
        .color(MUTED_TEXT)
}

/// Линейная интерполяция между двумя Color32 (поканально), t ∈ [0, 1].
/// Используется для плавного hover-перехода фона квадратных кнопок.
fn lerp_color(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let lerp_channel =
        |from: u8, to: u8| -> u8 { (from as f32 + (to as f32 - from as f32) * t).round() as u8 };
    egui::Color32::from_rgb(
        lerp_channel(a.r(), b.r()),
        lerp_channel(a.g(), b.g()),
        lerp_channel(a.b(), b.b()),
    )
}

fn thin_slider(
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

fn play_pause_button(ui: &mut egui::Ui, playing: bool, size: f32) -> bool {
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

fn skip_button(ui: &mut egui::Ui, forward: bool, size: f32) -> bool {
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

fn repeat_button(ui: &mut egui::Ui, mode: PlayMode, size: f32) -> bool {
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

/// Иконка для кнопок сайдбара.
#[derive(Clone, Copy)]
enum SidebarIcon {
    Folder,
    Plus,
}

fn draw_music_note_icon(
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

fn draw_trash_icon(painter: &egui::Painter, center: egui::Pos2, size: f32, color: egui::Color32) {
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
    }
}

/// Иконка динамика для ползунка громкости в сайдбаре.
fn draw_speaker_icon(painter: &egui::Painter, center: egui::Pos2, size: f32, color: egui::Color32) {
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

#[cfg(test)]
mod hotkey_tests {
    use super::consume_key;
    use eframe::egui;

    fn key_event(key: egui::Key, repeat: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat,
            modifiers,
        }
    }

    /// Space не должен срабатывать на key-repeat: удержание клавиши иначе
    /// многократно переключало бы play/pause. Повтор всё равно выкупается
    /// из очереди, чтобы не достаться сфокусированному виджету.
    #[test]
    fn space_repeat_triggers_only_once() {
        let ctx = egui::Context::default();
        let mut triggered = 0usize;

        let input = egui::RawInput {
            events: vec![
                key_event(egui::Key::Space, false, egui::Modifiers::NONE),
                key_event(egui::Key::Space, true, egui::Modifiers::NONE),
            ],
            ..Default::default()
        };

        let _ = ctx.run_ui(input, |ui| {
            if consume_key(ui.ctx(), egui::Modifiers::NONE, egui::Key::Space, false) {
                triggered += 1;
            }
        });

        assert_eq!(triggered, 1);
    }

    /// Ctrl+стрелка должна матчиться через `COMMAND`: на Windows/Linux
    /// egui-winit выставляет и `ctrl`, и `command` одновременно.
    #[test]
    fn ctrl_arrow_is_consumed_with_command_modifier() {
        let ctx = egui::Context::default();
        let mut triggered = 0usize;

        let windows_ctrl = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };

        let input = egui::RawInput {
            events: vec![key_event(egui::Key::ArrowRight, false, windows_ctrl)],
            ..Default::default()
        };

        let _ = ctx.run_ui(input, |ui| {
            if consume_key(
                ui.ctx(),
                egui::Modifiers::COMMAND,
                egui::Key::ArrowRight,
                true,
            ) {
                triggered += 1;
            }
        });

        assert_eq!(triggered, 1);
    }
}

#[cfg(test)]
mod ui_scale_tests {
    use super::{UI_SCALE_STEP_COUNT, ui_scale_from_step, ui_scale_step_from_scale};

    /// Лестница начинается с 0.8, заканчивается на 2.0 и монотонно растёт.
    #[test]
    fn scale_ladder_is_25_monotonic_steps() {
        assert_eq!(UI_SCALE_STEP_COUNT, 25);
        assert_eq!(ui_scale_from_step(0), 0.8);
        assert_eq!(ui_scale_from_step(UI_SCALE_STEP_COUNT - 1), 2.0);

        let mut previous = f32::NEG_INFINITY;
        for step in 0..UI_SCALE_STEP_COUNT {
            let scale = ui_scale_from_step(step);
            assert!(scale > previous, "ступень {step} должна быть больше");
            previous = scale;
        }
    }

    /// Старое дробное значение загружается ближайшей ступенью.
    #[test]
    fn saved_fractional_scale_is_quantized() {
        assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(1.4)), 1.4);
        assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(1.0)), 1.0);
        assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(1.43)), 1.45);
        assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(0.5)), 0.8);
        assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(2.7)), 2.0);
    }

    /// Каждая ступень переживает сохранение и загрузку без сдвига.
    #[test]
    fn every_step_round_trips() {
        for step in 0..UI_SCALE_STEP_COUNT {
            let scale = ui_scale_from_step(step);
            assert_eq!(
                ui_scale_step_from_scale(scale),
                step,
                "ступень {step} ({scale}) не должна сдвигаться"
            );
            assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(scale)), scale);
        }
    }

    /// NaN/бесконечность не должны ломать загрузку: берём 1.0.
    #[test]
    fn non_finite_scale_falls_back_to_default() {
        assert_eq!(ui_scale_from_step(ui_scale_step_from_scale(f32::NAN)), 1.0);
        assert_eq!(
            ui_scale_from_step(ui_scale_step_from_scale(f32::INFINITY)),
            1.0
        );
    }
}
