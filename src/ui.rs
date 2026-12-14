// ui.rs
use crate::TrayHandle;
use crate::audio::{AudioCommand, AudioController};
use crate::i18n::{self, tr};
use crate::library::Track;
use crate::state::{self, Playlist};
use crate::{TrayMenuIds, TrayRequest, TrayRequests};
use eframe::egui;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod covers;
mod hotkeys;
mod library_ops;
mod persistence;
mod playback;
mod playlists;
mod scene;
mod settings;
mod sidebar;
mod table;
mod transport;
mod tray_panel;
mod widgets;
mod youtube;

pub(crate) use tray_panel::{TrayPanel, TrayPanelState, hide_tray_panel_window_now};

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

    /// Сколько треков подряд завершились ошибкой. Счётчик сбрасывается
    /// только подтверждённым воспроизведением или ручным действием, чтобы
    /// плейлист из битых файлов не крутился бесконечно в RepeatAll.
    error_streak: playback::ErrorStreak,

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
    /// Окно YouTube: метаданные и скачивание одного аудио (этапы 1–2).
    youtube: youtube::YoutubeState,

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

/// Разобранная пачка запросов трея.
///
/// Отдельный тип позволяет проверить порядок/приоритет команд без окна:
/// `logic()` собирает пачку и применяет её к приложению.
#[derive(Debug, Default, PartialEq)]
struct TrayRequestBatch {
    show: bool,
    quit: bool,
    play_pause: bool,
    next: bool,
    prev: bool,
    hide_panel: bool,
    show_panel: Option<(f64, f64, f64, f64)>,
    volume: Option<f32>,
}

impl TrayRequestBatch {
    fn collect(requests: impl IntoIterator<Item = TrayRequest>) -> Self {
        let mut batch = Self::default();
        for request in requests {
            match request {
                TrayRequest::Show => batch.show = true,
                TrayRequest::Quit => batch.quit = true,
                TrayRequest::PlayPause => batch.play_pause = true,
                TrayRequest::Next => batch.next = true,
                TrayRequest::Prev => batch.prev = true,
                TrayRequest::SetVolume(volume) => batch.volume = Some(volume),
                TrayRequest::ShowPanel {
                    x,
                    y,
                    width,
                    height,
                } => batch.show_panel = Some((x, y, width, height)),
                TrayRequest::HidePanel => batch.hide_panel = true,
            }
        }
        batch
    }

    fn saw_show_panel(&self) -> bool {
        self.show_panel.is_some()
    }
}

/// Нужно ли синхронизировать трей из `logic`, а не из `ui`.
///
/// Для видимого окна это делает `ui` (как раньше), а при minimized/occluded
/// eframe вызывает только `logic` — тогда синхронизация обязательна здесь.
fn logic_syncs_tray_status(visible: Option<bool>) -> bool {
    !visible.unwrap_or(true)
}

/// Забирает все накопленные запросы трея. Повторный вызов вернёт пустой
/// список: очередь очищается атомарно под мьютексом.
fn take_tray_requests(requests: &TrayRequests) -> Vec<TrayRequest> {
    lock_or_log!(requests, "запросы трея")
        .map(|mut queue| std::mem::take(&mut *queue))
        .unwrap_or_default()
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
            error_streak: playback::ErrorStreak::default(),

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
            youtube: youtube::YoutubeState::new(
                saved_state
                    .as_ref()
                    .and_then(|saved| saved.ytdlp_path.clone()),
            ),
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

    /// Обрабатывает очередь трея. Вызывается из `App::logic`, поэтому
    /// работает и при скрытом, и при минимизированном главном окне, когда
    /// eframe вообще не вызывает `App::ui`.
    fn handle_tray_requests(&mut self, ctx: &egui::Context) {
        if let Some(mut wake_ctx) = lock_or_log!(self.wake_ctx, "wake_ctx") {
            *wake_ctx = Some(ctx.clone());
        }

        let batch = TrayRequestBatch::collect(take_tray_requests(&self.tray_requests));

        if let Some(volume) = batch.volume {
            // Звук уже применён напрямую из панели трея. Здесь синхронизируем
            // громкость главного окна для слайдера и сохранения.
            self.volume = volume.clamp(0.0, 1.0);
        }

        // ПКМ по иконке: панель нужно убрать, чтобы не перекрывать меню трея.
        // ShowPanel открывает её до применения HidePanel, как и раньше.
        if let Some((x, y, width, height)) = batch.show_panel {
            self.open_tray_panel(ctx, x, y, width, height);
        }
        if batch.hide_panel {
            self.close_tray_panel();
        }
        // Двойной клик разворачивает окно и не должен оставлять панель висеть.
        if batch.show {
            self.close_tray_panel();
            // Явный Show (пункт меню, настоящий DoubleClick, второй
            // экземпляр) обязан показать и активировать главное окно, даже
            // если оно скрыто в трей. `ViewportInfo::visible()` здесь
            // использовать нельзя: в egui это не реальная видимость HWND, а
            // производная от minimized/occluded — у скрытого окна она даёт
            // `true`, из-за чего Visible(true) пропускался и Show «не работал».
            let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
            if minimized {
                // Focus на свёрнутом окне winit игнорирует, поэтому сначала
                // восстанавливаем его (SW_RESTORE).
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }

        if batch.quit {
            self.quitting = true;
            self.save_state_now();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }

        // Команды воспроизведения выполняем теми же методами, что и кнопки
        // окна. Пачку разбираем один раз; повторной обработки в `ui` нет.
        // Quit обработан выше и не может быть отменён этими командами.
        if batch.play_pause || batch.prev || batch.next {
            let audio_state = self.audio.get_state();
            if batch.play_pause {
                self.play_pause(&audio_state);
            }
            if batch.prev {
                self.error_streak.on_manual_start();
                self.prev_track();
            }
            if batch.next {
                self.error_streak.on_manual_start();
                self.next_track();
            }
        }
    }
}

impl eframe::App for MusicPlayerApp {
    /// Вызывается eframe перед каждым `ui`, а также когда окно скрыто или
    /// минимизировано, но запрошен repaint. Именно здесь обрабатываются
    /// команды трея: `ui` для минимизированного окна eframe не вызывает.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_tray_requests(ctx);

        // Панель — отдельный viewport. Её регистрация и проверка foreground
        // тоже не должны зависеть от видимости главного окна.
        if self.tray_panel_open() && self.tray_panel_should_close_on_foreground() {
            self.close_tray_panel();
        }

        // При minimized/occluded eframe не вызывает `ui`, поэтому статус
        // панели и иконки обновляем здесь. Для видимого окна это по-прежнему
        // делает `ui`, иначе было бы двойное обновление за один цикл.
        let visible = ctx.input(|i| i.viewport().visible());
        if logic_syncs_tray_status(visible) {
            let audio_state = self.audio.get_state();
            self.sync_tray_status(ctx, &audio_state);
        }

        self.render_tray_panel(ctx);
    }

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

        // Клик по главному окну при открытой панели закрывает её, даже если
        // foreground не менялся (панель могла не получить активацию). Клик по
        // самой панели сюда не попадает: у неё отдельный viewport.
        if self.tray_panel_open() && ctx.input(|i| i.pointer.any_pressed()) {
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

        self.render_settings_window(&ctx);
        self.render_youtube_window(&ctx);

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
        self.update_youtube(&ctx);

        if self.last_periodic_save.elapsed() >= Duration::from_secs(30) {
            self.save_state_if_changed();
            self.last_periodic_save = Instant::now();
        }

        let audio_state = self.audio.get_state();

        // Пока показывается сообщение о лимите ошибок, сырой текст последней
        // ошибки не должен его перезаписывать.
        if let Some(error) = &audio_state.error {
            if !self.error_streak.limit_reached() {
                self.status = error.clone();
            }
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
        // Останавливаем yt-dlp и всё его дерево до завершения приложения.
        self.youtube.shutdown();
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

#[cfg(test)]
mod tray_request_tests {
    use super::{TrayRequestBatch, logic_syncs_tray_status, take_tray_requests};
    use crate::{TrayRequest, TrayRequests};
    use std::sync::{Arc, Mutex};

    #[test]
    fn tray_status_is_synced_by_logic_only_when_ui_is_hidden() {
        assert!(!logic_syncs_tray_status(Some(true)));
        assert!(logic_syncs_tray_status(Some(false)));
        assert!(!logic_syncs_tray_status(None));
    }

    #[test]
    fn quit_is_not_cancelled_by_other_commands() {
        let batch = TrayRequestBatch::collect([
            TrayRequest::ShowPanel {
                x: 1.0,
                y: 2.0,
                width: 3.0,
                height: 4.0,
            },
            TrayRequest::Show,
            TrayRequest::HidePanel,
            TrayRequest::PlayPause,
            TrayRequest::Prev,
            TrayRequest::Next,
            TrayRequest::Quit,
        ]);

        assert!(batch.quit);
        assert!(batch.show);
        assert!(batch.hide_panel);
        assert!(batch.play_pause);
        assert!(batch.prev);
        assert!(batch.next);
        assert_eq!(batch.show_panel, Some((1.0, 2.0, 3.0, 4.0)));
    }

    #[test]
    fn multiple_commands_in_one_batch_are_kept() {
        let batch = TrayRequestBatch::collect([
            TrayRequest::SetVolume(0.25),
            TrayRequest::PlayPause,
            TrayRequest::SetVolume(0.75),
            TrayRequest::Next,
        ]);

        // Последняя громкость — как при последовательном применении.
        assert_eq!(batch.volume, Some(0.75));
        assert!(batch.play_pause);
        assert!(batch.next);
        assert!(!batch.quit);
        assert!(!batch.prev);
    }

    #[test]
    fn last_show_panel_geometry_wins() {
        let batch = TrayRequestBatch::collect([
            TrayRequest::ShowPanel {
                x: 1.0,
                y: 2.0,
                width: 3.0,
                height: 4.0,
            },
            TrayRequest::ShowPanel {
                x: 5.0,
                y: 6.0,
                width: 7.0,
                height: 8.0,
            },
        ]);

        assert_eq!(batch.show_panel, Some((5.0, 6.0, 7.0, 8.0)));
        assert!(batch.saw_show_panel());
    }

    #[test]
    fn queue_is_drained_exactly_once() {
        let queue: TrayRequests = Arc::new(Mutex::new(vec![
            TrayRequest::Quit,
            TrayRequest::Next,
            TrayRequest::SetVolume(0.5),
        ]));

        let first = take_tray_requests(&queue);
        let second = take_tray_requests(&queue);

        assert_eq!(first.len(), 3);
        assert!(
            second.is_empty(),
            "повторный забор не должен видеть запросы"
        );

        let batch = TrayRequestBatch::collect(first);
        assert!(batch.quit);
        assert!(batch.next);
        assert_eq!(batch.volume, Some(0.5));
    }

    #[test]
    fn empty_queue_gives_empty_batch() {
        let batch = TrayRequestBatch::collect(Vec::<TrayRequest>::new());
        assert_eq!(batch, TrayRequestBatch::default());
    }
}
